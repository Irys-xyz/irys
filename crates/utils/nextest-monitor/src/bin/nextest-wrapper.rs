//! nextest-wrapper: A unified wrapper binary for cargo-nextest.
//!
//! Tracks pass/fail status for every test, and optionally monitors CPU and
//! memory usage when the corresponding env vars are set.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use nextest_monitor::cpu_monitor::{CpuMonitor, HostCpuMonitor};
use nextest_monitor::memory_monitor::MemoryMonitor;
use nextest_monitor::types::{
    CpuSample, HOST_SATURATED_BUSY, MemorySample, TestStats, append_stats,
};

/// Flags known to take a following value argument.
const VALUE_TAKING_FLAGS: &[&str] = &[
    "--test-threads",
    "--test",
    "--package",
    "--bin",
    "--example",
    "--manifest-path",
    "--color",
    "--format",
    "--logfile",
    "--skip",
    "--report-time",
    "-Z",
    "-j",
];

fn flag_takes_value(flag: &str) -> bool {
    // Only exact flag names match — prefix forms like "--test-threads=4" have
    // already consumed their value, so the next token is not a value argument.
    VALUE_TAKING_FLAGS.contains(&flag)
}

fn extract_test_name(args: &[String]) -> Option<String> {
    for (i, arg) in args.iter().enumerate() {
        if arg.starts_with('-') {
            continue;
        }
        if arg.contains('/') || arg.contains('\\') {
            continue;
        }
        // If the previous argument is a flag that takes a value, treat this
        // token as that flag's value (e.g. the "1" after "--test-threads").
        if i > 0 && flag_takes_value(&args[i - 1]) {
            continue;
        }
        return Some(arg.clone());
    }
    None
}

fn get_output_path() -> PathBuf {
    if let Ok(path) = env::var("NEXTEST_MONITOR_OUTPUT") {
        return PathBuf::from(path);
    }

    if let Ok(target_dir) = env::var("CARGO_TARGET_DIR") {
        return PathBuf::from(target_dir).join("nextest-monitor/stats");
    }

    let start_dir = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    if let Some(workspace_root) = find_workspace_root(&start_dir) {
        return workspace_root.join("target").join("nextest-monitor/stats");
    }

    PathBuf::from("target").join("nextest-monitor/stats")
}

fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();

    loop {
        if current.join("Cargo.lock").exists() {
            return Some(current);
        }

        let cargo_toml = current.join("Cargo.toml");
        if cargo_toml.exists()
            && let Ok(content) = fs::read_to_string(&cargo_toml)
            && content.contains("[workspace]")
        {
            return Some(current);
        }

        if !current.pop() {
            break;
        }
    }

    None
}

fn env_is_enabled(name: &str) -> bool {
    env::var(name)
        .map(|v| v == "1" || v.to_lowercase() == "true")
        .unwrap_or(false)
}

fn get_sample_interval() -> Duration {
    env::var("NEXTEST_MONITOR_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.max(1)))
        .unwrap_or(Duration::from_millis(50))
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();

    if args.len() < 2 {
        eprintln!("Usage: nextest-wrapper <test-binary> [args...]");
        eprintln!();
        eprintln!("Environment variables:");
        eprintln!("  NEXTEST_MONITOR_OUTPUT       - Path to output JSON file");
        eprintln!("  NEXTEST_MONITOR_CPU           - Set to '1' to enable CPU monitoring");
        eprintln!("  NEXTEST_MONITOR_MEMORY        - Set to '1' to enable memory monitoring");
        eprintln!("  NEXTEST_MONITOR_INTERVAL_MS   - Sampling interval in ms (default: 50)");
        eprintln!("  NEXTEST_MONITOR_DETAILED      - Set to '1' to record all samples");
        std::process::exit(1);
    }

    let binary = &args[1];
    let test_args: Vec<String> = args[2..].to_vec();
    let test_name = extract_test_name(&test_args);

    let output_path = get_output_path();
    let sample_interval = get_sample_interval();
    let monitor_cpu = env_is_enabled("NEXTEST_MONITOR_CPU");
    let monitor_memory = env_is_enabled("NEXTEST_MONITOR_MEMORY");
    let record_samples = env_is_enabled("NEXTEST_MONITOR_DETAILED");

    #[cfg(feature = "heap-profile")]
    let heap_profile = env_is_enabled("NEXTEST_MONITOR_HEAP_PROFILE");
    #[cfg(not(feature = "heap-profile"))]
    let heap_profile = false;

    // Register SIGTERM handler so we can detect nextest timeouts.
    // When a test times out, nextest sends SIGTERM to our process group.
    // By catching it (instead of dying), we survive long enough to write
    // stats with timed_out=true before nextest escalates to SIGKILL.
    // Ctrl+C sends SIGINT, which we leave unhandled (default: terminate),
    // so user interrupts don't get false-flagged as timeouts.
    let sigterm_received = Arc::new(AtomicBool::new(false));
    // Register the async-signal-safe flag alongside `Signals` so `sigterm_received`
    // is set immediately on delivery — even if the child exits and `signals_handle.close()`
    // races ahead of the watcher thread reading from `signals.forever()`.
    #[cfg(unix)]
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&sigterm_received))
        .expect("failed to register SIGTERM flag handler");
    #[cfg(unix)]
    let signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])
        .expect("failed to register SIGTERM handler");

    let exit_code = run_with_monitoring(MonitorConfig {
        binary,
        test_args: &test_args,
        output_path: &output_path,
        sample_interval,
        monitor_cpu,
        monitor_memory,
        record_samples,
        test_name,
        heap_profile,
        sigterm_received,
        #[cfg(unix)]
        signals,
    })?;

    std::process::exit(exit_code);
}

struct MonitorConfig<'a> {
    binary: &'a str,
    test_args: &'a [String],
    output_path: &'a Path,
    sample_interval: Duration,
    monitor_cpu: bool,
    monitor_memory: bool,
    record_samples: bool,
    test_name: Option<String>,
    heap_profile: bool,
    sigterm_received: Arc<AtomicBool>,
    #[cfg(unix)]
    signals: signal_hook::iterator::Signals,
}

/// Derive the heap profile output path from the test name.
/// heaptrack will append `.heaptrack.zst` to this base path.
#[cfg(feature = "heap-profile")]
fn heap_profile_output_path(test_name: &Option<String>) -> Option<PathBuf> {
    let name = test_name.as_deref().unwrap_or("unknown");
    let sanitized = name.replace("::", "__");

    let base_dir = if let Ok(target_dir) = env::var("CARGO_TARGET_DIR") {
        PathBuf::from(target_dir).join("nextest-monitor/heap-profiles")
    } else {
        let start_dir = env::var("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if let Some(workspace_root) = find_workspace_root(&start_dir) {
            workspace_root
                .join("target")
                .join("nextest-monitor/heap-profiles")
        } else {
            PathBuf::from("target/nextest-monitor/heap-profiles")
        }
    };

    fs::create_dir_all(&base_dir).ok()?;
    Some(base_dir.join(sanitized))
}

fn run_with_monitoring(config: MonitorConfig<'_>) -> std::io::Result<i32> {
    let MonitorConfig {
        binary,
        test_args,
        output_path,
        sample_interval,
        monitor_cpu,
        monitor_memory,
        record_samples,
        test_name,
        heap_profile,
        sigterm_received,
        #[cfg(unix)]
        mut signals,
    } = config;

    #[cfg(feature = "heap-profile")]
    let heap_profile_path = if heap_profile {
        heap_profile_output_path(&test_name)
    } else {
        None
    };
    #[cfg(not(feature = "heap-profile"))]
    let heap_profile_path: Option<PathBuf> = None;

    #[cfg(feature = "heap-profile")]
    let mut child = if let Some(ref hp_path) = heap_profile_path {
        eprintln!("[nextest-wrapper] heap profiling: {}", hp_path.display());
        Command::new("heaptrack")
            .arg("-o")
            .arg(hp_path)
            .arg("--")
            .arg(binary)
            .args(test_args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?
    } else {
        Command::new(binary)
            .args(test_args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?
    };

    #[cfg(not(feature = "heap-profile"))]
    let mut child = Command::new(binary)
        .args(test_args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;

    let pid = child.id();
    let started_at = Utc::now();
    let start_instant = Instant::now();

    let mut cpu_samples = Vec::new();
    // (start_ms, end_ms, busy fraction of all host cores over that span)
    let mut host_samples: Vec<(u64, u64, f64)> = Vec::new();
    // Each host read starts the span of the next sample, also when it fails.
    let mut host_last_read_ms: u64 = 0;
    let mut memory_samples = Vec::new();

    // Skip RSS monitoring when heap profiling to avoid measuring heaptrack's overhead
    let effective_monitor_memory = monitor_memory && !heap_profile;
    // Skip CPU monitoring too — under heaptrack, `pid` refers to heaptrack
    // itself, so CPU samples would measure the profiler rather than the test
    let effective_monitor_cpu = monitor_cpu && !heap_profile;

    let monitoring_enabled = effective_monitor_cpu || effective_monitor_memory;

    let mut cpu_monitor = effective_monitor_cpu.then(|| CpuMonitor::new(pid));
    let mut host_cpu_monitor = effective_monitor_cpu.then(HostCpuMonitor::new);
    let memory_monitor = effective_monitor_memory.then(|| MemoryMonitor::new(pid));

    // Writes a minimal stats entry the moment SIGTERM is detected, so the test
    // is recorded as timed_out even if SIGKILL arrives before the child exits.
    // Returns the file path so the caller can delete it once the final (complete)
    // entry is written — keeping downstream analysis free of duplicate records.
    let write_eager_timeout = || {
        append_stats(
            output_path,
            TestStats {
                binary: binary.to_string(),
                test_name: test_name.clone(),
                passed: false,
                started_at,
                duration_ms: start_instant.elapsed().as_millis() as u64,
                exit_code: None,
                timed_out: Some(true),
                peak_cpu: None,
                avg_cpu: None,
                p50_cpu: None,
                p90_cpu: None,
                time_at_p90_ms: None,
                time_near_peak_ms: None,
                time_above_1t_ms: None,
                time_above_2t_ms: None,
                time_above_3t_ms: None,
                time_above_4t_ms: None,
                cpu_samples: None,
                host_avg_cpu: None,
                host_saturated_ms: None,
                peak_rss_bytes: None,
                avg_rss_bytes: None,
                p50_rss_bytes: None,
                p90_rss_bytes: None,
                time_above_100mb_ms: None,
                time_above_500mb_ms: None,
                time_above_1gb_ms: None,
                memory_samples: None,
                heap_profile_path: None,
            },
        )
    };

    struct EagerTimeoutState {
        finished: bool,
        eager_timeout_path: Option<PathBuf>,
    }

    #[cfg(unix)]
    struct CloseSignalsOnDrop(signal_hook::iterator::Handle);

    #[cfg(unix)]
    impl Drop for CloseSignalsOnDrop {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    // Path of the eager timeout entry, set when SIGTERM is first detected.
    // Synchronized with child exit so the watcher never writes after final stats
    // cleanup begins.
    let eager_state = Mutex::new(EagerTimeoutState {
        finished: false,
        eager_timeout_path: None,
    });

    #[cfg(unix)]
    let signals_handle = signals.handle();

    let status = std::thread::scope(|scope| -> std::io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        let _close_signals = CloseSignalsOnDrop(signals_handle.clone());
        #[cfg(unix)]
        let sigterm_watcher = scope.spawn(|| {
            if signals.forever().next().is_some() {
                sigterm_received.store(true, Ordering::Release);
                let mut state = eager_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.finished && state.eager_timeout_path.is_none() {
                    match write_eager_timeout() {
                        Ok(path) => state.eager_timeout_path = Some(path),
                        Err(e) => eprintln!(
                            "warning: failed to write eager timeout entry after SIGTERM: {e}"
                        ),
                    }
                }
            }
        });

        let wait_result = if monitoring_enabled {
            // Initial delay to let the process start before first CPU sample
            thread::sleep(Duration::from_millis(10));

            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {
                        let elapsed_ms = start_instant.elapsed().as_millis() as u64;

                        if let Some(ref mut cpu_mon) = cpu_monitor {
                            let cpu_threads = cpu_mon.sample();
                            cpu_samples.push(CpuSample {
                                elapsed_ms,
                                cpu_threads,
                            });
                        }

                        if let Some(host_mon) = host_cpu_monitor.as_mut() {
                            if let Some(busy) = host_mon.sample() {
                                host_samples.push((host_last_read_ms, elapsed_ms, busy));
                            }
                            host_last_read_ms = elapsed_ms;
                        }

                        if let Some(ref mem_mon) = memory_monitor {
                            let rss_bytes = mem_mon.sample();
                            memory_samples.push(MemorySample {
                                elapsed_ms,
                                rss_bytes,
                            });
                        }

                        thread::sleep(sample_interval);
                    }
                    Err(e) => break Err(e),
                }
            }
        } else {
            // Block directly on child.wait() when resource sampling is disabled;
            // the SIGTERM watcher thread handles eager timeout reporting.
            child.wait()
        };

        {
            let mut state = eager_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.finished = true;
        }
        #[cfg(unix)]
        {
            signals_handle.close();
            if let Err(panic) = sigterm_watcher.join() {
                eprintln!("warning: SIGTERM watcher thread panicked: {panic:?}");
            }
        }

        wait_result
    })?;

    let duration_ms = start_instant.elapsed().as_millis() as u64;
    let timed_out = sigterm_received.load(Ordering::Acquire);
    let eager_timeout_path = eager_state
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .eager_timeout_path;
    let exit_code = status.code();
    let passed = !timed_out && exit_code == Some(0);

    let cpu_stats = effective_monitor_cpu.then(|| calculate_cpu_stats(&cpu_samples, duration_ms));
    let host_stats = calculate_host_stats(&host_samples, host_last_read_ms, duration_ms);
    let mem_stats =
        effective_monitor_memory.then(|| calculate_memory_stats(&memory_samples, duration_ms));

    let stats = TestStats {
        binary: binary.to_string(),
        test_name,
        passed,
        started_at,
        duration_ms,
        exit_code,
        timed_out: Some(timed_out),
        peak_cpu: cpu_stats.as_ref().map(|s| s.peak_cpu),
        avg_cpu: cpu_stats.as_ref().map(|s| s.avg_cpu),
        p50_cpu: cpu_stats.as_ref().map(|s| s.p50_cpu),
        p90_cpu: cpu_stats.as_ref().map(|s| s.p90_cpu),
        time_at_p90_ms: cpu_stats.as_ref().map(|s| s.time_at_p90_ms),
        time_near_peak_ms: cpu_stats.as_ref().map(|s| s.time_near_peak_ms),
        time_above_1t_ms: cpu_stats.as_ref().map(|s| s.time_above_1t_ms),
        time_above_2t_ms: cpu_stats.as_ref().map(|s| s.time_above_2t_ms),
        time_above_3t_ms: cpu_stats.as_ref().map(|s| s.time_above_3t_ms),
        time_above_4t_ms: cpu_stats.as_ref().map(|s| s.time_above_4t_ms),
        cpu_samples: (record_samples && effective_monitor_cpu).then_some(cpu_samples),
        host_avg_cpu: host_stats.as_ref().map(|s| s.avg_cpu),
        host_saturated_ms: host_stats.as_ref().map(|s| s.saturated_ms),
        peak_rss_bytes: mem_stats.as_ref().map(|s| s.peak_rss_bytes),
        avg_rss_bytes: mem_stats.as_ref().map(|s| s.avg_rss_bytes),
        p50_rss_bytes: mem_stats.as_ref().map(|s| s.p50_rss_bytes),
        p90_rss_bytes: mem_stats.as_ref().map(|s| s.p90_rss_bytes),
        time_above_100mb_ms: mem_stats.as_ref().map(|s| s.time_above_100mb_ms),
        time_above_500mb_ms: mem_stats.as_ref().map(|s| s.time_above_500mb_ms),
        time_above_1gb_ms: mem_stats.as_ref().map(|s| s.time_above_1gb_ms),
        memory_samples: (record_samples && effective_monitor_memory).then_some(memory_samples),
        heap_profile_path: heap_profile_path.and_then(|hp_path| {
            find_heaptrack_output(&hp_path).map(|p| p.to_string_lossy().to_string())
        }),
    };

    match append_stats(output_path, stats) {
        Ok(_) => {
            // Final entry written — remove the eager timeout entry so downstream
            // analysis doesn't see two records for the same test run.
            if let Some(ref p) = eager_timeout_path
                && let Err(e) = fs::remove_file(p)
            {
                eprintln!(
                    "warning: failed to remove eager timeout file {}: {e}",
                    p.display()
                );
            }
        }
        Err(e) => eprintln!("Warning: failed to append telemetry stats: {e}"),
    }

    Ok(exit_code.unwrap_or(1))
}

/// Find the actual heaptrack output file. heaptrack appends a suffix to the
/// output path — the exact format varies by version:
/// - v1.2.x: `<base>.zst`
/// - v1.3+: `<base>.<pid>.heaptrack.zst` or `<base>.heaptrack.zst`
fn find_heaptrack_output(base_path: &Path) -> Option<PathBuf> {
    let parent = base_path.parent()?;
    let base_name = base_path.file_name()?.to_str()?;

    let entries = fs::read_dir(parent).ok()?;
    let mut best: Option<PathBuf> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let is_match = name_str.as_ref() == format!("{base_name}.zst")
            || name_str.starts_with(&format!("{base_name}."));
        if is_match && name_str.ends_with(".zst") {
            match (&best, entry.metadata().ok()) {
                (None, _) => best = Some(entry.path()),
                (Some(prev), Some(meta)) => {
                    if let (Ok(prev_time), Ok(cur_time)) = (
                        fs::metadata(prev).and_then(|m| m.modified()),
                        meta.modified(),
                    ) && cur_time > prev_time
                    {
                        best = Some(entry.path());
                    }
                }
                _ => {}
            }
        }
    }

    best
}

struct CalculatedCpuStats {
    peak_cpu: f64,
    avg_cpu: f64,
    p50_cpu: f64,
    p90_cpu: f64,
    time_at_p90_ms: u64,
    time_near_peak_ms: u64,
    time_above_1t_ms: u64,
    time_above_2t_ms: u64,
    time_above_3t_ms: u64,
    time_above_4t_ms: u64,
}

/// Compute the actual elapsed duration each sample represents by taking deltas
/// between consecutive `elapsed_ms` timestamps. This is more accurate than
/// assuming each sample spans exactly `sample_interval` because scheduler jitter
/// can cause variable spacing between samples.
fn sample_deltas(elapsed_ms_values: &[u64]) -> Vec<u64> {
    elapsed_ms_values
        .iter()
        .enumerate()
        .map(|(i, &ms)| {
            if i == 0 {
                ms
            } else {
                ms.saturating_sub(elapsed_ms_values[i - 1])
            }
        })
        .collect()
}

fn percentile_index(len: usize, pct: f64) -> usize {
    let k = (len as f64 * pct / 100.0).ceil() as usize;
    k.saturating_sub(1).min(len - 1)
}

fn calculate_cpu_stats(samples: &[CpuSample], duration_ms: u64) -> CalculatedCpuStats {
    if samples.is_empty() {
        return CalculatedCpuStats {
            peak_cpu: 0.0,
            avg_cpu: 0.0,
            p50_cpu: 0.0,
            p90_cpu: 0.0,
            time_at_p90_ms: 0,
            time_near_peak_ms: 0,
            time_above_1t_ms: 0,
            time_above_2t_ms: 0,
            time_above_3t_ms: 0,
            time_above_4t_ms: 0,
        };
    }

    let mut cpu_values: Vec<f64> = samples.iter().map(|s| s.cpu_threads).collect();
    cpu_values.sort_by(f64::total_cmp);

    let n = cpu_values.len();
    let peak_cpu = cpu_values[n - 1];
    let avg_cpu = cpu_values.iter().sum::<f64>() / n as f64;

    let p50_cpu = cpu_values[percentile_index(n, 50.0)];
    let p90_cpu = cpu_values[percentile_index(n, 90.0)];

    let elapsed_values: Vec<u64> = samples.iter().map(|s| s.elapsed_ms).collect();
    let deltas = sample_deltas(&elapsed_values);

    let near_peak_threshold = peak_cpu * 0.8;

    let (
        mut time_at_p90_ms,
        mut time_near_peak_ms,
        mut time_above_1t_ms,
        mut time_above_2t_ms,
        mut time_above_3t_ms,
        mut time_above_4t_ms,
    ) = samples.iter().zip(deltas.iter()).fold(
        (0_u64, 0_u64, 0_u64, 0_u64, 0_u64, 0_u64),
        |(p90, near_peak, a1, a2, a3, a4), (s, &d)| {
            (
                p90 + if s.cpu_threads >= p90_cpu { d } else { 0 },
                near_peak
                    + if s.cpu_threads >= near_peak_threshold {
                        d
                    } else {
                        0
                    },
                a1 + if s.cpu_threads > 1.0 { d } else { 0 },
                a2 + if s.cpu_threads > 2.0 { d } else { 0 },
                a3 + if s.cpu_threads > 3.0 { d } else { 0 },
                a4 + if s.cpu_threads > 4.0 { d } else { 0 },
            )
        },
    );

    // Account for the interval from the last sample to process exit,
    // using the last sample's CPU value as the best estimate.
    let sum_of_deltas: u64 = deltas.iter().sum();
    let final_delta = duration_ms.saturating_sub(sum_of_deltas);
    if final_delta > 0 {
        let last = &samples[samples.len() - 1];
        if last.cpu_threads >= p90_cpu {
            time_at_p90_ms += final_delta;
        }
        if last.cpu_threads >= near_peak_threshold {
            time_near_peak_ms += final_delta;
        }
        if last.cpu_threads > 1.0 {
            time_above_1t_ms += final_delta;
        }
        if last.cpu_threads > 2.0 {
            time_above_2t_ms += final_delta;
        }
        if last.cpu_threads > 3.0 {
            time_above_3t_ms += final_delta;
        }
        if last.cpu_threads > 4.0 {
            time_above_4t_ms += final_delta;
        }
    }

    CalculatedCpuStats {
        peak_cpu,
        avg_cpu,
        p50_cpu,
        p90_cpu,
        time_at_p90_ms,
        time_near_peak_ms,
        time_above_1t_ms,
        time_above_2t_ms,
        time_above_3t_ms,
        time_above_4t_ms,
    }
}

struct CalculatedHostStats {
    avg_cpu: f64,
    saturated_ms: u64,
}

/// Each sample is the host's busy fraction over its `(start_ms, end_ms)` span. A span
/// with no sample (a failed read) is not measured. When the last read (at
/// `last_read_ms`) gave the last sample, that sample also covers the span until the
/// test exits. Both values are weighted by span. `None` when the host was not sampled.
fn calculate_host_stats(
    samples: &[(u64, u64, f64)],
    last_read_ms: u64,
    duration_ms: u64,
) -> Option<CalculatedHostStats> {
    let &(_, last_end_ms, last_busy) = samples.last()?;
    let tail_ms = if last_end_ms == last_read_ms {
        duration_ms.saturating_sub(last_end_ms)
    } else {
        0
    };
    let spans = samples
        .iter()
        .map(|&(start_ms, end_ms, busy)| (end_ms.saturating_sub(start_ms), busy))
        .chain(std::iter::once((tail_ms, last_busy)));

    let mut saturated_ms = 0;
    let mut measured_ms = 0;
    let mut busy_ms = 0.0;
    for (span_ms, busy) in spans {
        if busy >= HOST_SATURATED_BUSY {
            saturated_ms += span_ms;
        }
        measured_ms += span_ms;
        busy_ms += busy * span_ms as f64;
    }
    let avg_cpu = if measured_ms > 0 {
        busy_ms / measured_ms as f64
    } else {
        samples.iter().map(|&(_, _, busy)| busy).sum::<f64>() / samples.len() as f64
    };

    Some(CalculatedHostStats {
        avg_cpu,
        saturated_ms,
    })
}

const MB_100: u64 = 100 * 1024 * 1024;
const MB_500: u64 = 500 * 1024 * 1024;
const GB_1: u64 = 1024 * 1024 * 1024;

struct CalculatedMemoryStats {
    peak_rss_bytes: u64,
    avg_rss_bytes: u64,
    p50_rss_bytes: u64,
    p90_rss_bytes: u64,
    time_above_100mb_ms: u64,
    time_above_500mb_ms: u64,
    time_above_1gb_ms: u64,
}

fn calculate_memory_stats(samples: &[MemorySample], duration_ms: u64) -> CalculatedMemoryStats {
    if samples.is_empty() {
        return CalculatedMemoryStats {
            peak_rss_bytes: 0,
            avg_rss_bytes: 0,
            p50_rss_bytes: 0,
            p90_rss_bytes: 0,
            time_above_100mb_ms: 0,
            time_above_500mb_ms: 0,
            time_above_1gb_ms: 0,
        };
    }

    let mut rss_values: Vec<u64> = samples.iter().map(|s| s.rss_bytes).collect();
    rss_values.sort();

    let n = rss_values.len();
    let peak_rss_bytes = rss_values[n - 1];
    let avg_rss_bytes = (rss_values.iter().map(|&v| v as u128).sum::<u128>() / n as u128) as u64;

    let p50_rss_bytes = rss_values[percentile_index(n, 50.0)];
    let p90_rss_bytes = rss_values[percentile_index(n, 90.0)];

    let elapsed_values: Vec<u64> = samples.iter().map(|s| s.elapsed_ms).collect();
    let deltas = sample_deltas(&elapsed_values);

    let (mut time_above_100mb_ms, mut time_above_500mb_ms, mut time_above_1gb_ms) = samples
        .iter()
        .zip(deltas.iter())
        .fold((0_u64, 0_u64, 0_u64), |(a100, a500, a1g), (s, &d)| {
            (
                a100 + if s.rss_bytes > MB_100 { d } else { 0 },
                a500 + if s.rss_bytes > MB_500 { d } else { 0 },
                a1g + if s.rss_bytes > GB_1 { d } else { 0 },
            )
        });

    // Account for the interval from the last sample to process exit,
    // using the last sample's RSS value as the best estimate.
    let sum_of_deltas: u64 = deltas.iter().sum();
    let final_delta = duration_ms.saturating_sub(sum_of_deltas);
    if final_delta > 0 {
        let last = &samples[samples.len() - 1];
        if last.rss_bytes > MB_100 {
            time_above_100mb_ms += final_delta;
        }
        if last.rss_bytes > MB_500 {
            time_above_500mb_ms += final_delta;
        }
        if last.rss_bytes > GB_1 {
            time_above_1gb_ms += final_delta;
        }
    }

    CalculatedMemoryStats {
        peak_rss_bytes,
        avg_rss_bytes,
        p50_rss_bytes,
        p90_rss_bytes,
        time_above_100mb_ms,
        time_above_500mb_ms,
        time_above_1gb_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::basic(
        &["my_module::test_foo", "--exact", "--nocapture"],
        Some("my_module::test_foo")
    )]
    #[case::leading_flags(
        &["--some-flag", "test_name"],
        Some("test_name")
    )]
    #[case::skips_option_values(
        &["--test-threads", "1", "my_test", "--exact"],
        Some("my_test")
    )]
    #[case::skips_forward_slash_path(
        &["src/tests/foo.rs", "my_test"],
        Some("my_test")
    )]
    #[case::skips_backslash_path(
        &["src\\tests\\foo.rs", "my_test"],
        Some("my_test")
    )]
    #[case::only_path_arg(&["src/tests/foo.rs"], None)]
    #[case::empty(&[], None)]
    #[case::only_flags(&["--exact", "--nocapture"], None)]
    fn extract_test_name_cases(#[case] args: &[&str], #[case] expected: Option<&str>) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(extract_test_name(&args), expected.map(String::from));
    }

    #[test]
    fn test_calculate_cpu_stats_empty() {
        let stats = calculate_cpu_stats(&[], 0);
        assert_eq!(stats.peak_cpu, 0.0);
        assert_eq!(stats.avg_cpu, 0.0);
    }

    #[test]
    fn test_calculate_cpu_stats_basic() {
        let samples = vec![
            CpuSample {
                elapsed_ms: 50,
                cpu_threads: 1.0,
            },
            CpuSample {
                elapsed_ms: 100,
                cpu_threads: 2.0,
            },
            CpuSample {
                elapsed_ms: 150,
                cpu_threads: 3.0,
            },
            CpuSample {
                elapsed_ms: 200,
                cpu_threads: 2.0,
            },
            CpuSample {
                elapsed_ms: 250,
                cpu_threads: 1.0,
            },
        ];
        let stats = calculate_cpu_stats(&samples, 250);
        assert_eq!(stats.peak_cpu, 3.0);
        assert!((stats.avg_cpu - 1.8).abs() < 0.01);
        assert!(stats.time_above_1t_ms > 0);
        assert!(stats.time_above_2t_ms > 0);
    }

    #[test]
    fn test_calculate_cpu_stats_variable_spacing() {
        // Simulate scheduler jitter: non-uniform sample intervals
        let samples = vec![
            CpuSample {
                elapsed_ms: 50,
                cpu_threads: 2.5,
            },
            CpuSample {
                elapsed_ms: 120, // 70ms gap (jitter)
                cpu_threads: 3.0,
            },
            CpuSample {
                elapsed_ms: 160, // 40ms gap
                cpu_threads: 0.5,
            },
        ];
        let stats = calculate_cpu_stats(&samples, 160);
        // time_above_2t: first two samples qualify (2.5 and 3.0)
        // deltas: 50 + 70 = 120ms
        assert_eq!(stats.time_above_2t_ms, 120);
        // time_above_1t: same first two qualify
        assert_eq!(stats.time_above_1t_ms, 120);
    }

    #[test]
    fn test_calculate_memory_stats_empty() {
        let stats = calculate_memory_stats(&[], 0);
        assert_eq!(stats.peak_rss_bytes, 0);
        assert_eq!(stats.avg_rss_bytes, 0);
    }

    #[test]
    fn test_calculate_memory_stats_basic() {
        let samples = vec![
            MemorySample {
                elapsed_ms: 50,
                rss_bytes: 50 * 1024 * 1024,
            },
            MemorySample {
                elapsed_ms: 100,
                rss_bytes: 150 * 1024 * 1024,
            },
            MemorySample {
                elapsed_ms: 150,
                rss_bytes: 200 * 1024 * 1024,
            },
            MemorySample {
                elapsed_ms: 200,
                rss_bytes: 600 * 1024 * 1024,
            },
            MemorySample {
                elapsed_ms: 250,
                rss_bytes: 100 * 1024 * 1024,
            },
        ];
        let stats = calculate_memory_stats(&samples, 250);
        assert_eq!(stats.peak_rss_bytes, 600 * 1024 * 1024);
        // 150MB, 200MB, 600MB are above 100MB; deltas: 50+50+50 = 150ms
        assert_eq!(stats.time_above_100mb_ms, 150);
        // 600MB is above 500MB; delta: 50ms
        assert_eq!(stats.time_above_500mb_ms, 50);
        assert_eq!(stats.time_above_1gb_ms, 0);
    }

    #[test]
    fn test_calculate_memory_stats_thresholds() {
        let samples = vec![
            MemorySample {
                elapsed_ms: 50,
                rss_bytes: 2 * 1024 * 1024 * 1024,
            }, // 2GB
        ];
        let stats = calculate_memory_stats(&samples, 50);
        assert_eq!(stats.time_above_100mb_ms, 50);
        assert_eq!(stats.time_above_500mb_ms, 50);
        assert_eq!(stats.time_above_1gb_ms, 50);
    }

    #[test]
    fn test_calculate_memory_stats_variable_spacing() {
        // Non-uniform intervals to verify delta-based computation
        let samples = vec![
            MemorySample {
                elapsed_ms: 60,
                rss_bytes: 200 * 1024 * 1024, // 200MB
            },
            MemorySample {
                elapsed_ms: 180,              // 120ms gap
                rss_bytes: 600 * 1024 * 1024, // 600MB
            },
            MemorySample {
                elapsed_ms: 210,             // 30ms gap
                rss_bytes: 50 * 1024 * 1024, // 50MB
            },
        ];
        let stats = calculate_memory_stats(&samples, 210);
        // above 100MB: first two samples, deltas: 60 + 120 = 180ms
        assert_eq!(stats.time_above_100mb_ms, 180);
        // above 500MB: second sample only, delta: 120ms
        assert_eq!(stats.time_above_500mb_ms, 120);
    }

    #[test]
    fn host_stats_none_without_samples() {
        assert!(calculate_host_stats(&[], 0, 1000).is_none());
    }

    #[test]
    fn host_stats_weight_saturation_by_sample_span() {
        // (start_ms, end_ms, busy fraction): 0-100 busy, 100-150 saturated, 150-300
        // saturated, and the last value covers 300-400 until exit.
        let samples = [(0, 100, 0.5), (100, 150, 0.95), (150, 300, 0.90)];
        let stats = calculate_host_stats(&samples, 300, 400).expect("host stats");
        assert_eq!(stats.saturated_ms, 50 + 150 + 100);
        let busy_ms = 0.5 * 100.0 + 0.95 * 50.0 + 0.90 * (150.0 + 100.0);
        assert!((stats.avg_cpu - busy_ms / 400.0).abs() < 1e-9);
    }

    #[test]
    fn host_stats_do_not_count_an_unmeasured_gap() {
        // The reads at 60 and 110 ms gave no sample, so 10-110 ms is not measured.
        let samples = [(0, 10, 0.1), (110, 160, 0.95), (160, 300, 0.1)];
        let stats = calculate_host_stats(&samples, 300, 300).expect("host stats");
        assert_eq!(stats.saturated_ms, 50);
    }

    #[test]
    fn host_stats_do_not_extend_the_last_sample_past_a_failed_read() {
        // The read at 310 ms failed: 260-360 ms is not measured.
        let samples = [(0, 210, 0.1), (210, 260, 0.95)];
        let stats = calculate_host_stats(&samples, 310, 360).expect("host stats");
        assert_eq!(stats.saturated_ms, 50);
    }

    #[test]
    fn test_sample_deltas() {
        assert_eq!(sample_deltas(&[]), Vec::<u64>::new());
        assert_eq!(sample_deltas(&[50]), vec![50]);
        assert_eq!(sample_deltas(&[50, 100, 150]), vec![50, 50, 50]);
        assert_eq!(sample_deltas(&[50, 120, 160]), vec![50, 70, 40]);
    }

    mod proptest_percentile {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn percentile_index_always_in_bounds(
                len in 1_usize..=10_000,
                pct in 0.0_f64..=100.0,
            ) {
                let idx = percentile_index(len, pct);
                prop_assert!(idx < len, "index {} out of bounds for len {}", idx, len);
            }

            #[test]
            fn percentile_index_monotonic(
                len in 2_usize..=1_000,
                pct_a in 0.0_f64..=100.0,
                pct_b in 0.0_f64..=100.0,
            ) {
                let (lo, hi) = if pct_a <= pct_b { (pct_a, pct_b) } else { (pct_b, pct_a) };
                let idx_lo = percentile_index(len, lo);
                let idx_hi = percentile_index(len, hi);
                prop_assert!(
                    idx_lo <= idx_hi,
                    "percentile_index not monotonic: p{}={} > p{}={}",
                    lo, idx_lo, hi, idx_hi
                );
            }

            #[test]
            fn percentile_100_returns_last(len in 1_usize..=10_000) {
                let idx = percentile_index(len, 100.0);
                prop_assert_eq!(idx, len - 1);
            }
        }
    }
}
