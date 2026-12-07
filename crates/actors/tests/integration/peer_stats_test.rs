use irys_actors::peer_stats::{BandwidthRating, BandwidthWindow, PeerStats};
use irys_domain::ChunkTimeRecord;
use irys_types::PartitionChunkOffset;
use std::time::{Duration, Instant};
#[cfg(test)]
use tokio::test;

// Configurable chunk size for tests
const CHUNK_SIZE: u64 = 32; // 32 bytes for sanity checks (normally 256KiB)
const TARGET_BANDWIDTH_MBPS: usize = 50; // 50 MB/s target
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

fn create_test_peer_stats() -> PeerStats {
    PeerStats::new(TARGET_BANDWIDTH_MBPS, CHUNK_SIZE, DEFAULT_TIMEOUT)
}

fn create_chunk_time_record(duration_ms: u64) -> ChunkTimeRecord {
    ChunkTimeRecord {
        duration: Duration::from_millis(duration_ms),
        chunk_offset: PartitionChunkOffset::from(0),
        start_time: Instant::now(),
        completion_time: Instant::now(),
    }
}

#[test]
async fn test_new_peer_stats_initialization() {
    let stats = create_test_peer_stats();

    assert_eq!(stats.chunk_size, CHUNK_SIZE);
    assert_eq!(stats.bandwidth_rating, BandwidthRating::Medium);
    assert_eq!(stats.timeout, DEFAULT_TIMEOUT);
    assert_eq!(stats.consecutive_failures, 0);
    assert_eq!(stats.active_requests, 0);
    assert!(stats.baseline_concurrency > 0);
    assert!(stats.current_max_concurrency <= stats.max_concurrency);
    assert_eq!(stats.average_completion_time(), Duration::from_millis(100));
}

#[test]
async fn test_request_lifecycle_tracking() {
    let mut stats = create_test_peer_stats();

    // Initially no active requests
    assert_eq!(stats.active_requests, 0);

    // Start a request
    stats.record_request_started();
    assert_eq!(stats.active_requests, 1);

    // Start another request
    stats.record_request_started();
    assert_eq!(stats.active_requests, 2);

    // Complete one request
    let chunk_record = create_chunk_time_record(150);
    stats.record_request_completed(chunk_record);
    assert_eq!(stats.active_requests, 1);
    assert_eq!(stats.consecutive_failures, 0);

    // Fail the other request
    stats.record_request_failed();
    assert_eq!(stats.active_requests, 0);
    assert_eq!(stats.consecutive_failures, 1);
}

#[test]
async fn test_consecutive_failures_tracking() {
    let mut stats = create_test_peer_stats();

    // Multiple failures should increment counter
    stats.record_request_failed();
    assert_eq!(stats.consecutive_failures, 1);

    stats.record_request_failed();
    assert_eq!(stats.consecutive_failures, 2);

    stats.record_request_failed();
    assert_eq!(stats.consecutive_failures, 3);

    // Successful completion should reset failures
    let chunk_record = create_chunk_time_record(100);
    stats.record_request_started();
    stats.record_request_completed(chunk_record);
    assert_eq!(stats.consecutive_failures, 0);
}

#[test]
async fn test_completion_time_tracking() {
    let mut stats = create_test_peer_stats();

    // Record several completion times
    let times = vec![100, 150, 200, 120, 180];
    for time in &times {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(*time);
        stats.record_request_completed(chunk_record);
    }

    // Average should be calculated correctly
    let expected_avg = times.iter().sum::<u64>() / times.len() as u64;
    assert_eq!(
        stats.average_completion_time().as_millis() as u64,
        expected_avg
    );

    // Completion time samples should contain the recorded times
    assert_eq!(stats.completion_time_samples.len(), times.len());
}

#[test]
async fn test_bandwidth_window_functionality() {
    let mut window = BandwidthWindow::new(Duration::from_secs(2));
    let mut now = Instant::now();

    // Initially no bytes transferred
    assert_eq!(window.bytes_per_second_at(now), 0);

    // Add some bytes
    window.add_bytes_at(CHUNK_SIZE, now);

    // Advance time to ensure elapsed time calculation works
    now += Duration::from_millis(100);

    // Should have some throughput now
    let throughput = window.bytes_per_second_at(now);
    assert!(throughput > 0);

    // Add more bytes within the window
    window.add_bytes_at(CHUNK_SIZE * 2, now);

    // Throughput should reflect total bytes added
    let new_throughput = window.bytes_per_second_at(now);
    assert!(new_throughput >= throughput);
}

#[test]
async fn test_bandwidth_window_expiration() {
    let mut window = BandwidthWindow::new(Duration::from_millis(500));
    let mut now = Instant::now();

    // Add bytes
    window.add_bytes_at(CHUNK_SIZE, now);

    // Advance time to establish elapsed time
    now += Duration::from_millis(100);

    let initial_throughput = window.bytes_per_second_at(now);
    assert!(initial_throughput > 0);

    // Advance past window expiration
    now += Duration::from_millis(600);

    // Old data should have expired, throughput should be 0 or very low
    let expired_throughput = window.bytes_per_second_at(now);
    assert!(expired_throughput < initial_throughput);

    // Adding new bytes should create fresh throughput measurement
    window.add_bytes_at(CHUNK_SIZE * 2, now);

    // Advance slightly for calculation
    now += Duration::from_millis(50);

    let fresh_throughput = window.bytes_per_second_at(now);
    assert!(fresh_throughput > 0);
}

#[test]
async fn test_bandwidth_window_buckets() {
    let mut window = BandwidthWindow::new(Duration::from_secs(3));
    let mut now = Instant::now();

    // Add bytes in different time periods
    window.add_bytes_at(CHUNK_SIZE, now);

    // Advance to new bucket
    now += Duration::from_millis(1100);
    window.add_bytes_at(CHUNK_SIZE * 2, now);
    let mid_time = now;

    // Advance to another new bucket
    now += Duration::from_millis(1100);
    window.add_bytes_at(CHUNK_SIZE, now);

    // Should have throughput that accounts for all buckets within the window:
    // 4 * CHUNK_SIZE across exactly 2.2s elapsed since the oldest bucket.
    let total_throughput = window.bytes_per_second_at(now);
    let expected_bps = ((4 * CHUNK_SIZE) as f64 / 2.2) as u64;
    assert_eq!(total_throughput, expected_bps);

    // Querying at an earlier timestamp must ignore buckets recorded after `now`.
    let expected_mid_bps = ((3 * CHUNK_SIZE) as f64 / 1.1) as u64;
    assert_eq!(window.bytes_per_second_at(mid_time), expected_mid_bps);
}

#[test]
async fn test_bandwidth_window_out_of_order_write() {
    let mut window = BandwidthWindow::new(Duration::from_secs(10));
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(1);
    let t2 = t0 + Duration::from_secs(2);

    window.add_bytes_at(100, t0);
    window.add_bytes_at(200, t2);
    // Out-of-order write at t1 must land in a t1 bucket (not merge into t2),
    // so querying at t1 observes both t0 and t1 while excluding t2.
    window.add_bytes_at(400, t1);

    assert_eq!(window.bytes_per_second_at(t1), 500);
    assert_eq!(window.bytes_per_second_at(t2), 350);
}

#[test]
async fn test_health_score_calculation() {
    let mut stats = create_test_peer_stats();

    // Fresh stats should have decent health score
    let initial_score = stats.health_score();
    assert!(initial_score > 0.5);

    // Successful completions should improve health
    for _ in 0..3 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(100);
        stats.record_request_completed(chunk_record);
    }
    let good_score = stats.health_score();
    assert!(good_score >= initial_score);

    // Failures should decrease health score
    stats.record_request_failed();
    stats.record_request_failed();
    stats.record_request_failed();
    let bad_score = stats.health_score();
    assert!(bad_score < good_score);

    // Health score should be clamped between 0.0 and 1.0
    assert!((0.0..=1.0).contains(&bad_score));
}

#[test]
async fn test_throughput_stability_detection() {
    let mut stats = create_test_peer_stats();
    let mut now = Instant::now();

    // Initially should not be stable (no data)
    assert!(!stats.is_throughput_stable_at(now));

    // Add consistent throughput data with some spacing to establish windows
    for i in 0..10 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(100); // Consistent timing
        stats.record_request_completed_at(chunk_record, now);

        // Advance time every few iterations to establish different time windows
        if i % 3 == 0 {
            now += Duration::from_millis(200);
        }
    }

    // After establishing some data across time windows, check stability
    let is_stable = stats.is_throughput_stable_at(now);
    assert!(is_stable);
}

#[test]
async fn test_throughput_improvement_detection() {
    let mut stats = create_test_peer_stats();
    let mut now = Instant::now();

    // Initially should not be improving (no baseline)
    assert!(!stats.is_throughput_improving_at(now));

    // Establish a baseline in the medium/long-term windows with slower completions
    // We need to space these out over a longer period to ensure they establish
    // a different baseline than the short-term window
    for _ in 0..5 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(200); // Slower
        stats.record_request_completed_at(chunk_record, now);

        // Space out requests significantly to establish different time windows
        // We need gaps large enough that the later "fast" requests won't be
        // averaged with these early "slow" requests in the short-term window
        now += Duration::from_millis(2500); // 2.5 seconds between requests
    }

    // At this point we've simulated ~12.5 seconds, so the medium-term window
    // should have a good baseline of slow requests

    // Now add much faster completions to the short-term window
    // Do these quickly so they establish a different short-term average
    for _ in 0..5 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(50); // Much faster
        stats.record_request_completed_at(chunk_record, now);

        // Small advance between fast requests
        now += Duration::from_millis(100);
    }

    // Advance slightly for the windows to update
    now += Duration::from_millis(100);

    // Debug the actual throughput values
    let short = stats.short_term_bandwidth_bps_at(now);
    let medium = stats.medium_term_bandwidth_bps_at(now);
    let long = stats.long_term_bandwidth_bps_at(now);

    println!("Throughput values:");
    println!("  Short term (10s): {} bytes/s", short);
    println!("  Medium term (30s): {} bytes/s", medium);
    println!("  Long term (300s): {} bytes/s", long);

    // Check improvement detection
    let is_improving = stats.is_throughput_improving_at(now);
    println!("  Is improving: {}", is_improving);

    // Now we should see improvement since recent performance (fast requests)
    // should be better than the earlier baseline (slow requests)
    assert!(is_improving);
}

#[test]
async fn test_available_concurrency_calculation() {
    let mut stats = create_test_peer_stats();

    // Initially should have some available concurrency
    let initial_available = stats.available_concurrency();
    assert!(initial_available > 0);

    // Record some activity to establish bandwidth usage
    for _ in 0..3 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(100);
        stats.record_request_completed(chunk_record);
    }

    let available_after_activity = stats.available_concurrency();

    // Available concurrency should be a reasonable number
    assert!(available_after_activity <= stats.max_concurrency);
}

#[test]
async fn test_bandwidth_rating_initialization() {
    // Test different bandwidth targets affect initialization
    let low_bandwidth_stats = PeerStats::new(20, CHUNK_SIZE, DEFAULT_TIMEOUT);
    let high_bandwidth_stats = PeerStats::new(100, CHUNK_SIZE, DEFAULT_TIMEOUT);

    // Both should start with Medium rating by default
    assert_eq!(
        low_bandwidth_stats.bandwidth_rating,
        BandwidthRating::Medium
    );
    assert_eq!(
        high_bandwidth_stats.bandwidth_rating,
        BandwidthRating::Medium
    );

    // With very small test chunks, concurrency might be capped by overhead calculations
    // Let's verify they're at least not smaller than expected
    assert!(high_bandwidth_stats.max_concurrency >= low_bandwidth_stats.max_concurrency);

    // Test with realistic chunk sizes to verify the logic works properly
    const REALISTIC_CHUNK_SIZE: u64 = 256 * 1024; // 256 KiB
    let low_realistic = PeerStats::new(20, REALISTIC_CHUNK_SIZE, DEFAULT_TIMEOUT);
    let high_realistic = PeerStats::new(100, REALISTIC_CHUNK_SIZE, DEFAULT_TIMEOUT);

    // The 10 MiB sweep is the ceiling. Every fresh peer starts at 20.
    assert!(low_realistic.max_concurrency >= 40);
    assert!(high_realistic.max_concurrency >= 40);
    assert!(high_realistic.max_concurrency >= low_realistic.max_concurrency);
    assert_eq!(high_realistic.baseline_concurrency, 20);
    assert_eq!(low_realistic.baseline_concurrency, 20);
    assert_eq!(
        low_realistic.available_concurrency(),
        low_realistic.baseline_concurrency
    );
    assert_eq!(
        high_realistic.available_concurrency(),
        high_realistic.baseline_concurrency
    );
}

#[test]
async fn test_completion_time_samples_circular_buffer() {
    let mut stats = create_test_peer_stats();

    // Fill beyond the circular buffer capacity (50 samples)
    for i in 0..60 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(100 + i);
        stats.record_request_completed(chunk_record);
    }

    // Should not exceed the buffer size
    assert_eq!(stats.completion_time_samples.len(), 50);
}

#[test]
async fn test_expected_bandwidth_usage() {
    let mut stats = create_test_peer_stats();

    // Record some completion times to establish a realistic average
    let completion_times = vec![80, 120, 100, 90, 110]; // milliseconds
    for time_ms in completion_times {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(time_ms);
        stats.record_request_completed(chunk_record);
    }

    let expected = stats.expected_bandwidth_bps();
    assert!(expected > 0.0);

    // Should be based on chunk size and average completion time
    let manual_calc = stats.chunk_size as f64 / stats.average_completion_time().as_secs_f64();
    assert_eq!(expected, manual_calc);

    // Verify the calculation makes sense - with small test chunks and ~100ms completion time
    // we should get a reasonable bandwidth usage value
    assert!(expected >= 0.0); // At minimum should be non-negative
}

#[test]
async fn test_large_chunk_size_scenario() {
    const LARGE_CHUNK_SIZE: u64 = 256 * 1024; // 256 KiB - realistic size
    let mut stats = PeerStats::new(TARGET_BANDWIDTH_MBPS, LARGE_CHUNK_SIZE, DEFAULT_TIMEOUT);

    // Should handle large chunk sizes appropriately
    assert_eq!(stats.chunk_size, LARGE_CHUNK_SIZE);
    assert!(stats.baseline_concurrency > 0);
    assert!(stats.max_concurrency > 0);

    // Record some realistic completion times for large chunks
    let realistic_completion_times = vec![2000, 2500, 1800, 2200, 2100]; // 2-2.5 seconds for 256KB chunks
    for time_ms in realistic_completion_times {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(time_ms);
        stats.record_request_completed(chunk_record);
    }

    // Now bandwidth calculations should work with realistic completion times
    let expected_usage = stats.expected_bandwidth_bps();
    assert!(expected_usage > 0.0);

    // Verify the average completion time was updated
    assert!(stats.average_completion_time().as_millis() > 100); // Should be much higher than default 100ms
    assert!(stats.average_completion_time().as_millis() < 3000); // But reasonable for large chunks

    // Available concurrency should be calculated based on realistic bandwidth usage
    let available_concurrency = stats.available_concurrency();
    assert!(available_concurrency <= stats.max_concurrency);
}

#[test]
async fn test_multi_window_bandwidth_tracking() {
    let mut stats = create_test_peer_stats();
    let mut now = Instant::now();

    // Add data to establish different bandwidth measurements across windows
    for _ in 0..10 {
        stats.record_request_started();
        let chunk_record = create_chunk_time_record(100);
        stats.record_request_completed_at(chunk_record, now);

        // Advance time to distribute across time
        now += Duration::from_millis(50);
    }

    // All bandwidth windows should have some throughput
    let short_term = stats.short_term_bandwidth_bps_at(now);
    let medium_term = stats.medium_term_bandwidth_bps_at(now);
    let long_term = stats.long_term_bandwidth_bps_at(now);

    // All should be non-zero if we have recent activity
    assert!(short_term > 0);
    assert!(medium_term > 0);
    assert!(long_term > 0);
}

#[test]
async fn delivered_bytes_ramp_a_256kib_peer_to_the_sweep_ceiling() {
    const CHUNK: u64 = 256 * 1024;
    let mut stats = PeerStats::new(100, CHUNK, DEFAULT_TIMEOUT);
    let mut now = Instant::now();
    // Enough bytes that a few seconds of scheduling still clears the ramp.
    for _ in 0..800 {
        stats.record_request_started();
        stats.record_request_completed_at(create_chunk_time_record(100), now);
    }
    now += Duration::from_millis(20);
    assert!(stats.short_term_bandwidth_bps_at(now) > 0);
    assert!(
        stats.available_concurrency_at(now) >= 40,
        "available {}, max {}",
        stats.available_concurrency_at(now),
        stats.max_concurrency
    );
}

/// Each timeout halves the in-flight allowance from the 20-slot baseline.
/// One failure is 10, two are 5, and three are 2, all above the floor, so a
/// shift that is short or long by one fails. The fourth failure is the floor
/// of 1. A completed request clears the streak.
#[test]
async fn consecutive_timeouts_shrink_inflight_before_any_bytes_and_a_success_recovers() {
    const CHUNK: u64 = 256 * 1024;
    let mut stats = PeerStats::new(100, CHUNK, DEFAULT_TIMEOUT);
    assert_eq!(stats.available_concurrency(), 20);

    stats.record_request_started();
    stats.record_request_failed();
    assert_eq!(stats.available_concurrency(), 10);

    stats.record_request_started();
    stats.record_request_failed();
    assert_eq!(stats.available_concurrency(), 5);

    stats.record_request_started();
    stats.record_request_failed();
    assert_eq!(stats.available_concurrency(), 2);

    stats.record_request_started();
    stats.record_request_failed();
    let shrunk = stats.available_concurrency();
    assert_eq!(shrunk, 1);

    stats.record_request_started();
    stats.record_request_completed(create_chunk_time_record(100));
    assert_eq!(stats.consecutive_failures, 0);
    assert!(
        stats.available_concurrency() > shrunk,
        "success left the allowance at {}",
        stats.available_concurrency()
    );
}
