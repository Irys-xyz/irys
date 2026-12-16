use irys_types::BlockHash;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tracing::{debug, warn};

const MAX_PROCESSING_BLOCKS_QUEUE_SIZE: usize = 100;

const MAX_LAST_BLOCK_VALIDATION_ERRORS: usize = 10;

/// Error type for waiting for an empty queue slot with validation awareness
#[derive(Debug, Clone)]
pub enum WaitForQueueSlotError {
    /// All retry attempts were exhausted with no active validations running
    MaxAttemptsExceeded { attempts: usize, queue_depth: usize },
}

impl std::fmt::Display for WaitForQueueSlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MaxAttemptsExceeded {
                attempts,
                queue_depth,
            } => {
                write!(
                    f,
                    "Failed to get queue slot after {} attempts with no active validations (queue depth: {})",
                    attempts, queue_depth
                )
            }
        }
    }
}

impl std::error::Error for WaitForQueueSlotError {}

/// Diagnostic information about chain synchronization errors and events.
/// This struct is public with private fields and provides public methods for recording
/// and retrieving diagnostic information.
#[derive(Clone, Debug, Default)]
pub struct SyncDiagnosticInfo {
    total_block_validation_errors: usize,
    last_block_validation_errors: VecDeque<(String, SystemTime)>,
    last_vdf_step: Option<(u64, SystemTime)>,
    total_block_processing_errors: usize,
    last_block_processing_errors: VecDeque<(String, SystemTime)>,
    total_data_pull_errors: usize,
    last_data_pull_errors: VecDeque<(String, SystemTime)>,
    latest_successfully_processed_block_info: (BlockHash, Option<SystemTime>),
    /// Currently running block validations: block_hash -> start_time
    active_validations: HashMap<BlockHash, SystemTime>,
}

impl SyncDiagnosticInfo {
    pub fn new() -> Self {
        Self::default()
    }

    fn record_error(total: &mut usize, recent: &mut VecDeque<(String, SystemTime)>, error: String) {
        *total += 1;
        recent.push_back((error, SystemTime::now()));
        if recent.len() > MAX_LAST_BLOCK_VALIDATION_ERRORS {
            recent.pop_front();
        }
    }

    /// Record that a block validation has started
    pub fn record_validation_started(&mut self, block_hash: BlockHash) {
        self.active_validations
            .insert(block_hash, SystemTime::now());
    }

    /// Record that a block validation has finished (success or failure)
    pub fn record_validation_finished(&mut self, block_hash: &BlockHash) {
        self.active_validations.remove(block_hash);
    }

    /// Get the number of currently active validations
    pub fn active_validations_count(&self) -> usize {
        self.active_validations.len()
    }

    /// Check if there are any active validations
    pub fn has_active_validations(&self) -> bool {
        !self.active_validations.is_empty()
    }

    pub fn record_block_validation_error(&mut self, error: String) {
        Self::record_error(
            &mut self.total_block_validation_errors,
            &mut self.last_block_validation_errors,
            error,
        );
    }

    pub fn record_vdf_step(&mut self, step_number: u64) {
        self.last_vdf_step = Some((step_number, SystemTime::now()));
    }

    pub fn record_block_processing_error(&mut self, error: String) {
        Self::record_error(
            &mut self.total_block_processing_errors,
            &mut self.last_block_processing_errors,
            error,
        );
    }

    pub fn record_data_pull_error(&mut self, error: String) {
        Self::record_error(
            &mut self.total_data_pull_errors,
            &mut self.last_data_pull_errors,
            error,
        );
    }

    pub fn record_latest_processed_block_success(&mut self, block_hash: BlockHash) {
        self.latest_successfully_processed_block_info = (block_hash, Some(SystemTime::now()));
    }

    /// Format diagnostic information as a human-readable string
    pub fn format_summary(&self) -> String {
        fn format_timestamp(time: &SystemTime) -> String {
            match time.duration_since(SystemTime::UNIX_EPOCH) {
                Ok(duration) => {
                    // Format as Unix timestamp with milliseconds for precision
                    format!("{}.{:03}", duration.as_secs(), duration.subsec_millis())
                }
                Err(_) => "invalid_time".to_string(),
            }
        }

        fn push_error_section(
            output: &mut String,
            total_label: &str,
            recent_label: &str,
            total: usize,
            recent: &VecDeque<(String, SystemTime)>,
        ) {
            output.push_str(&format!("{total_label}: {total}\n"));
            if !recent.is_empty() {
                output.push_str(&format!(
                    "{recent_label} (most recent {MAX_LAST_BLOCK_VALIDATION_ERRORS}):\n"
                ));
                for (error, timestamp) in recent.iter().rev() {
                    output.push_str(&format!("  - [{}] {error}\n", format_timestamp(timestamp)));
                }
            }
            output.push('\n');
        }

        let mut output = String::from("=== Chain Sync Diagnostics ===\n");
        push_error_section(
            &mut output,
            "Total block validation errors",
            "Last validation errors",
            self.total_block_validation_errors,
            &self.last_block_validation_errors,
        );
        push_error_section(
            &mut output,
            "Total block processing errors",
            "Last processing errors",
            self.total_block_processing_errors,
            &self.last_block_processing_errors,
        );
        push_error_section(
            &mut output,
            "Total data pull errors",
            "Last data pull errors",
            self.total_data_pull_errors,
            &self.last_data_pull_errors,
        );

        // VDF status
        output.push_str("VDF Status:\n");
        if let Some((step_number, timestamp)) = self.last_vdf_step {
            output.push_str(&format!(
                "  - Last recorded step: {} at {}\n",
                step_number,
                format_timestamp(&timestamp)
            ));
        } else {
            output.push_str("  - No VDF steps recorded yet\n");
        }
        output.push('\n');

        // Last successful block
        let (block_hash, timestamp_opt) = &self.latest_successfully_processed_block_info;
        if let Some(timestamp) = timestamp_opt {
            output.push_str(&format!(
                "Last successful block: {} at {}\n",
                block_hash,
                format_timestamp(timestamp)
            ));
        } else {
            output.push_str("Last successful block: None\n");
        }
        output.push('\n');

        // Active validations
        output.push_str(&format!(
            "Active validations: {}\n",
            self.active_validations.len()
        ));
        if !self.active_validations.is_empty() {
            output.push_str("Currently validating blocks:\n");
            for (block_hash, start_time) in &self.active_validations {
                let elapsed = start_time
                    .elapsed()
                    .map(|d| format!("{:.1}s ago", d.as_secs_f64()))
                    .unwrap_or_else(|_| "unknown".to_string());
                output.push_str(&format!("  - {} (started {})\n", block_hash, elapsed));
            }
        }

        output.push_str("===");
        output
    }
}

/// State tracking for chain synchronization.
/// Tracks sync progress, validation queue, and diagnostic information.
#[derive(Clone, Debug, Default)]
pub struct ChainSyncState {
    syncing: Arc<AtomicBool>,
    trusted_sync: Arc<AtomicBool>,
    sync_target_height: Arc<AtomicUsize>,
    highest_processed_block: Arc<AtomicUsize>,
    switch_to_full_validation_at_height: Arc<RwLock<Option<usize>>>,
    gossip_broadcast_enabled: Arc<AtomicBool>,
    gossip_reception_enabled: Arc<AtomicBool>,
    diagnostic_info: Arc<RwLock<SyncDiagnosticInfo>>,
}

macro_rules! atomic_accessors {
    ($(
        $(#[$get_meta:meta])*
        $getter:ident $(, $(#[$set_meta:meta])* $setter:ident)? => $field:ident : $ty:ty;
    )*) => {
        $(
            $(#[$get_meta])*
            pub fn $getter(&self) -> $ty {
                self.$field.load(Ordering::Relaxed)
            }
            $(
                $(#[$set_meta])*
                pub fn $setter(&self, value: $ty) {
                    self.$field.store(value, Ordering::Relaxed);
                }
            )?
        )*
    };
}

macro_rules! diagnostic_delegates {
    ($(
        $(#[$meta:meta])*
        $mode:ident $name:ident ( $($arg:ident : $arg_ty:ty),* ) $(-> $ret:ty)? => $inner:ident;
    )*) => {
        $(
            diagnostic_delegates!(@one $(#[$meta])* $mode $name ( $($arg : $arg_ty),* ) $(-> $ret)? => $inner);
        )*
    };
    (@one $(#[$meta:meta])* write $name:ident ( $($arg:ident : $arg_ty:ty),* ) $(-> $ret:ty)? => $inner:ident) => {
        $(#[$meta])*
        pub fn $name(&self, $($arg : $arg_ty),*) $(-> $ret)? {
            self.diagnostic_info.write().unwrap().$inner($($arg),*)
        }
    };
    (@one $(#[$meta:meta])* read $name:ident ( $($arg:ident : $arg_ty:ty),* ) $(-> $ret:ty)? => $inner:ident) => {
        $(#[$meta])*
        pub fn $name(&self, $($arg : $arg_ty),*) $(-> $ret)? {
            self.diagnostic_info.read().unwrap().$inner($($arg),*)
        }
    };
}

impl ChainSyncState {
    /// Creates a new ChainSyncState with a given syncing flag and sync_height = 0
    pub fn new(is_syncing: bool, is_trusted_sync: bool) -> Self {
        Self {
            syncing: Arc::new(AtomicBool::new(is_syncing)),
            trusted_sync: Arc::new(AtomicBool::new(is_trusted_sync)),
            sync_target_height: Arc::new(AtomicUsize::new(0)),
            highest_processed_block: Arc::new(AtomicUsize::new(0)),
            switch_to_full_validation_at_height: Arc::new(RwLock::new(None)),
            gossip_broadcast_enabled: Arc::new(AtomicBool::new(true)),
            gossip_reception_enabled: Arc::new(AtomicBool::new(true)),
            diagnostic_info: Arc::new(RwLock::new(SyncDiagnosticInfo::new())),
        }
    }

    atomic_accessors! {
        /// Returns whether the gossip service is currently syncing
        is_syncing => syncing: bool;
        /// Returns the current sync height
        sync_target_height,
        /// Sets the current sync height. During syncing, the gossip won't
        /// accept blocks higher than this height
        set_sync_target_height => sync_target_height: usize;
        /// Highest pre-validated block height. Set by the irys_p2p::block_pool::BlockPool
        highest_processed_block => highest_processed_block: usize;
        /// Returns whether gossip broadcast is enabled
        is_gossip_broadcast_enabled,
        /// Sets whether gossip broadcast is enabled
        set_gossip_broadcast_enabled => gossip_broadcast_enabled: bool;
        /// Returns whether gossip reception is enabled
        is_gossip_reception_enabled,
        /// Sets whether gossip reception is enabled
        set_gossip_reception_enabled => gossip_reception_enabled: bool;
        is_trusted_sync, set_trusted_sync => trusted_sync: bool;
    }

    pub fn set_is_syncing(&self, is_syncing: bool) {
        self.syncing.store(is_syncing, Ordering::Relaxed);
        self.set_gossip_broadcast_enabled(!is_syncing);
    }

    pub fn set_syncing_from(&self, height: usize) {
        self.set_sync_target_height(height);
        self.mark_processed(height.saturating_sub(1));
    }

    pub fn finish_sync(&self) {
        self.set_is_syncing(false);
    }

    /// Waits for the sync flag to be set to false.
    #[must_use]
    pub async fn wait_for_sync(&self) {
        while self.is_syncing() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// irys_p2p::block_pool::BlockPool marks block as processed once the
    /// BlockDiscovery finished the pre-validation and scheduled the block for full validation
    pub fn mark_processed(&self, height: usize) {
        let current_height = self.highest_processed_block.load(Ordering::Relaxed);
        if height > current_height {
            self.highest_processed_block
                .store(height, Ordering::Relaxed);

            let switch_guard = self.switch_to_full_validation_at_height.read().unwrap();
            if let Some(switch_height) = *switch_guard
                && self.is_trusted_sync()
                && height >= switch_height
            {
                self.set_trusted_sync(false)
            }
        }
    }

    /// Sets the height at which the node should switch to full validation.
    pub fn set_switch_to_full_validation_at_height(&self, height: Option<usize>) {
        *self.switch_to_full_validation_at_height.write().unwrap() = height;
    }

    /// Returns the height at which the node should switch to full validation.
    pub fn full_validation_switch_height(&self) -> Option<usize> {
        *self.switch_to_full_validation_at_height.read().unwrap()
    }

    pub fn is_in_trusted_sync_range(&self, height: usize) -> bool {
        self.full_validation_switch_height()
            .is_some_and(|switch_height| self.is_trusted_sync() && switch_height >= height)
    }

    /// Checks if more blocks can be scheduled for validation by checking the
    /// number of blocks scheduled for validation so far versus the highest block
    /// marked by irys_p2p::block_pool::BlockPool after pre-validation
    pub fn is_queue_full(&self) -> bool {
        // We already past the sync target height, so there's nothing in the queue
        //  scheduled by the sync task specifically (gossip still can schedule blocks)
        self.sync_target_height()
            .saturating_sub(self.highest_processed_block())
            >= MAX_PROCESSING_BLOCKS_QUEUE_SIZE
    }

    /// Waits until the length of the validation queue is less than the maximum
    /// allowed size, with a custom timeout.
    pub async fn wait_for_an_empty_queue_slot_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<(), tokio::time::error::Elapsed> {
        tokio::time::timeout(timeout, async {
            while self.is_queue_full() {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
        })
        .await
    }

    /// Waits until the length of the validation queue is less than the maximum
    /// allowed size, with retry logic that considers active validations.
    ///
    /// This method will:
    /// 1. Wait for an empty queue slot with the given timeout per attempt
    /// 2. If timeout occurs but there are active validations, continue waiting
    /// 3. Only fail after `max_attempts` consecutive timeouts AND no active validations
    ///
    /// Returns Ok(()) when a slot becomes available, or Err if max attempts reached
    /// with no active validations.
    pub async fn wait_for_an_empty_queue_slot_with_validation_awareness(
        &self,
        timeout_per_attempt: Duration,
        max_attempts: usize,
    ) -> Result<(), WaitForQueueSlotError> {
        let mut consecutive_no_active_timeouts = 0;
        let mut attempt = 0;

        loop {
            attempt += 1;
            debug!(
                "Wait attempt {} (consecutive no-active timeouts: {}) for empty queue slot",
                attempt, consecutive_no_active_timeouts
            );

            match self
                .wait_for_an_empty_queue_slot_with_timeout(timeout_per_attempt)
                .await
            {
                Ok(()) => {
                    debug!("Queue slot became available on attempt {}", attempt);
                    return Ok(());
                }
                Err(_elapsed) => {
                    let active_count = self.active_validations_count();
                    let queue_depth = self
                        .sync_target_height()
                        .saturating_sub(self.highest_processed_block());

                    warn!(
                        "Timeout on attempt {} waiting for queue slot. Queue depth: {}, active validations: {}, trusted_sync: {}",
                        attempt,
                        queue_depth,
                        active_count,
                        self.is_trusted_sync()
                    );

                    // If there are active validations, we should keep waiting
                    // as they may complete and free up the queue
                    if active_count > 0 {
                        debug!(
                            "Active validations in progress ({}), continuing to wait...",
                            active_count
                        );
                        // Reset the consecutive counter since there are active validations
                        consecutive_no_active_timeouts = 0;
                        // Wait a bit before the next attempt
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }

                    // No active validations - increment consecutive timeout counter
                    consecutive_no_active_timeouts += 1;

                    // Check if we've exceeded max consecutive timeouts with no active validations
                    if consecutive_no_active_timeouts >= max_attempts {
                        warn!(
                            "All {} consecutive attempts failed with no active validations. Diagnostic info:\n{}",
                            max_attempts,
                            self.get_diagnostic_summary()
                        );
                        return Err(WaitForQueueSlotError::MaxAttemptsExceeded {
                            attempts: max_attempts,
                            queue_depth,
                        });
                    }
                }
            }
        }
    }

    /// Waits for the highest pre-validated block to reach target sync height
    /// This has a progress/time based early out - if we don't make at least a block's worth of progress in `progress_timeout`, we return early
    pub async fn wait_for_processed_block_to_reach_target(&self) {
        // If already synced, return immediately
        if !self.is_syncing() {
            return;
        }

        let target = Arc::clone(&self.sync_target_height);
        let highest_processed_block = Arc::clone(&self.highest_processed_block);
        let progress_timeout = Duration::from_secs(60);
        let mut last_made_progress = Instant::now();
        let mut prev_hpb = 0;
        loop {
            let target = target.load(Ordering::Relaxed);
            let hpb = highest_processed_block.load(Ordering::Relaxed);
            let made_progress = hpb > prev_hpb;

            // We need to add 1 to the highest processed block. For the cases when the node
            // starts fully caught up, no new blocks are added to the index, and the
            // target is always going to be one more than the highest processed block.
            // If this function never resolves, no new blocks can arrive over gossip in that case.

            if hpb + 1 >= target {
                // synchronised
                break;
            } else if !made_progress && last_made_progress.elapsed() > progress_timeout {
                // didn't make any progress in the last `progress_timeout` duration
                warn!(
                    "Did not make sync progress from {} in {}ms",
                    hpb,
                    progress_timeout.as_millis()
                );
                break; // progression timeout
            } else {
                if made_progress {
                    debug!("Progressed: {} -> {} (target: {})", prev_hpb, hpb, target);
                    last_made_progress = Instant::now();
                    prev_hpb = hpb;
                };
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    pub fn is_syncing_from_a_trusted_peer(&self) -> bool {
        self.is_syncing() && self.is_trusted_sync()
    }

    diagnostic_delegates! {
        /// Record a block validation error
        write record_block_validation_error(error: String) => record_block_validation_error;
        /// Record a block processing error
        write record_block_processing_error(error: String) => record_block_processing_error;
        /// Record a VDF step
        write record_vdf_step(step_number: u64) => record_vdf_step;
        /// Record a data pull error
        write record_data_pull_error(error: String) => record_data_pull_error;
        /// Record successful block processing
        write record_successful_block_processing(block_hash: BlockHash) => record_latest_processed_block_success;
        /// Get a formatted diagnostic summary
        read get_diagnostic_summary() -> String => format_summary;
        /// Record that a block validation has started
        write record_validation_started(block_hash: BlockHash) => record_validation_started;
        /// Record that a block validation has finished (success or failure)
        write record_validation_finished(block_hash: &BlockHash) => record_validation_finished;
        /// Get the number of currently active validations
        read active_validations_count() -> usize => active_validations_count;
    }

    /// Check if the queue is full AND there are no active validations.
    ///
    /// This reads diagnostic_info under a read lock to check active validations,
    /// which reduces the TOCTOU window compared to separate calls. However, it's
    /// not truly atomic because is_queue_full() reads AtomicUsize fields
    /// (sync_target_height, highest_processed_block) outside the lock, so a race
    /// is still possible.
    pub fn queue_full_with_no_active_validations(&self) -> bool {
        let diagnostic = self.diagnostic_info.read().unwrap();
        self.is_queue_full() && !diagnostic.has_active_validations()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rstest::rstest;

    proptest! {
        #[test]
        fn validation_error_queue_bounded(
            errors in proptest::collection::vec("[a-z]{1,20}", 1..50),
        ) {
            let mut diag = SyncDiagnosticInfo::new();
            let count = errors.len();
            for error in errors {
                diag.record_block_validation_error(error);
            }
            prop_assert!(diag.last_block_validation_errors.len() <= MAX_LAST_BLOCK_VALIDATION_ERRORS);
            prop_assert_eq!(diag.total_block_validation_errors, count);
        }

        #[test]
        fn processing_error_queue_bounded(
            errors in proptest::collection::vec("[a-z]{1,20}", 1..50),
        ) {
            let mut diag = SyncDiagnosticInfo::new();
            let count = errors.len();
            for error in errors {
                diag.record_block_processing_error(error);
            }
            prop_assert!(diag.last_block_processing_errors.len() <= MAX_LAST_BLOCK_VALIDATION_ERRORS);
            prop_assert_eq!(diag.total_block_processing_errors, count);
        }

        #[test]
        fn data_pull_error_queue_bounded(
            errors in proptest::collection::vec("[a-z]{1,20}", 1..50),
        ) {
            let mut diag = SyncDiagnosticInfo::new();
            let count = errors.len();
            for error in errors {
                diag.record_data_pull_error(error);
            }
            prop_assert!(diag.last_data_pull_errors.len() <= MAX_LAST_BLOCK_VALIDATION_ERRORS);
            prop_assert_eq!(diag.total_data_pull_errors, count);
        }
    }

    #[test]
    fn validation_tracking_start_finish() {
        let mut diag = SyncDiagnosticInfo::new();
        let hash1 = BlockHash::default();
        let mut h2_bytes = [0_u8; 32];
        h2_bytes[0] = 1;
        let hash2 = BlockHash::from(h2_bytes);

        diag.record_validation_started(hash1);
        assert_eq!(diag.active_validations_count(), 1);
        assert!(diag.has_active_validations());

        diag.record_validation_started(hash2);
        assert_eq!(diag.active_validations_count(), 2);

        diag.record_validation_finished(&hash1);
        assert_eq!(diag.active_validations_count(), 1);

        diag.record_validation_finished(&hash2);
        assert_eq!(diag.active_validations_count(), 0);
        assert!(!diag.has_active_validations());
    }

    #[rstest]
    #[case::past_target(10, 11, false)]
    #[case::caught_up(100, 100, false)]
    #[case::at_capacity(200, 100, true)]
    #[case::below_capacity(150, 100, false)]
    fn is_queue_full_cases(
        #[case] target: usize,
        #[case] processed: usize,
        #[case] expected_full: bool,
    ) {
        let state = ChainSyncState::new(true, false);
        state.set_sync_target_height(target);
        state.mark_processed(processed);
        assert_eq!(state.is_queue_full(), expected_full);
    }
}
