//! Picks the fastest [`CpuPackingImpl`] for this machine with short calibration runs on the
//! packing thread pool.
//!
//! Which path wins depends on the machine, not just on which instructions it has: AVX-512 split
//! into 256-bit halves, SMT siblings sharing one SHA unit, the thread count and priority. So
//! every available candidate is timed in the configuration it will run in: all threads of the
//! packing pool, each packing whole batches.
//!
//! Calibration uses fewer iterations than a real chunk, so each candidate is timed at two
//! iteration counts and the time per chunk is fitted as `fixed + per_step * iterations`. Ranking
//! by the throughput this predicts at the real iteration count keeps fixed per-chunk costs
//! (Phase 1, the final layout transpose) from being over-weighted, which a single short run
//! does: on a 9950X3D it ranked SHA-NI x4 at 73% of AVX-512 x16, where full-length runs give
//! 55%.

use super::{ChunkId, CpuPackingImpl, Scratch};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tracing::{info, warn};

/// File in the node's base directory that caches [`select`] results; see [`select_cached`].
pub const CACHE_FILE: &str = "cpu_packing_tune.json";

/// Part of every cache key. Bump when an implementation's speed changes enough that cached
/// rankings should be redone.
const CACHE_VERSION: u32 = 1;

/// The two calibration lengths: Phase 1 plus 48k and 96k Phase 2 steps. Shorter runs are not on
/// the line yet: on a 9950X3D, AVX-512 at 24k iterations costs ~25% more per chunk than the fit
/// through longer runs predicts (Phase 1 and the final transpose dominate).
pub const CALIBRATION_ITERATIONS: [u32; 2] = [8192 + 48_000, 8192 + 96_000];

/// A calibration run shorter than this is repeated with more work, to keep timer and thread
/// start-up noise small.
const MIN_CALIBRATION: Duration = Duration::from_millis(250);

/// How long every worker runs the first candidate before its timed runs, so all timed runs are at
/// sustained clocks. All-core boost does not last: on a 9950X3D, AVX-512 on 32 threads runs ~25%
/// faster for the first ~0.5 s than sustained.
const FIRST_WARMUP: Duration = Duration::from_millis(600);

/// Warm-up before every later run: enough to fault in that candidate's buffers.
const WARMUP: Duration = Duration::from_millis(100);

/// Batches each worker runs at least, so the shared queue can balance the workers.
const MIN_BATCHES_PER_THREAD: usize = 4;

#[derive(Clone, Debug)]
pub struct Candidate {
    pub kind: CpuPackingImpl,
    /// Throughput of the whole pool predicted at the target iteration count.
    pub predicted_chunks_per_s: f64,
}

#[derive(Clone, Debug)]
pub struct Selection {
    pub best: CpuPackingImpl,
    pub target_iterations: u32,
    pub threads: usize,
    /// Fastest first.
    pub candidates: Vec<Candidate>,
    pub elapsed: Duration,
}

/// Times every available implementation on all threads of `pool` and returns the fastest at
/// `target_iterations`. Takes about a second per candidate.
pub fn select(pool: &rayon::ThreadPool, target_iterations: u32) -> Selection {
    let started = Instant::now();
    let threads = pool.current_num_threads();
    let [short, long] = CALIBRATION_ITERATIONS;
    let mut candidates = Vec::new();
    let mut warmup = FIRST_WARMUP;
    for kind in CpuPackingImpl::ALL {
        if !kind.available() {
            continue;
        }
        let mut batches_per_thread = MIN_BATCHES_PER_THREAD;
        let mut t0 = run(pool, kind, batches_per_thread, short, warmup);
        warmup = WARMUP;
        if t0 < MIN_CALIBRATION {
            let scale = MIN_CALIBRATION.as_secs_f64() / t0.as_secs_f64().max(1e-6);
            batches_per_thread = (batches_per_thread as f64 * scale).ceil() as usize;
            t0 = run(pool, kind, batches_per_thread, short, warmup);
        }
        let t1 = run(pool, kind, batches_per_thread, long, warmup);
        let chunks = (threads * batches_per_thread * kind.batch()) as f64;
        candidates.push(Candidate {
            kind,
            predicted_chunks_per_s: predict(chunks, [t0, t1], target_iterations),
        });
    }
    candidates.sort_by(|a, b| {
        b.predicted_chunks_per_s
            .total_cmp(&a.predicted_chunks_per_s)
    });
    Selection {
        best: candidates
            .first()
            .map_or(CpuPackingImpl::Portable, |c| c.kind),
        target_iterations,
        threads,
        candidates,
        elapsed: started.elapsed(),
    }
}

/// The implementation for `config` on `pool` at `target_iterations`:
///
/// - a pinned implementation is used as configured (an unsupported one falls back to `portable`
///   inside [`CpuPackingImpl::compute`]);
/// - `auto` below the longer calibration length uses [`CpuPackingImpl::untuned_default`]:
///   calibrating would hash more per chunk than the real chunks do, and test and dev networks
///   with low iteration counts should not spend seconds tuning on every start;
/// - otherwise `auto` runs [`select_cached`].
pub fn resolve(
    config: irys_types::CpuPackingImplConfig,
    pool: &rayon::ThreadPool,
    target_iterations: u32,
    cache_dir: &Path,
) -> CpuPackingImpl {
    if let Some(kind) = CpuPackingImpl::from_config(config) {
        if !kind.available() {
            warn!(
                target: "irys::packing",
                %kind,
                "Configured CPU packing implementation is not supported by this CPU; using portable"
            );
        }
        return kind;
    }
    if target_iterations < CALIBRATION_ITERATIONS[1] {
        return CpuPackingImpl::untuned_default();
    }
    select_cached(pool, target_iterations, cache_dir).best
}

/// One cached [`Selection`].
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CacheEntry {
    /// For people reading the file; the key holds the fingerprint.
    cpu: String,
    best: String,
    /// Implementation name and predicted chunks/s, fastest first.
    candidates: Vec<(String, f64)>,
    tune_seconds: f64,
}

/// [`select`], cached in `cache_dir/`[`CACHE_FILE`] under a key of the CPU fingerprint
/// ([`cpu_fingerprint`]), the thread count, the target iterations and the implementations this
/// build can run here. A different CPU, thread count or iteration count tunes again; a cached
/// choice this CPU cannot run is ignored. Cache read and write failures are logged and tuning
/// proceeds without the cache.
pub fn select_cached(
    pool: &rayon::ThreadPool,
    target_iterations: u32,
    cache_dir: &Path,
) -> Selection {
    let threads = pool.current_num_threads();
    let key = cache_key(threads, target_iterations);
    let path = cache_dir.join(CACHE_FILE);
    let mut cache = read_cache(&path);
    if let Some(selection) = cache
        .get(&key)
        .and_then(|entry| from_entry(entry, threads, target_iterations))
    {
        info!(
            target: "irys::packing",
            best = %selection.best,
            path = %path.display(),
            "CPU packing implementation from the tuning cache"
        );
        return selection;
    }
    info!(
        target: "irys::packing",
        threads,
        target_iterations,
        "Timing the CPU packing implementations (once per CPU, thread count and iteration count)"
    );
    let selection = select(pool, target_iterations);
    info!(
        target: "irys::packing",
        best = %selection.best,
        chunks_per_s = selection.candidates.first().map_or(0.0, |c| c.predicted_chunks_per_s),
        seconds = selection.elapsed.as_secs_f64(),
        ranking = %selection
            .candidates
            .iter()
            .map(|c| format!("{}={:.0}", c.kind, c.predicted_chunks_per_s))
            .collect::<Vec<_>>()
            .join(" "),
        "CPU packing implementation selected"
    );
    cache.insert(
        key,
        CacheEntry {
            cpu: cpu_brand(),
            best: selection.best.name().to_owned(),
            candidates: selection
                .candidates
                .iter()
                .map(|c| (c.kind.name().to_owned(), c.predicted_chunks_per_s))
                .collect(),
            tune_seconds: selection.elapsed.as_secs_f64(),
        },
    );
    if let Err(err) = write_cache(&path, &cache) {
        warn!(
            target: "irys::packing",
            path = %path.display(),
            %err,
            "Could not write the CPU packing tuning cache"
        );
    }
    selection
}

fn cache_key(threads: usize, target_iterations: u32) -> String {
    let available: Vec<&str> = CpuPackingImpl::ALL
        .iter()
        .filter(|k| k.available())
        .map(|k| k.name())
        .collect();
    format!(
        "v{CACHE_VERSION} cpu={} threads={threads} iterations={target_iterations} available={}",
        cpu_fingerprint(),
        available.join(",")
    )
}

fn from_entry(entry: &CacheEntry, threads: usize, target_iterations: u32) -> Option<Selection> {
    let best = CpuPackingImpl::from_name(&entry.best).filter(|k| k.available())?;
    let candidates = entry
        .candidates
        .iter()
        .filter_map(|(name, chunks_per_s)| {
            Some(Candidate {
                kind: CpuPackingImpl::from_name(name)?,
                predicted_chunks_per_s: *chunks_per_s,
            })
        })
        .collect();
    Some(Selection {
        best,
        target_iterations,
        threads,
        candidates,
        elapsed: Duration::ZERO,
    })
}

fn read_cache(path: &Path) -> BTreeMap<String, CacheEntry> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            warn!(
                target: "irys::packing",
                path = %path.display(),
                %err,
                "Ignoring an unreadable CPU packing tuning cache"
            );
            BTreeMap::new()
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(err) => {
            warn!(
                target: "irys::packing",
                path = %path.display(),
                %err,
                "Could not read the CPU packing tuning cache"
            );
            BTreeMap::new()
        }
    }
}

/// Writes through a temporary file and a rename, so a crash leaves the old cache or the new one.
fn write_cache(path: &Path, cache: &BTreeMap<String, CacheEntry>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cache)?)?;
    std::fs::rename(&tmp, path)
}

/// A short hash identifying this CPU model and what it supports, so swapping the CPU (or moving
/// the base directory to another machine) tunes again.
///
/// On x86_64 it covers the CPUID vendor, the family/model/stepping signature, the feature
/// flags of leaves 1, 7 and 0x80000001 and the brand string. Leaf 1 EBX is left out: it holds
/// the APIC id of whichever core runs the query. Elsewhere it covers the architecture and the
/// model and feature lines of `/proc/cpuinfo`. Both include the logical CPU count.
pub fn cpu_fingerprint() -> String {
    let mut hasher = Sha256::new();
    hasher.update(std::env::consts::ARCH);
    hasher.update(
        std::thread::available_parallelism()
            .map_or(0, std::num::NonZero::get)
            .to_le_bytes(),
    );
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::{__cpuid, __cpuid_count};
        let mut words = |r: core::arch::x86_64::CpuidResult, ebx: bool| {
            hasher.update(r.eax.to_le_bytes());
            if ebx {
                hasher.update(r.ebx.to_le_bytes());
            }
            hasher.update(r.ecx.to_le_bytes());
            hasher.update(r.edx.to_le_bytes());
        };
        let max_leaf = __cpuid(0).eax;
        words(__cpuid(0), true);
        words(__cpuid(1), false);
        if max_leaf >= 7 {
            words(__cpuid_count(7, 0), true);
        }
        let max_ext = __cpuid(0x8000_0000).eax;
        for leaf in 0x8000_0001..=max_ext.min(0x8000_0004) {
            words(__cpuid(leaf), true);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
        let mut lines: Vec<&str> = cpuinfo
            .lines()
            .filter(|line| {
                [
                    "model name",
                    "CPU implementer",
                    "CPU part",
                    "CPU variant",
                    "Features",
                ]
                .iter()
                .any(|field| line.starts_with(field))
            })
            .collect();
        lines.sort_unstable();
        lines.dedup();
        for line in lines {
            hasher.update(line);
        }
    }
    hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// x86 CPUID brand string, e.g. "AMD Ryzen 9 9950X3D 16-Core Processor".
pub fn cpu_brand() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::__cpuid;
        let max_ext = __cpuid(0x8000_0000).eax;
        if max_ext >= 0x8000_0004 {
            let mut bytes = Vec::with_capacity(48);
            for leaf in 0x8000_0002..=0x8000_0004 {
                let r = __cpuid(leaf);
                for w in [r.eax, r.ebx, r.ecx, r.edx] {
                    bytes.extend_from_slice(&w.to_le_bytes());
                }
            }
            return String::from_utf8_lossy(&bytes)
                .trim_matches(char::from(0))
                .trim()
                .to_owned();
        }
    }
    std::env::consts::ARCH.to_owned()
}

/// Chunks per second predicted at `target` iterations from `chunks` timed at the two
/// calibration lengths. Below 8192 iterations a chunk still runs the whole of Phase 1, so
/// `target` is clamped to it.
fn predict(chunks: f64, times: [Duration; 2], target: u32) -> f64 {
    let target = f64::from(target.max(8192));
    let [i0, i1] = CALIBRATION_ITERATIONS.map(f64::from);
    let per_chunk = times.map(|t| t.as_secs_f64() / chunks);
    let slope = (per_chunk[1] - per_chunk[0]) / (i1 - i0);
    let t = if slope > 0.0 {
        per_chunk[1] + slope * (target - i1)
    } else {
        // noise made the longer run no faster: fall back to proportional scaling
        per_chunk[1] * target / i1
    };
    1.0 / t
}

/// Runs `threads * batches_per_thread` batches of `kind` on every thread of `pool`, the threads
/// pulling batches from a shared counter, and returns the wall time from the moment all workers
/// are released to the moment the last one runs out of work. Every worker first runs `kind`
/// for `warmup`.
fn run(
    pool: &rayon::ThreadPool,
    kind: CpuPackingImpl,
    batches_per_thread: usize,
    iterations: u32,
    warmup: Duration,
) -> Duration {
    let threads = pool.current_num_threads();
    let batches = threads * batches_per_thread;
    let n = kind.batch();
    let next = AtomicUsize::new(0);
    // Every pool thread runs one copy of the closure (`broadcast`), so the barrier counts them.
    let ready = Barrier::new(threads);
    let released = std::sync::OnceLock::new();
    let ends = pool.broadcast(|_| {
        let mut out = vec![Vec::new(); n];
        let mut scratch = Scratch::default();
        let warm_ids: Vec<ChunkId> = (0..n).map(|k| calibration_id(k as u64)).collect();
        let warm_until = Instant::now() + warmup;
        while Instant::now() < warm_until {
            // Phase 1 plus a short Phase 2: touches the whole chunk and the scratch
            kind.compute(&warm_ids, 8192 + 2048, &mut out, &mut scratch);
        }
        ready.wait();
        released.get_or_init(Instant::now);
        loop {
            let b = next.fetch_add(1, Ordering::Relaxed);
            if b >= batches {
                break;
            }
            let ids: Vec<ChunkId> = (0..n).map(|k| calibration_id((b * n + k) as u64)).collect();
            kind.compute(&ids, iterations, &mut out, &mut scratch);
        }
        Instant::now()
    });
    let start = *released.get().expect("a worker released the run");
    ends.into_iter()
        .max()
        .map_or(Duration::ZERO, |end| end - start)
}

/// Fixed calibration inputs; the work per chunk does not depend on them.
fn calibration_id(partition_offset: u64) -> ChunkId {
    ChunkId {
        mining_address: [0xA5; 20],
        partition_hash: [0x5A; 32],
        chain_id: 1270,
        partition_offset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predict_extrapolates_the_fitted_line() {
        // 1 s fixed + 1 us per iteration, for 10 chunks
        let [i0, i1] = CALIBRATION_ITERATIONS.map(f64::from);
        let time = |i: f64| Duration::from_secs_f64(10.0 * (1.0 + i * 1e-6));
        let chunks_per_s = predict(10.0, [time(i0), time(i1)], 1_000_000);
        assert!((chunks_per_s - 0.5).abs() < 1e-9, "{chunks_per_s}");
    }

    #[test]
    fn predict_clamps_to_phase_one() {
        let times = [Duration::from_secs(1), Duration::from_secs(2)];
        assert_eq!(predict(1.0, times, 1_000), predict(1.0, times, 8192));
    }

    #[test]
    fn cpu_fingerprint_is_stable() {
        let fingerprint = cpu_fingerprint();
        assert_eq!(fingerprint.len(), 16);
        // Leaf 1 EBX (the APIC id of the querying core) is excluded, so every thread agrees.
        let others: Vec<String> = (0..8)
            .map(|_| std::thread::spawn(cpu_fingerprint))
            .map(|t| t.join().unwrap())
            .collect();
        assert!(others.iter().all(|f| *f == fingerprint));
    }

    /// A cached choice is used as is; a different key (here: the iteration count) or a missing
    /// or corrupt file tunes again. Uses a fake entry so the test does not time anything.
    #[test]
    fn select_cached_reads_and_keys_the_cache() {
        let dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("cpu-packing-tune-")
            .build();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let path = dir.path().join(CACHE_FILE);

        let mut cache = BTreeMap::new();
        cache.insert(
            cache_key(1, 123_456),
            CacheEntry {
                cpu: "test".into(),
                best: "portable".into(),
                candidates: vec![("portable".into(), 42.0)],
                tune_seconds: 0.0,
            },
        );
        write_cache(&path, &cache).unwrap();
        let cached = select_cached(&pool, 123_456, dir.path());
        assert_eq!(cached.best, CpuPackingImpl::Portable);
        assert_eq!(cached.elapsed, Duration::ZERO, "served from the cache");
        assert_eq!(cached.candidates[0].predicted_chunks_per_s, 42.0);

        // A choice this CPU cannot run (unknown name) is ignored, not trusted.
        cache.get_mut(&cache_key(1, 123_456)).unwrap().best = "sha-ni-x99".into();
        write_cache(&path, &cache).unwrap();
        assert!(from_entry(&cache[&cache_key(1, 123_456)], 1, 123_456).is_none());

        // Corrupt file: ignored when read.
        std::fs::write(&path, b"not json").unwrap();
        assert!(read_cache(&path).is_empty());
        assert!(read_cache(&dir.path().join("missing.json")).is_empty());
    }

    #[test]
    fn select_ranks_every_available_candidate() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let selection = select(&pool, 100_000);
        let available = CpuPackingImpl::ALL.iter().filter(|k| k.available()).count();
        assert_eq!(selection.candidates.len(), available);
        assert_eq!(selection.best, selection.candidates[0].kind);
        assert!(
            selection
                .candidates
                .windows(2)
                .all(|w| w[0].predicted_chunks_per_s >= w[1].predicted_chunks_per_s)
        );
    }
}
