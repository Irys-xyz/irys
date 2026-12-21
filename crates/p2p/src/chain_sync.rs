use crate::block_pool::{BlockRemovalReason, CriticalBlockPoolError, FailureReason};
use crate::gossip_data_handler::GossipDataHandler;
use crate::types::AdvisoryGossipError;
use crate::{BlockPool, GossipClient, GossipError, GossipResult};
use irys_actors::MempoolFacade;
use irys_actors::block_discovery::BlockDiscoveryFacade;
use irys_domain::chain_sync_state::ChainSyncState;
use irys_domain::{BlockIndexReadGuard, PeerList, ScoreDecreaseReason};
use irys_types::{
    BlockHash, BlockIndexItem, BlockIndexQuery, Config, DEFAULT_BLOCK_INDEX_QUERY_LIMIT,
    EvmBlockHash, IrysPeerId, MAX_BLOCK_INDEX_QUERY_LIMIT, NodeInfo, NodeMode, PeerAddress,
    PeerListItem, SyncMode, TokioServiceHandle, U256,
};
use irys_vdf::state::VdfController;
use rand::prelude::SliceRandom as _;
use reth::tasks::shutdown::Shutdown;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::{interval, timeout},
};
use tracing::{Instrument as _, debug, error, info, instrument, trace, warn};

/// Grace period after triggering a retry block request, giving validation time to start
/// before the sync loop continues.
const RETRY_BLOCK_VALIDATION_GRACE: Duration = Duration::from_millis(500);

/// Number of retry attempts when fetching a block index from peers.
const BLOCK_INDEX_RETRIES: usize = 5;

/// How long `synced_peers_sorted_by_cumulative_diff` will keep retrying when peers
/// are online but all report `is_syncing = true`.  This covers the common startup
/// race where multiple nodes begin `initial_sync` simultaneously and briefly see
/// each other as "syncing".
///
/// Keep this well below the nextest slow-timeout (currently 60 s) so the retry
/// loop cannot consume the entire test budget.
const SYNCED_PEER_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);

/// Interval between retries when waiting for a non-syncing peer.
const SYNCED_PEER_DISCOVERY_INTERVAL: Duration = Duration::from_secs(2);

/// Time between requests for the peers' tip while none gives an answer.
const PEER_TIP_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Time limit to reach the tip that peers report when no trusted peers are configured.
/// Such a peer can report a false tip, so the wait must end.
const UNTRUSTED_PEER_TIP_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// How often to report that the local tip is still behind the tip peers report.
const TIP_WAIT_PROGRESS_INTERVAL: Duration = Duration::from_secs(60);

/// Fewer retries for the best-effort block index fetch inside queue-slot recovery.
const QUEUE_SLOT_RETRY_BLOCK_INDEX_RETRIES: usize = 3;

/// Sync service errors
#[derive(Debug, thiserror::Error)]
pub enum ChainSyncError {
    #[error("Network error: {0}")]
    Network(String),
    #[error("Peer {0:?} is syncing, skipping")]
    PeerSyncing(IrysPeerId),
    #[error("Service communication error: {0}")]
    ServiceCommunication(String),
    #[error("Internal sync error: {0}")]
    Internal(String),
    /// Each peer that answered the block index request gave entries that do
    /// not start with our own entry. The cause is most likely our own index.
    #[error("Local block index does not match the block index of the peers: {0}")]
    LocalIndexMismatch(String),
}

/// Type alias for sync service results
pub type ChainSyncResult<T> = Result<T, ChainSyncError>;

/// Production helper that pauses VDF mining for the duration of a sync and
/// restores the pre-sync state afterwards.
///
/// The restore is compare-and-swap guarded: `begin` snapshots the enabled flag
/// and force-disables mining for the window; on drop the snapshot is re-applied
/// only while the flag is still disabled (the value `begin` wrote). A concurrent
/// enable during the sync window therefore survives the restore, while an
/// aborted or panicking sync task still cannot leave mining stuck disabled.
struct VdfSyncPause {
    vdf_controller: VdfController,
    was_mining_enabled_before_sync: bool,
}

impl VdfSyncPause {
    /// Snapshot the mining flag and disable mining for the sync window.
    fn begin(vdf_controller: VdfController) -> Self {
        debug!("Sync task: Disabling VDF mining before starting sync");
        // Snapshot and disable in one atomic step — a separate load-then-store
        // would lose an enable landing between the two. The CAS-guarded restore
        // in `Drop` re-applies the snapshot only while no one has re-enabled
        // mining in between.
        let was_mining_enabled_before_sync = vdf_controller.swap_enabled(false);
        Self {
            vdf_controller,
            was_mining_enabled_before_sync,
        }
    }

    /// Restore the pre-sync mining state (compare-and-swap guarded). Consumes the
    /// guard; the snapshot write-back happens in `Drop`, so it also runs if the
    /// sync task panics or is aborted before reaching this call.
    fn restore(self) {
        debug!(
            enabled = self.was_mining_enabled_before_sync,
            "Sync task: Restoring VDF mining state after sync"
        );
    }
}

impl Drop for VdfSyncPause {
    fn drop(&mut self) {
        // Restore the pre-sync snapshot, but only while mining is still disabled
        // — the value `begin` wrote. A concurrent enable during the sync window
        // leaves the flag `true`, so this CAS fails and the enable survives; the
        // aborted/panicking-task hole stays closed because the CAS still fires
        // (writing the snapshot) when nobody else wrote in between.
        //
        // Accepted residual: a concurrent STOP during an enabled-snapshot window
        // is indistinguishable from `begin`'s own disable (both leave `false`),
        // so this restore re-enables over it. The only production stop-writer is
        // node shutdown, whose VDF thread is already exiting via its token, so
        // the re-enable is inert. Distinguishing the two would need a write
        // generation co-located with the flag itself (ad-hoc `VdfController::new`
        // callers share only the `AtomicBool`) — a `VdfState` restructure not
        // warranted for an inert race.
        let _ = self
            .vdf_controller
            .compare_exchange_enabled(false, self.was_mining_enabled_before_sync);
    }
}

impl From<GossipError> for ChainSyncError {
    fn from(err: GossipError) -> Self {
        match err {
            GossipError::Advisory(err) => Self::Internal(format!("Advisory error: {}", err)),
            GossipError::Network(msg) => Self::Network(msg),
            GossipError::CircuitBreakerOpen(peer_id) => {
                Self::Network(format!("Circuit breaker open for peer {}", peer_id))
            }
            GossipError::InvalidPeer(msg) => Self::Network(format!("Invalid peer: {}", msg)),
            GossipError::Cache(msg) => Self::Internal(format!("Cache error: {}", msg)),
            GossipError::Internal(internal_err) => {
                Self::Internal(format!("Internal gossip error: {}", internal_err))
            }
            GossipError::InvalidData(data_err) => {
                Self::Network(format!("Invalid data: {}", data_err))
            }
            GossipError::BlockPool(pool_err) => {
                Self::Internal(format!("Block pool error: {:?}", pool_err))
            }
            GossipError::TransactionIsAlreadyHandled => {
                Self::Internal("Transaction already handled".to_string())
            }
            GossipError::CommitmentValidation(commit_err) => {
                Self::Network(format!("Commitment validation error: {}", commit_err))
            }
            GossipError::PeerNetwork(peer_network_err) => {
                Self::Network(format!("Peer network error: {}", peer_network_err))
            }
            GossipError::RateLimited => Self::Network("Rate limited".to_string()),
        }
    }
}

/// Messages that can be sent to the SyncService
#[derive(Debug)]
pub enum SyncChainServiceMessage {
    /// Request an initial sync operation
    InitialSync(oneshot::Sender<ChainSyncResult<()>>),
    /// Check if we need periodic sync (internal message)
    PeriodicSyncCheck,
    /// The block has been processed by the BlockPool, check for unprocessed descendants
    BlockProcessedByThePool {
        block_hash: BlockHash,
        response: Option<oneshot::Sender<ChainSyncResult<()>>>,
    },
    /// Request parent block from the network
    RequestBlockFromTheNetwork {
        block_hash: BlockHash,
        response: Option<oneshot::Sender<ChainSyncResult<()>>>,
    },
    /// Forcefully pulls payload from the network and adds it to payload cache -
    /// doesn't perform any validation except hash check.
    PullPayloadFromTheNetwork {
        evm_block_hash: EvmBlockHash,
        use_trusted_peers_only: bool,
        response: oneshot::Sender<GossipResult<()>>,
    },
    AttemptReprocessingBlock(BlockHash),
}

/// Inner service containing the sync logic
#[derive(Debug, Clone)]
pub struct ChainSyncServiceInner<B: BlockDiscoveryFacade, M: MempoolFacade> {
    sync_state: ChainSyncState,
    peer_list: PeerList,
    config: Config,
    block_index: BlockIndexReadGuard,
    block_pool: Arc<BlockPool<B, M>>,
    /// This field signifies when the sync task is already spawned, but the sync has not started yet.
    ///  The time gap between spawning the task and starting the sync can be significant. The node
    ///  needs to fetch the tip of the block index from the network to figure out how
    ///  much behind the network we are, if at all.
    is_sync_task_spawned: Arc<AtomicBool>,
    gossip_data_handler: Arc<GossipDataHandler<M, B>>,
    /// Controller for enabling/disabling VDF mining when sync is in progress.
    /// Wraps the single shared mining-enable `Arc<AtomicBool>` owned by
    /// `VdfState`.
    vdf_controller: VdfController,
    is_update_whitelist_task_running: Arc<AtomicBool>,
    /// Set while a periodic sync check is in flight, so ticks arriving faster
    /// than the check completes are dropped rather than queued. The check is
    /// dominated by network probes of the same peers, so a concurrent second
    /// pass would only re-measure what the first is already measuring.
    is_periodic_check_running: Arc<AtomicBool>,
    /// Set when the service loop exits. The periodic check runs detached, so
    /// without this it can outlive the loop and start a whole sync — VDF pause,
    /// peer hydration, `sync_chain` — on a service that is already gone.
    is_shutting_down: Arc<AtomicBool>,
    runtime_handle: tokio::runtime::Handle,
}

/// Sets [`ChainSyncServiceInner::is_shutting_down`] on drop.
///
/// A guard, not a store after the loop: the loop also exits by `?`, and every
/// exit has to be visible to the detached periodic check.
struct ShutdownFlagGuard(Arc<AtomicBool>);

impl Drop for ShutdownFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Clears [`ChainSyncServiceInner::is_periodic_check_running`] on drop.
///
/// A plain store at the end of the task would leak the flag if the task is
/// aborted (runtime shutdown) or panics, and a permanently-set flag silently
/// disables every later periodic check — the one failure that leaves a node
/// stuck behind with nothing in the log to say why.
struct PeriodicCheckGuard(Arc<AtomicBool>);

impl Drop for PeriodicCheckGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Releases the claim on [`ChainSyncServiceInner::is_sync_task_spawned`].
///
/// The sync task can panic (hydration, payload repair or `sync_chain`) or be
/// dropped at runtime shutdown. Releasing the slot by hand at the end of the
/// task would miss both, and a claimed slot that is never released turns every
/// later sync request — periodic or explicit — into a no-op for the rest of
/// the process, which is exactly the "node quietly stops catching up" failure.
struct SyncTaskSlotGuard(Arc<AtomicBool>);

impl Drop for SyncTaskSlotGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Finishes the sync if `sync_chain` never returned.
///
/// `sync_chain` sets the syncing flag partway through and clears it on both of
/// its own exits, so only an unwind out of the middle leaves it set. That flag
/// gates later sync requests *and* disables gossip broadcast, so a stuck one
/// is worse than a stuck spawn slot: the node neither catches up nor
/// broadcasts. `disarm` is called once `sync_chain` returns, leaving the
/// success and error paths to clear the flag exactly as before.
struct SyncInProgressGuard {
    sync_state: ChainSyncState,
    armed: bool,
}

impl SyncInProgressGuard {
    fn new(sync_state: ChainSyncState) -> Self {
        Self {
            sync_state,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SyncInProgressGuard {
    fn drop(&mut self) {
        if self.armed {
            warn!("Sync task ended without finishing the sync; clearing the syncing flag");
            self.sync_state.finish_sync();
        }
    }
}

/// Main sync service that runs in its own tokio task
#[derive(Debug)]
pub struct ChainSyncService<B: BlockDiscoveryFacade, M: MempoolFacade> {
    shutdown: Shutdown,
    msg_rx: mpsc::UnboundedReceiver<SyncChainServiceMessage>,
    inner: ChainSyncServiceInner<B, M>,
}

/// Facade for interacting with the sync service
#[derive(Debug, Clone)]
pub struct SyncChainServiceFacade {
    pub sender: mpsc::UnboundedSender<SyncChainServiceMessage>,
}

impl SyncChainServiceFacade {
    pub fn new(sender: mpsc::UnboundedSender<SyncChainServiceMessage>) -> Self {
        Self { sender }
    }

    /// Request an initial sync and wait for completion
    pub async fn initial_sync(&self) -> ChainSyncResult<()> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(SyncChainServiceMessage::InitialSync(tx))
            .map_err(|_| {
                ChainSyncError::ServiceCommunication("Failed to send a sync request".to_string())
            })?;

        rx.await.map_err(|_| {
            ChainSyncError::ServiceCommunication("Failed to receive a sync response".to_string())
        })?
    }
}

impl<B: BlockDiscoveryFacade, M: MempoolFacade> ChainSyncServiceInner<B, M> {
    pub fn new(
        sync_state: ChainSyncState,
        peer_list: PeerList,
        config: Config,
        block_index: BlockIndexReadGuard,
        block_pool: Arc<BlockPool<B, M>>,
        gossip_data_handler: Arc<GossipDataHandler<M, B>>,
        vdf_controller: VdfController,
        runtime_handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            sync_state,
            peer_list,
            config,
            block_index,
            block_pool,
            is_sync_task_spawned: Arc::new(AtomicBool::new(false)),
            gossip_data_handler,
            vdf_controller,
            is_update_whitelist_task_running: Arc::new(AtomicBool::new(false)),
            is_periodic_check_running: Arc::new(AtomicBool::new(false)),
            is_shutting_down: Arc::new(AtomicBool::new(false)),
            runtime_handle,
        }
    }

    /// Run the periodic sync check on its own task.
    ///
    /// The check probes every known peer over the network before it can decide
    /// whether we are behind, so it must never be awaited on the service's
    /// select loop: that loop also dispatches the catch-up chain
    /// (`BlockProcessedByThePool` -> `process_orphaned_ancestors` -> next
    /// block), so a node whose peers are unreachable would stop processing
    /// blocks for as long as the slowest probe takes to fail.
    fn spawn_periodic_sync_check(&self) {
        if self
            .is_periodic_check_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            debug!("Sync service: previous periodic sync check still running, skipping this tick");
            return;
        }

        // Build the guard here, not inside the task body: a task dropped before
        // its first poll (runtime shutdown right after `spawn`) never runs the
        // body, so a guard constructed there would leave the flag set forever.
        let guard = PeriodicCheckGuard(Arc::clone(&self.is_periodic_check_running));
        let inner = self.clone();
        self.runtime_handle.spawn(
            async move {
                let _guard = guard;
                inner.handle_periodic_sync_check().await;
            }
            .in_current_span(),
        );
    }

    #[instrument(level = "trace", skip_all)]
    async fn handle_periodic_sync_check(&self) {
        self.gossip_data_handler
            .gossip_client
            .hydrate_peers_online_status(&self.peer_list)
            .await;
        debug!("Starting a periodic sync check routine");
        match is_local_index_is_behind_trusted_peers(
            &self.config,
            &self.peer_list,
            &self.gossip_data_handler.gossip_client,
            &self.block_index,
        )
        .await
        {
            Ok(status) => {
                let migration_depth = u64::from(self.config.consensus.block_migration_depth);
                // No non-syncing answer: every trusted peer that replied is
                // itself syncing. Try again next interval. Do not pause the VDF.
                let Some((best_trusted_height, best_peer_address)) =
                    status.best_trusted_height.zip(status.best_peer_address)
                else {
                    info!(
                        local_height = status.local_height,
                        "Periodic sync check: every trusted peer that answered is syncing; not starting a sync"
                    );
                    warn_if_behind_syncing_trusted_peer(migration_depth, &status);
                    return;
                };
                // This check is detached, so it can still be running after the
                // service loop exited; starting a sync then would outlive it.
                if status.behind && self.is_shutting_down.load(Ordering::Acquire) {
                    debug!("Periodic sync check: service is shutting down, not starting a sync");
                    warn_if_behind_syncing_trusted_peer(migration_depth, &status);
                    return;
                }
                let has_usable_peer = has_active_not_syncing_trusted_peer(
                    &self.peer_list,
                    &status.sync_source_peer_ids,
                );
                if should_start_periodic_sync(status.behind, has_usable_peer) {
                    info!(
                        local_height = status.local_height,
                        best_trusted_height,
                        peer.address = %best_peer_address,
                        "Periodic sync check: We're behind the network, starting sync"
                    );
                    self.spawn_chain_sync_task(None, false, status.best_trusted_height);
                } else if status.behind {
                    error!(
                        local_height = status.local_height,
                        best_trusted_height,
                        peer.address = %best_peer_address,
                        "Periodic sync check: local index is behind trusted peers but no trusted peer that answered as not syncing is active; not starting a sync"
                    );
                    warn_if_behind_syncing_trusted_peer(migration_depth, &status);
                } else {
                    debug!("Periodic sync check: We're up to date with the network");
                    warn_if_behind_syncing_trusted_peer(migration_depth, &status);
                }
            }
            Err(e) => {
                error!(
                    "Periodic sync check: Failed to check if behind network: {:?}, trusted peers are likely offline",
                    e
                );
            }
        }
    }

    /// Perform a sync operation
    fn spawn_chain_sync_task(
        &self,
        response: Option<oneshot::Sender<ChainSyncResult<()>>>,
        is_initial_sync: bool,
        chosen_trusted_height: Option<u64>,
    ) {
        let is_already_syncing = !is_initial_sync && self.sync_state.is_syncing();

        // Claim the spawn slot with a CAS, not a load followed by a store: the
        // periodic check runs on its own task and calls in here, so it races
        // the service loop's own requests. Two winners would mean two hydrate
        // passes, two VDF pauses and two concurrent `sync_chain` runs.
        let has_claimed_spawn_slot = !is_already_syncing
            && self
                .is_sync_task_spawned
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();

        if !has_claimed_spawn_slot {
            debug!("Sync task: Sync already in progress, skipping the new sync request");
            if let Some(response_sender) = response
                && let Err(e) = response_sender.send(Err(ChainSyncError::Internal(
                    "Sync already in progress".to_string(),
                )))
            {
                error!("Failed to send the sync response: {:?}", e);
            }
            return;
        }

        // Check if we have any new whitelist updates
        self.spawn_stake_and_pledge_update_task();

        let config = self.config.clone();
        let peer_list = self.peer_list.clone();
        let sync_state = self.sync_state.clone();
        let gossip_data_handler = self.gossip_data_handler.clone();
        let sync_task_slot = SyncTaskSlotGuard(Arc::clone(&self.is_sync_task_spawned));
        let block_pool = self.block_pool.clone();
        let vdf_controller = self.vdf_controller.clone();
        let block_index = self.block_index.clone();
        let start_sync_from_height = block_index.read().latest_height();
        let runtime_handle = self.runtime_handle.clone();

        self.runtime_handle.spawn(
            async move {
                debug!("Starting sync from height: {}", start_sync_from_height);

                gossip_data_handler
                    .gossip_client
                    .hydrate_peers_online_status(&peer_list)
                    .await;

                // Hydration awaits the network. The index can catch up in
                // that window. Pausing the VDF then starts a sync with
                // nothing to fetch.
                if let Some(trusted_height) = chosen_trusted_height {
                    let live_height = block_index.read().latest_height();
                    let migration_depth = u64::from(config.consensus.block_migration_depth);
                    if !is_index_behind_trusted_height(live_height, trusted_height, migration_depth)
                    {
                        debug!(
                            local_height = live_height,
                            trusted_height,
                            "Sync task: local index is no longer behind the trusted height; not starting a sync"
                        );
                        return;
                    }
                }

                // Snapshot the mining flag and disable mining for the duration
                // of the sync. Restored after sync_chain via `restore()` below.
                let vdf_sync_pause = VdfSyncPause::begin(vdf_controller);

                if let Err(err) = block_pool
                    .repair_missing_payloads_if_any(Arc::clone(&gossip_data_handler))
                    .await
                {
                    error!(
                        "Sync task: Failed to repair missing payloads before starting sync: {:?}",
                        err
                    );
                }

                let mut sync_in_progress = SyncInProgressGuard::new(sync_state.clone());
                let res = sync_chain(
                    sync_state.clone(),
                    &peer_list,
                    start_sync_from_height
                        .try_into()
                        .expect("Expected to be able to convert u64 to usize"),
                    &config,
                    gossip_data_handler,
                    &runtime_handle,
                )
                .await;
                sync_in_progress.disarm();

                // Restore the pre-sync mining state (compare-and-swap guarded).
                vdf_sync_pause.restore();

                // Release the slot before answering the caller, so a client that
                // awaits this response can immediately request another sync.
                // Dropping the guard early keeps that ordering while still
                // covering every earlier panic or cancellation.
                drop(sync_task_slot);

                match &res {
                    Ok(()) => info!("Sync task completed successfully"),
                    Err(e) => {
                        error!("Sync task failed: {}", e);
                        sync_state.finish_sync();
                    }
                }

                if let Some(response_sender) = response
                    && let Err(e) = response_sender.send(res)
                {
                    error!("Failed to send the sync response: {:?}", e);
                }
            }
            .in_current_span(),
        );
    }

    /// Process orphaned ancestor block - moved from OrphanBlockProcessingService
    async fn process_orphaned_ancestors(
        &self,
        block_hash: BlockHash,
    ) -> Result<(), ChainSyncError> {
        let maybe_orphaned_blocks = self
            .block_pool
            .get_orphaned_blocks_by_parent(&block_hash)
            .await;

        if let Some(orphaned_blocks) = maybe_orphaned_blocks {
            // Dispatch order is deliberately *not* sorted by `block_hash`.  The
            // orphans come out of `get_orphaned_blocks_by_parent`'s HashSet
            // (so iteration order is arbitrary per-node-per-run, not arrival
            // order) and we hand them to `join_all` below for concurrent
            // processing — there's no real "first-gossiped wins" semantics
            // here, only "no canonical order".  That property is the point:
            // a deterministic hash-sort would replace per-node randomization
            // with a network-wide order an attacker could bias via hash
            // grinding for fork-tiebreak influence.  Local nondeterminism is
            // bounded because the next canonical block resolves the tip
            // across the network and makes any transient disagreement
            // self-healing.
            let mut futures = Vec::new();
            for orphaned_block in orphaned_blocks {
                info!(
                    "Start processing orphaned ancestor block: {:?}",
                    orphaned_block.block.header().block_hash
                );
                let block_pool = self.block_pool.clone();
                let is_fast_tracking = orphaned_block.is_fast_tracking;
                let orphaned_block_arc = Arc::clone(&orphaned_block.block);
                futures.push(async move {
                    debug!(
                        "Using cached block for orphaned ancestor: {:?}",
                        orphaned_block_arc.header().block_hash
                    );

                    block_pool
                        .process_block(orphaned_block_arc, is_fast_tracking)
                        .await
                        .map_err(|e| {
                            ChainSyncError::Internal(format!("Block processing error: {:?}", e))
                        })
                });
            }
            let results = futures::future::join_all(futures).await;
            let errors: Vec<_> = results.into_iter().filter_map(Result::err).collect();
            if !errors.is_empty() {
                for err in &errors {
                    error!("Error processing orphaned ancestor block: {}", err);
                }
                return Err(ChainSyncError::Internal(format!(
                    "Errors occurred processing orphaned ancestor blocks: {:?}",
                    errors
                )));
            }
            Ok(())
        } else {
            info!(
                "No orphaned ancestor block found for block: {:?}",
                block_hash
            );
            Ok(())
        }
    }

    fn spawn_stake_and_pledge_update_task(&self) {
        let stake_and_pledge_whitelist_running_flag = self.is_update_whitelist_task_running.clone();
        let is_task_already_running =
            stake_and_pledge_whitelist_running_flag.load(Ordering::Relaxed);
        if is_task_already_running {
            debug!(
                "Stake and pledge whitelist update task is already running, skipping new task spawn"
            );
            return;
        } else {
            stake_and_pledge_whitelist_running_flag.store(true, Ordering::Relaxed);
        }
        let handler = self.gossip_data_handler.clone();
        self.runtime_handle.spawn(
            async move {
                match handler.pull_and_process_stake_and_pledge_whitelist().await {
                    Ok(()) => {
                        info!("Successfully updated stake and pledge whitelist",);
                    }
                    Err(e) => {
                        error!("Failed to update stake and pledge whitelist: {:?}", e);
                    }
                }
                stake_and_pledge_whitelist_running_flag.store(false, Ordering::Relaxed);
            }
            .instrument(tracing::info_span!("stake_and_pledge_whitelist_update")),
        );
    }

    /// Request parent block from network - moved from OrphanBlockProcessingService
    async fn request_parent_block(
        &self,
        parent_block_hash: BlockHash,
    ) -> Result<(), ChainSyncError> {
        let parent_is_already_in_the_pool =
            self.block_pool.contains_block(&parent_block_hash).await;

        // If the parent is also in the cache, it's likely that processing has already started
        if !parent_is_already_in_the_pool {
            debug!(
                "Orphan service: Parent block {:?} not found in the cache, requesting it from the network",
                parent_block_hash
            );
            self.request_block_from_the_network(parent_block_hash).await
        } else {
            debug!(
                "Parent block {:?} is already in the cache, skipping get data request",
                parent_block_hash
            );
            Ok(())
        }
    }

    /// Request block from network - moved from OrphanBlockProcessingService
    #[instrument(level = "trace", skip_all, fields(block_hash = %block_hash))]
    async fn request_block_from_the_network(
        &self,
        block_hash: BlockHash,
    ) -> Result<(), ChainSyncError> {
        self.block_pool.mark_block_as_requested(block_hash).await;
        if let Err(err) = self
            .gossip_data_handler
            .pull_and_process_block(block_hash, self.sync_state.is_trusted_sync())
            .await
        {
            let rejection_reason = match &err {
                GossipError::BlockPool(CriticalBlockPoolError::ForkedBlock(_)) => {
                    Some("forked_block")
                }
                GossipError::BlockPool(CriticalBlockPoolError::PreviousBlockNotFound(_)) => {
                    Some("prev_block_not_found")
                }
                GossipError::BlockPool(_) => Some("block_pool_other"),
                // Block stays in cache for retry — see is_advisory() branch at
                // line 461. Distinct metric so operators can tell apart "we
                // dropped the block" from "we kept it for retry".
                GossipError::Advisory(AdvisoryGossipError::BlockPoolError(_)) => {
                    Some("block_pool_advisory_retain_cache")
                }
                GossipError::Network(_)
                | GossipError::CircuitBreakerOpen(_)
                | GossipError::InvalidPeer(_)
                | GossipError::Cache(_)
                | GossipError::Internal(_)
                | GossipError::InvalidData(_)
                | GossipError::TransactionIsAlreadyHandled
                | GossipError::CommitmentValidation(_)
                | GossipError::PeerNetwork(_)
                | GossipError::RateLimited
                | GossipError::Advisory(_) => None,
            };
            if let Some(reason) = rejection_reason {
                irys_actors::record_chain_sync_block_rejected(reason);
            }
            error!(
                %block_hash,
                rejection_reason = ?rejection_reason,
                error = ?err,
                "chain_sync.pull_and_process_block_failed"
            );

            if !err.is_advisory() {
                self.block_pool.remove_requested_block(&block_hash).await;
                // Test seam before the removal decision. Production does
                // not pause. A block stored here is visible to that decision.
                #[cfg(test)]
                parent_pull_cleanup_window().await;
                // One cache lock covers the known-locally check and the
                // remove, so a block stored in that window stays.
                self.block_pool
                    .remove_block_from_cache_unless_known_locally(
                        &block_hash,
                        BlockRemovalReason::FailedToProcess(FailureReason::FailedToPull(
                            err.clone(),
                        )),
                    )
                    .await;
            }

            Err(ChainSyncError::Internal(format!(
                "Network error: {:?}",
                err
            )))
        } else {
            Ok(())
        }
    }
}

/// Pauses a test after a failed pull and before the removal decision, so
/// the test can store a block another path just delivered. No-op unless
/// that test set the window.
#[cfg(test)]
async fn parent_pull_cleanup_window() {
    let window = PARENT_PULL_CLEANUP_WINDOW
        .try_with(|slot| slot.lock().expect("cleanup window").take())
        .ok()
        .flatten();
    if let Some(window) = window {
        let _ = window.reached.send(());
        let _ = window.resume.await;
    }
}

#[cfg(test)]
tokio::task_local! {
    static PARENT_PULL_CLEANUP_WINDOW: std::sync::Mutex<Option<ParentPullCleanupWindow>>;
}

#[cfg(test)]
struct ParentPullCleanupWindow {
    reached: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

impl<B: BlockDiscoveryFacade, M: MempoolFacade> ChainSyncService<B, M> {
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn spawn_service(
        inner: ChainSyncServiceInner<B, M>,
        rx: mpsc::UnboundedReceiver<SyncChainServiceMessage>,
    ) -> TokioServiceHandle {
        info!("Spawning sync service");

        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();

        let handle = inner.runtime_handle.clone().spawn(
            async move {
                let service = Self {
                    shutdown: shutdown_rx,
                    msg_rx: rx,
                    inner,
                };
                service
                    .start()
                    .await
                    .expect("Sync service encountered an irrecoverable error")
            }
            .in_current_span(),
        );

        TokioServiceHandle {
            name: "sync_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn start(mut self) -> ChainSyncResult<()> {
        info!("Starting the sync service");
        let _shutdown_flag = ShutdownFlagGuard(Arc::clone(&self.inner.is_shutting_down));
        let period_secs = self
            .inner
            .config
            .node_config
            .sync
            .periodic_sync_check_interval_secs;
        let is_periodic_check_enabled = self
            .inner
            .config
            .node_config
            .sync
            .enable_periodic_sync_check;

        let periodic_sync_check_interval = if is_periodic_check_enabled && period_secs > 0 {
            Duration::from_secs(period_secs)
        } else {
            Duration::MAX
        };
        // Set up a periodic sync check timer
        let mut periodic_timer = interval(periodic_sync_check_interval);
        periodic_timer.tick().await; // Consume the first immediate tick

        loop {
            tokio::select! {
                biased; // enable bias so polling happens in definition order

                // Check for a shutdown signal
                _ = &mut self.shutdown => {
                    info!("Shutdown signal received for sync service");
                    break;
                }

                // Handle periodic sync checks. Spawned, never awaited here: the
                // check is network-bound and this loop also dispatches the
                // catch-up chain.
                _ = periodic_timer.tick() => {
                    self.inner.spawn_periodic_sync_check();
                }

                // Handle commands
                cmd = self.msg_rx.recv() => {
                    debug!("SyncChainService: Received a command from the channel");
                    match cmd {
                        Some(cmd) => {
                            self.handle_message(cmd).await?;
                        }
                        None => {
                            warn!("Sync service command channel closed unexpectedly");
                            break;
                        }
                    }
                }
            }
        }

        info!("Shutting down sync service gracefully");
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn handle_message(&self, msg: SyncChainServiceMessage) -> ChainSyncResult<()> {
        match msg {
            SyncChainServiceMessage::InitialSync(response_sender) => {
                self.inner
                    .spawn_chain_sync_task(Some(response_sender), true, None);
            }
            SyncChainServiceMessage::PeriodicSyncCheck => {
                self.inner.spawn_periodic_sync_check();
            }
            SyncChainServiceMessage::BlockProcessedByThePool {
                block_hash,
                response,
            } => {
                debug!(
                    "SyncChainService: Received a signal that block {:?} has been processed by the pool, looking for unprocessed descendants",
                    block_hash
                );
                let inner = self.inner.clone();
                // Check for whitelist updates after every block validation
                self.inner.spawn_stake_and_pledge_update_task();
                self.inner.runtime_handle.spawn(
                    async move {
                        let result = inner.process_orphaned_ancestors(block_hash).await;
                        if let Some(sender) = response
                            && let Err(e) = sender.send(result)
                        {
                            tracing::error!("Failed to send response: {:?}", e);
                        }
                    }
                    .instrument(tracing::info_span!("process_orphaned_ancestors")),
                );
            }
            SyncChainServiceMessage::RequestBlockFromTheNetwork {
                block_hash: parent_block_hash,
                response,
            } => {
                debug!(
                    "SyncChainService: Received a request to fetch block {:?} from the network",
                    parent_block_hash
                );
                let inner = self.inner.clone();
                self.inner.runtime_handle.spawn(
                    async move {
                        let result = inner.request_parent_block(parent_block_hash).await;
                        if let Some(sender) = response
                            && let Err(e) = sender.send(result)
                        {
                            tracing::error!("Failed to send response: {:?}", e);
                        }
                    }
                    .instrument(tracing::info_span!("request_parent_block")),
                );
            }
            SyncChainServiceMessage::PullPayloadFromTheNetwork {
                evm_block_hash,
                response,
                use_trusted_peers_only,
            } => {
                debug!(
                    "SyncChainService: Received a request to force pull an execution payload for evm block hash {:?}",
                    evm_block_hash
                );
                let inner = self.inner.clone();
                self.inner.runtime_handle.spawn(
                    async move {
                        let result = inner
                            .gossip_data_handler
                            .pull_and_add_execution_payload_to_cache(
                                evm_block_hash,
                                use_trusted_peers_only,
                            )
                            .await;
                        if let Err(e) = response.send(result) {
                            tracing::error!("Failed to send response: {:?}", e);
                        }
                    }
                    .instrument(tracing::info_span!("pull_execution_payload")),
                );
            }
            SyncChainServiceMessage::AttemptReprocessingBlock(block_hash) => {
                debug!(
                    "SyncChainService: Received a request to attempt reprocessing block {:?}",
                    block_hash
                );
                let inner = self.inner.clone();
                self.inner.runtime_handle.spawn(async move {
                    // Get cached block header from block_pool
                    if let Some(cached_block) = inner.block_pool.get_cached_block(&block_hash).await
                    {
                        if let Err(e) = inner
                            .block_pool
                            .process_block(
                                Arc::clone(&cached_block.block),
                                cached_block.is_fast_tracking,
                            )
                            .await
                        {
                            error!("Failed to reprocess block {:?}: {:?}", block_hash, e);
                        }
                    } else {
                        error!(
                            "Cannot reprocess block {:?} - not found in cache",
                            block_hash
                        );
                    }
                });
            }
        }
        Ok(())
    }
}

/// Groups the sync-related configuration values used throughout `sync_chain`.
struct SyncParams {
    migration_depth: usize,
    sync_mode: SyncMode,
    is_trusted_mode: bool,
    is_a_genesis_node: bool,
    block_batch_size: usize,
    block_index_peer_count: usize,
    retry_block_request_timeout_secs: u64,
    wait_queue_slot_timeout_secs: u64,
    wait_queue_slot_max_attempts: usize,
    genesis_peer_discovery_timeout_millis: u64,
    min_active_peers: usize,
    peer_wait_timeout_millis: u64,
}

impl SyncParams {
    fn from_config(config: &Config) -> Self {
        let sync_mode = config.node_config.sync_mode;
        Self {
            migration_depth: config.consensus.block_migration_depth as usize,
            sync_mode,
            is_trusted_mode: matches!(sync_mode, SyncMode::Trusted),
            is_a_genesis_node: matches!(config.node_config.node_mode, NodeMode::Genesis),
            block_batch_size: config.node_config.sync.block_batch_size,
            block_index_peer_count: config.node_config.sync.block_index_peer_count,
            retry_block_request_timeout_secs: config
                .node_config
                .sync
                .retry_block_request_timeout_secs,
            wait_queue_slot_timeout_secs: config.node_config.sync.wait_queue_slot_timeout_secs,
            wait_queue_slot_max_attempts: config.node_config.sync.wait_queue_slot_max_attempts,
            genesis_peer_discovery_timeout_millis: config
                .node_config
                .genesis_peer_discovery_timeout_millis,
            min_active_peers: config.node_config.sync.min_active_peers,
            peer_wait_timeout_millis: config.node_config.sync.peer_wait_timeout_millis,
        }
    }
}

#[instrument(skip_all, err)]
async fn sync_chain<B: BlockDiscoveryFacade, M: MempoolFacade>(
    sync_state: ChainSyncState,
    peer_list: &PeerList,
    mut start_sync_from_height: usize,
    config: &irys_types::Config,
    gossip_data_handler: Arc<GossipDataHandler<M, B>>,
    runtime_handle: &tokio::runtime::Handle,
) -> ChainSyncResult<()> {
    let gossip_client = &gossip_data_handler.gossip_client;
    let params = SyncParams::from_config(config);

    // If the peer doesn't have any blocks, it should start syncing from 1, as the genesis block
    // should always be present
    if start_sync_from_height == 0 {
        start_sync_from_height = 1;
    }

    if !check_sync_preconditions(&sync_state, &params, start_sync_from_height) {
        return Ok(());
    }

    if !initialize_sync_mode(
        &sync_state,
        &params,
        config,
        peer_list,
        gossip_client,
        start_sync_from_height,
    )
    .await?
    {
        return Ok(());
    }

    let block_queue = fetch_initial_block_index(
        &sync_state,
        &params,
        peer_list,
        gossip_client,
        &gossip_data_handler.block_index,
    )
    .await?;

    if !block_queue.is_empty() {
        run_sync_loop(
            &sync_state,
            &params,
            config,
            peer_list,
            gossip_client,
            &gossip_data_handler,
            block_queue,
            start_sync_from_height,
            runtime_handle,
        )
        .await?;
    }

    finalize_sync(
        &sync_state,
        &params,
        peer_list,
        gossip_client,
        &gossip_data_handler,
    )
    .await;

    info!("Sync task: Gossip service sync task completed");
    Ok(())
}

/// Checks early-exit conditions: gossip reception disabled, genesis node with no blocks.
/// Returns `true` if sync should proceed, `false` if it should be skipped.
fn check_sync_preconditions(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    start_sync_from_height: usize,
) -> bool {
    if !sync_state.is_gossip_reception_enabled() {
        debug!("Sync task: Gossip reception is disabled, skipping sync");
        sync_state.finish_sync();
        return false;
    }

    sync_state.set_syncing_from(start_sync_from_height);
    sync_state.set_trusted_sync(params.is_trusted_mode);

    if params.is_a_genesis_node && sync_state.sync_target_height() <= 1 {
        debug!("Sync task: The node is a genesis node with no blocks, skipping the sync task");
        sync_state.finish_sync();
        return false;
    }

    true
}

/// Waits for active peers and initializes trusted sync mode if applicable.
/// Returns `true` if sync should proceed, `false` if it should be skipped (genesis node cases).
async fn initialize_sync_mode(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    config: &Config,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    start_sync_from_height: usize,
) -> ChainSyncResult<bool> {
    debug!(
        "Sync task: Starting a chain sync task, waiting for active peers. Mode: {:?}, starting from height: {}, trusted mode: {}",
        params.sync_mode,
        start_sync_from_height,
        sync_state.is_trusted_sync()
    );

    if params.is_a_genesis_node {
        warn!(
            wanted = params.min_active_peers,
            timeout_ms = params.genesis_peer_discovery_timeout_millis,
            "Sync task: genesis node waiting for up to {} active peer(s); will proceed best-effort with however many peers are reachable at the timeout, or skip sync entirely if none arrive within {}ms",
            params.min_active_peers,
            params.genesis_peer_discovery_timeout_millis
        );
        let count = peer_list
            .wait_for_active_peers(
                params.min_active_peers,
                Duration::from_millis(params.genesis_peer_discovery_timeout_millis),
            )
            .await;
        if count == 0 {
            warn!(
                wanted = params.min_active_peers,
                timeout_ms = params.genesis_peer_discovery_timeout_millis,
                "Sync task: genesis node found 0 active peers within {}ms (wanted {}); skipping the sync task",
                params.genesis_peer_discovery_timeout_millis,
                params.min_active_peers
            );
            sync_state.finish_sync();
            return Ok(false);
        }
        info!(
            "Genesis node has {} active peer(s) (wanted {})",
            count, params.min_active_peers
        );
    } else {
        sync_state.set_is_syncing(true);
        let count = peer_list
            .wait_for_active_peers(
                params.min_active_peers,
                Duration::from_millis(params.peer_wait_timeout_millis),
            )
            .await;
        if count == 0 {
            // Without this skip the next call (`fetch_initial_block_index` →
            // `get_block_index`) bails on the empty peer set and aborts node
            // startup — defeating the hybrid-peer-wait contract. Skipping
            // best-effort lets the node start; re-engagement happens via the
            // periodic sync check (`SyncConfig::periodic_sync_check_interval_secs`,
            // 30s default) which compares local height against trusted peers
            // and spawns a fresh sync task when behind. Note: there is no
            // peer-event-driven re-engagement here, so the worst-case wait
            // before sync resumes is one periodic interval.
            warn!(
                wanted = params.min_active_peers,
                timeout_ms = params.peer_wait_timeout_millis,
                "Sync task: peer node found 0 active peers within {}ms (wanted {}); skipping initial sync to let startup complete; sync will re-engage on next periodic check",
                params.peer_wait_timeout_millis,
                params.min_active_peers
            );
            sync_state.set_is_syncing(false);
            sync_state.finish_sync();
            return Ok(false);
        }
        if count < params.min_active_peers {
            warn!(
                "Sync task: proceeding with {} active peer(s) (wanted {}) after {}ms timeout",
                count, params.min_active_peers, params.peer_wait_timeout_millis
            );
        }
    }

    debug!("Sync task: Syncing started");

    if params.is_trusted_mode {
        let trusted_peers = peer_list.online_trusted_peers();
        if trusted_peers.is_empty() {
            return if params.is_a_genesis_node {
                sync_state.mark_processed(sync_state.sync_target_height());
                sync_state.finish_sync();
                Ok(false)
            } else {
                Err(ChainSyncError::Network(
                    "No trusted peers available".to_string(),
                ))
            };
        }

        if let Err(err) = check_and_update_full_validation_switch_height(
            config,
            peer_list,
            gossip_client,
            sync_state,
        )
        .await
        {
            if params.is_a_genesis_node {
                warn!(
                    "Since the node is a genesis node, skipping the sync task due to being unable to verify the full validation switch height from trusted peers: {}",
                    err
                );
            } else {
                return Err(err);
            }
        }
    }

    Ok(true)
}

/// Fetches the initial block index from the network and prepares the block queue.
/// Returns an empty queue if no blocks are available; lifecycle completion is handled by `finalize_sync`.
async fn fetch_initial_block_index(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    local_block_index: &BlockIndexReadGuard,
) -> ChainSyncResult<VecDeque<BlockIndexItem>> {
    let block_index = match get_block_index(
        peer_list,
        gossip_client,
        local_block_index,
        // +1, because the index endpoint is inclusive, and we don't want to fetch the last block again
        sync_state.sync_target_height() + 1,
        params.block_batch_size,
        params.block_index_peer_count,
        BLOCK_INDEX_RETRIES,
        params.is_trusted_mode,
    )
    .await
    {
        Ok(index) => {
            debug!("Sync task: Fetched block index: {:?}", index);
            index
        }
        Err(err) => {
            error!("Sync task: Failed to fetch block index: {}", err);
            if params.is_a_genesis_node {
                warn!(
                    "Sync task: Because the node is a genesis node, skipping the sync task due to being unable to fetch the index from peers"
                );
                vec![]
            } else {
                return Err(err);
            }
        }
    };

    let block_queue = VecDeque::from(block_index);

    // If no new blocks were added to the index, nothing is going to mark
    //  the tip as processed
    if block_queue.is_empty() {
        debug!(
            "Sync task: No new blocks to process, marking the current sync target height as processed"
        );
        sync_state.mark_processed(sync_state.sync_target_height());
    } else {
        sync_state.set_is_syncing(true);
    }

    Ok(block_queue)
}

/// Main sync loop: pulls blocks from the network in batches and processes them.
async fn run_sync_loop<B: BlockDiscoveryFacade, M: MempoolFacade>(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    config: &Config,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    gossip_data_handler: &Arc<GossipDataHandler<M, B>>,
    mut block_queue: VecDeque<BlockIndexItem>,
    start_sync_from_height: usize,
    runtime_handle: &tokio::runtime::Handle,
) -> ChainSyncResult<()> {
    let mut blocks_to_request = block_queue.len();
    let mut sync_target = sync_state.sync_target_height() + block_queue.len();
    sync_state.set_sync_target_height(sync_target);

    while let Some(block) = block_queue.pop_front() {
        if sync_state.is_queue_full() {
            wait_for_queue_slot(
                sync_state,
                params,
                peer_list,
                gossip_client,
                gossip_data_handler,
            )
            .await?;
        }

        spawn_block_pull_task(
            sync_state,
            gossip_data_handler,
            block.block_hash,
            runtime_handle,
        );

        blocks_to_request -= 1;
        if blocks_to_request == 0 {
            match replenish_block_batch(
                sync_state,
                params,
                config,
                peer_list,
                gossip_client,
                &gossip_data_handler.block_index,
                &mut block_queue,
                &mut sync_target,
                start_sync_from_height,
            )
            .await?
            {
                BatchReplenishResult::Replenished { new_count } => {
                    blocks_to_request = new_count;
                }
                BatchReplenishResult::SyncComplete => break,
            }
        }
    }

    Ok(())
}

/// Waits for all blocks to be processed, marks sync as finished, and pulls highest blocks from peers.
async fn finalize_sync<B: BlockDiscoveryFacade, M: MempoolFacade>(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    gossip_data_handler: &Arc<GossipDataHandler<M, B>>,
) {
    debug!(
        "Sync task: Block queue is empty, waiting for the highest processed block to reach the target sync height"
    );
    sync_state
        .wait_for_processed_block_to_reach_target()
        .in_current_span()
        .await;
    sync_state.finish_sync();

    // After finishing primary sync, best-effort pull of all unique highest blocks announced by peers.
    match pull_unique_highest_blocks(
        peer_list,
        gossip_client,
        gossip_data_handler.clone(),
        params.is_trusted_mode,
        params.retry_block_request_timeout_secs,
    )
    .await
    {
        Ok(()) => {
            debug!("Post-sync: Pulled unique highest blocks, if any");
        }
        Err(e) => {
            warn!("Post-sync: Failed to pull unique highest blocks: {}", e);
        }
    }
}

/// Spawns a tokio task that pulls and processes a single block from the network.
fn spawn_block_pull_task<B: BlockDiscoveryFacade, M: MempoolFacade>(
    sync_state: &ChainSyncState,
    gossip_data_handler: &Arc<GossipDataHandler<M, B>>,
    block_hash: BlockHash,
    runtime_handle: &tokio::runtime::Handle,
) {
    let sync_state = sync_state.clone();
    let data_handler = gossip_data_handler.clone();

    runtime_handle.spawn(
        async move {
            debug!(
                "Sync task: Requesting block {:?} (sync target height is {}) from the network",
                block_hash,
                sync_state.sync_target_height()
            );

            match data_handler
                .pull_and_process_block(block_hash, sync_state.is_syncing_from_a_trusted_peer())
                .await
            {
                Ok(()) => {
                    debug!("Sync task: Successfully processed block {:?}", block_hash);
                }
                Err(e) => {
                    error!("Sync task: Failed to process block {:?}: {}", block_hash, e);
                }
            }
        }
        .in_current_span(),
    );
}

enum BatchReplenishResult {
    Replenished { new_count: usize },
    SyncComplete,
}

/// Fetches the next batch of blocks from the network when the current batch is exhausted.
/// Returns `SyncComplete` if no more blocks are available, or `Replenished` with the new count.
async fn replenish_block_batch(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    config: &Config,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    local_block_index: &BlockIndexReadGuard,
    block_queue: &mut VecDeque<BlockIndexItem>,
    sync_target: &mut usize,
    start_sync_from_height: usize,
) -> ChainSyncResult<BatchReplenishResult> {
    if params.is_trusted_mode {
        check_and_update_full_validation_switch_height(
            config,
            peer_list,
            gossip_client,
            sync_state,
        )
        .await?;
    }

    let additional_index = get_block_index(
        peer_list,
        gossip_client,
        local_block_index,
        *sync_target,
        params.block_batch_size,
        params.block_index_peer_count,
        BLOCK_INDEX_RETRIES,
        params.is_trusted_mode,
    )
    .await?;

    *sync_target += additional_index.len();
    sync_state.set_sync_target_height(*sync_target);

    block_queue.extend(additional_index);
    let new_count = block_queue.len();

    if new_count == 0 {
        let estimated_height =
            estimate_canonical_height(peer_list, gossip_client, start_sync_from_height as u64)
                .await;
        let safe_threshold = (sync_state
            .sync_target_height()
            .saturating_add(params.migration_depth))
        .saturating_sub(1) as u64;
        if estimated_height > safe_threshold {
            error!(
                "block index request for entries >{} returned no extra results, but the estimated network height is {} (threshold: {})",
                sync_target, estimated_height, safe_threshold
            );
            return Err(ChainSyncError::Internal(format!(
                "Block index request for entries >{} returned no extra results, but the estimated network height is {} (threshold: {})",
                sync_target, estimated_height, safe_threshold
            )));
        }
        debug!(
            "block index request for entries >{} returned no extra results",
            sync_target
        );
        return Ok(BatchReplenishResult::SyncComplete);
    }

    Ok(BatchReplenishResult::Replenished { new_count })
}

/// Waits for a queue slot to become available, with retry logic that attempts
/// to trigger block processing if the queue remains full with no active validations.
async fn wait_for_queue_slot<B: BlockDiscoveryFacade, M: MempoolFacade>(
    sync_state: &ChainSyncState,
    params: &SyncParams,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    gossip_data_handler: &GossipDataHandler<M, B>,
) -> ChainSyncResult<()> {
    debug!("Sync task: Block queue is full, waiting for an empty slot");

    match sync_state
        .wait_for_an_empty_queue_slot_with_validation_awareness(
            Duration::from_secs(params.wait_queue_slot_timeout_secs),
            params.wait_queue_slot_max_attempts,
        )
        .await
    {
        Ok(()) => {
            debug!("Sync task: Queue slot became available");
            return Ok(());
        }
        Err(e) => {
            warn!(
                "Sync task: Wait failed ({}), attempting to trigger block processing",
                e
            );
        }
    }

    // All attempts failed with no active validations - try to trigger processing
    let retry_height = sync_state.highest_processed_block() + 1;
    debug!(
        "Sync task: Attempting to request block at height {} to trigger processing",
        retry_height
    );

    match get_block_index(
        peer_list,
        gossip_client,
        &gossip_data_handler.block_index,
        retry_height,
        1, // Just get one block
        params.block_index_peer_count,
        QUEUE_SLOT_RETRY_BLOCK_INDEX_RETRIES,
        params.is_trusted_mode,
    )
    .await
    {
        Ok(retry_index) if !retry_index.is_empty() => {
            let retry_block = &retry_index[0];
            debug!(
                "Sync task: Got retry block {:?} for height {}, requesting from network",
                retry_block.block_hash, retry_height
            );

            match timeout(
                Duration::from_secs(params.retry_block_request_timeout_secs),
                gossip_data_handler.pull_and_process_block(
                    retry_block.block_hash,
                    sync_state.is_syncing_from_a_trusted_peer(),
                ),
            )
            .await
            {
                Ok(Ok(())) => {
                    debug!(
                        "Sync task: Successfully requested retry block {:?} from network",
                        retry_block.block_hash
                    );
                    // Give some time for validation to start, then continue the loop
                    tokio::time::sleep(RETRY_BLOCK_VALIDATION_GRACE).await;
                }
                Ok(Err(e)) => {
                    warn!(
                        "Sync task: Failed to request retry block {:?} from network: {}",
                        retry_block.block_hash, e
                    );
                }
                Err(_) => {
                    warn!(
                        "Sync task: Timeout ({:?}s) while requesting retry block {:?} from network",
                        params.retry_block_request_timeout_secs, retry_block.block_hash
                    );
                }
            }
        }
        Ok(_) => {
            warn!(
                "Sync task: Retry attempt returned empty index for height {}",
                retry_height
            );
        }
        Err(err) => {
            warn!(
                "Sync task: Failed to get retry block index for height {}: {}",
                retry_height, err
            );
        }
    }

    // Final check: if still no active validations and queue is still full, fail
    if sync_state.queue_full_with_no_active_validations() {
        error!("Sync task: Queue still full with no active validations after retry, exiting sync");
        return Err(ChainSyncError::Internal(
            "Failed to get queue slot after timeout and retries with no active validations"
                .to_string(),
        ));
    }

    Ok(())
}

/// Collects unique highest block hashes reported by peers and associates them
/// with the peers that reported each hash.
///
/// Selection strategy:
/// - If `use_trusted_peers_only` is true, query all trusted peers.
/// - Otherwise, query the top `top_n` active peers (default 10 if None).
///
/// For each selected peer, it requests `/info` and collects the `block_hash` and the peer's
/// reported `block_index_height`.
/// Returns a map of `block_hash -> (reported_height, Vec<(miner_address, PeerListItem)>)`.
/// If multiple peers report the same hash, the max height observed is retained and all reporting
/// peers are grouped together.
async fn pull_highest_blocks(
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    use_trusted_peers_only: bool,
    top_n: Option<usize>,
) -> ChainSyncResult<HashMap<BlockHash, (u64, Vec<(IrysPeerId, PeerListItem)>)>> {
    // Pick peers: trusted or top N active
    let peers: Vec<(IrysPeerId, irys_types::PeerListItem)> = if use_trusted_peers_only {
        debug!("Post-sync: Collecting the highest blocks from trusted peers");
        peer_list.online_trusted_peers()
    } else {
        let limit = top_n.unwrap_or(10);
        debug!(
            "Post-sync: Collecting the highest blocks from top {} active peers",
            limit
        );
        peer_list.top_active_peers(Some(limit), None)
    };

    if peers.is_empty() {
        warn!("Post-sync: No peers available to pull the highest blocks from");
        return Err(ChainSyncError::Network(
            "No online peers available".to_string(),
        ));
    }

    let mut peers_by_top_block_hash: HashMap<BlockHash, (u64, Vec<(IrysPeerId, PeerListItem)>)> =
        HashMap::new();

    for (miner_address, peer) in peers {
        match gossip_client.get_info(peer.address).await {
            Ok(info) => {
                let hash = info.block_hash;
                let height = info.height;
                let entry = peers_by_top_block_hash
                    .entry(hash)
                    .or_insert_with(|| (height, Vec::new()));
                // Retain the max reported height for this hash
                if height > entry.0 {
                    entry.0 = height;
                }
                // Avoid duplicates if same miner appears more than once (shouldn't, but safe)
                if !entry.1.iter().any(|(addr, _)| addr == &miner_address) {
                    entry.1.push((miner_address, peer.clone()));
                }
                debug!(
                    "Post-sync: Peer {:?} reported highest block hash {:?} (gossip: {})",
                    miner_address, hash, peer.address.gossip
                );
            }
            Err(err) => {
                warn!(
                    "Post-sync: Failed to fetch node info from peer {:?} (gossip: {}): {}",
                    miner_address, peer.address.gossip, err
                );
            }
        }
    }

    Ok(peers_by_top_block_hash)
}

/// Collects unique highest block hashes from peers and pulls each of them in parallel.
/// Each pull uses the same timeout logic as used elsewhere in the sync task.
async fn pull_unique_highest_blocks<B: BlockDiscoveryFacade, M: MempoolFacade>(
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    gossip_data_handler: Arc<GossipDataHandler<M, B>>,
    use_trusted_peers_only: bool,
    retry_block_request_timeout_secs: u64,
) -> ChainSyncResult<()> {
    // Collect unique hashes with their reporting peers (trusted or top-N active peers)
    let peers_by_top_block_hash =
        pull_highest_blocks(peer_list, gossip_client, use_trusted_peers_only, None).await?;

    if peers_by_top_block_hash.is_empty() {
        debug!("Post-sync: No unique highest blocks reported by peers");
        return Ok(());
    }

    let mut futures = Vec::new();
    for (block_hash, (reported_height, peers)) in peers_by_top_block_hash {
        debug!(
            "Post-sync: Considering pull of block {:?} (height {}) reported by {} peer(s)",
            block_hash,
            reported_height,
            peers.len()
        );
        // Filter out blocks that are already processed or currently
        // being processed. The dedup helper also re-emits
        // `AttemptReprocessingBlock` for parked-after-SoftInternal
        // blocks whose per-block cooldown has elapsed, so periodic-sync
        // re-pulls can recover a parked tip block whose child has not
        // arrived (the orphan-resolve recovery path is otherwise the
        // only non-LRU way out of the parked state — see the
        // `BlockDedupStatus::ParkedReadyForRetry` path in block_pool).
        if gossip_data_handler
            .block_pool
            .dedup_and_maybe_emit_reprocess(&block_hash, reported_height)
            .await
        {
            debug!(
                "Post-sync: Skipping already-processed block {:?} (height {})",
                block_hash, reported_height
            );
            continue;
        }

        if peers.is_empty() {
            warn!(
                "Post-sync: No peers associated with the reported block hash {:?} (skipping)",
                block_hash
            );
            continue;
        }

        let handler = gossip_data_handler.clone();
        // Retry sequentially across available peers for this hash until success or exhaustion
        futures.push(async move {
            let mut success = false;
            for (idx, peer) in peers.into_iter().enumerate() {
                let attempt_num = idx + 1;
                match tokio::time::timeout(
                    Duration::from_secs(retry_block_request_timeout_secs),
                    handler.pull_and_process_block_from_peer(block_hash, &peer),
                )
                .await
                {
                    Ok(Ok(())) => {
                        debug!(
                            "Post-sync: Pulled block {:?} from peer {:?} on attempt {}",
                            block_hash, peer.0, attempt_num
                        );
                        success = true;
                        break;
                    }
                    Ok(Err(e)) => {
                        warn!(
                            "Post-sync: Attempt {} failed to pull block {:?} from peer {:?}: {}",
                            attempt_num, block_hash, peer.0, e
                        );
                    }
                    Err(_) => {
                        warn!(
                            "Post-sync: Attempt {} timed out ({}s) pulling block {:?} from peer {:?}",
                            attempt_num, retry_block_request_timeout_secs, block_hash, peer.0
                        );
                    }
                }

                // Small backoff before trying another peer
                tokio::time::sleep(Duration::from_millis(100)).await;
            }

            if !success {
                warn!(
                    "Post-sync: Exhausted all peers without pulling block {:?}",
                    block_hash
                );
            }
        });
    }

    // Run all pulls in parallel and wait for completion
    futures::future::join_all(futures).await;
    Ok(())
}

async fn check_and_update_full_validation_switch_height(
    config: &Config,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    sync_state: &ChainSyncState,
) -> ChainSyncResult<()> {
    // We should enable full validation when the index nears the (tip - migration depth)
    let migration_depth = config.consensus.block_migration_depth as usize;
    let trusted_peers = peer_list.online_trusted_peers();
    if trusted_peers.is_empty() {
        return Err(ChainSyncError::Network(
            "No trusted peers available".to_string(),
        ));
    }

    let mut switch_height_set = false;
    let max_retries = 5;

    for retry_attempt in 0..max_retries {
        if retry_attempt > 0 {
            debug!(
                "Sync task: Retry attempt {} for fetching node info from trusted peers",
                retry_attempt + 1
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        for (_, peer) in trusted_peers.iter() {
            debug!("Sync task: Trusted peer: {:?}", peer);
            let node_info = match gossip_client.get_info(peer.address).await {
                Ok(info) => info,
                Err(err) => {
                    warn!(
                        "Sync task: Failed to fetch node info from trusted peer {}: {}, trying another peer",
                        peer.address.gossip, err
                    );
                    continue;
                }
            };

            let index_tip = node_info.block_index_height;
            if index_tip > migration_depth as u64 {
                let switch_height = index_tip as usize - migration_depth;
                sync_state.set_switch_to_full_validation_at_height(Some(switch_height));
                debug!(
                    "Sync task: Setting switch to full validation at height {}",
                    switch_height
                );
                switch_height_set = true;
                break; // Exit the inner loop as soon as we successfully get data from a peer
            } else {
                warn!(
                    "Sync task: Not enough blocks in the index to switch to full validation, index tip: {}, migration depth: {}",
                    index_tip, migration_depth
                );
                switch_height_set = true;
                break; // Exit the inner loop as we got valid data, even if we can't set switch height
            }
        }

        if switch_height_set {
            break; // Exit the outer retry loop if we successfully got data
        }
    }

    if !switch_height_set {
        Err(ChainSyncError::Network(
            "Failed to get node info from any trusted peer after 5 retry attempts".to_string(),
        ))
    } else {
        Ok(())
    }
}

#[instrument(skip_all, fields(
    index_request.start = start,
    index_request.limit = limit,
    index_request.peer_count = peer_count,
    index_request.retries = retries,
    index_request.fetch_from_trusted_peers_only = fetch_from_trusted_peers_only
), err)]
async fn get_block_index(
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    local_block_index: &BlockIndexReadGuard,
    start: usize,
    limit: usize,
    peer_count: usize,
    retries: usize,
    fetch_from_trusted_peers_only: bool,
) -> ChainSyncResult<Vec<BlockIndexItem>> {
    // A limit of 0 asks for the default page size of the server. Send that
    // size explicitly, so the length rule of `check_index_answer` applies.
    let limit = if limit == 0 {
        DEFAULT_BLOCK_INDEX_QUERY_LIMIT
    } else {
        limit
    };
    debug!(
        "Fetching block index starting from height {} with limit {}",
        start, limit
    );
    // Ideally, if we fetch an index batch, we should wait until the whole batch is processed
    //  before fetching the next batch to avoid errors in case if a batch had a faulty block.
    //  However, in the first version it doesn't matter as much as the first release, since
    //  at first the network is going to run in a controlled environment with trusted nodes.
    //  However, we should make a more sophisticated algorithm for a follow-up release.
    let peers = synced_peers_sorted_by_cumulative_diff(
        peer_list,
        gossip_client,
        fetch_from_trusted_peers_only,
    )
    .await?;

    if peers.is_empty() {
        return Err(ChainSyncError::Network("No peers available".to_string()));
    }

    // Sources in the order to ask them: highest advertised index height first.
    // The checks in `check_index_answer` hold each answer to that height and
    // its hash. Nothing checks a claimed cumulative difficulty. The shuffle
    // before the stable sort mixes the sources at the same height.
    let mut sources: Vec<_> = peers.into_values().flatten().collect();
    sources.shuffle(&mut rand::thread_rng());
    sources.sort_by(|a, b| b.2.block_index_height.cmp(&a.2.block_index_height));
    // Ask only the sources that advertise entries from `start`. The other
    // sources have no entries to give, and their empty answers must not end
    // the fetch while a source with entries can still answer.
    sources.retain(|(_, _, claims)| claims.block_index_height >= start as u64);
    if sources.is_empty() {
        return Ok(Vec::new());
    }

    // Overlap anchor: when our index has the entry just before `start`, ask
    // from that entry and require the answer to start with our hash. Our index
    // holds only migrated blocks, so an answer that does not extend it is not
    // on our chain. Our own index can be wrong, so such an answer does not
    // lower the peer score. Without that entry, ask from `start` with no
    // anchor.
    let anchor_hash = start
        .checked_sub(1)
        .and_then(|anchor_height| local_block_index.read().get_item(anchor_height as u64))
        .map(|item| item.block_hash);
    let query = match anchor_hash {
        // `limit + 1` asks for the anchor entry and `limit` new entries. The
        // server rejects a limit above its maximum, so at the maximum ask for
        // `limit` entries: one new entry fewer.
        Some(_) => BlockIndexQuery {
            height: start - 1,
            limit: if limit >= MAX_BLOCK_INDEX_QUERY_LIMIT {
                limit
            } else {
                limit + 1
            },
        },
        None => BlockIndexQuery {
            height: start,
            limit,
        },
    };

    // A source whose answer breaks a rule is not asked again in this call.
    let mut rejected_sources = HashSet::new();
    // The rejected answers by kind. They select the error when no answer is
    // valid.
    let mut answers_that_do_not_connect = 0_usize;
    let mut answer_contradicts_claims = false;

    for _ in 0..retries {
        // Ask `peer_count` sources at the same time and use the longest valid
        // answer. With a `limit` above 0, the length rule makes each valid
        // answer from these sources non-empty. With a `limit` of 0, an empty
        // answer is not used.
        for group in sources.chunks(peer_count) {
            debug!("Fetching block index from a group of {} peers", group.len());
            let answers = futures::future::join_all(group.iter().map(|(peer_id, peer, claims)| {
                let query = query.clone();
                async move {
                    debug!(
                        peer.address = ?peer.address.gossip,
                        index.start = query.height,
                        index.limit = query.limit,
                        "Fetching block index from peer {:?}",
                        peer_id
                    );
                    let answer = gossip_client.get_block_index(peer.address, query).await;
                    (peer_id, peer, claims, answer)
                }
            }))
            .await;

            let mut longest_valid_answer: Option<Vec<BlockIndexItem>> = None;
            for (peer_id, peer, claims, answer) in answers {
                match answer {
                    Ok(index) => match check_index_answer(index, &query, anchor_hash, claims) {
                        Ok(index) => {
                            debug!(
                                peer.address = ?peer.address.gossip,
                                "Fetched {} new block index entries from peer {:?}",
                                index.len(),
                                peer_id
                            );
                            if !index.is_empty()
                                && longest_valid_answer
                                    .as_ref()
                                    .is_none_or(|longest| index.len() > longest.len())
                            {
                                longest_valid_answer = Some(index);
                            }
                        }
                        Err(rejection) => {
                            warn!(
                                peer.address = ?peer.address.gossip,
                                index.start = query.height,
                                index.limit = query.limit,
                                "Block index answer from peer {:?} is not valid: {}",
                                peer_id,
                                rejection
                            );
                            rejected_sources.insert(*peer_id);
                            match rejection {
                                // The answer contradicts the peer's own
                                // `/info` claims.
                                IndexAnswerRejection::ContradictsClaims(broken_rule) => {
                                    peer_list.decrease_peer_score_by_peer_id(
                                        peer_id,
                                        ScoreDecreaseReason::BogusData(broken_rule),
                                    );
                                    answer_contradicts_claims = true;
                                }
                                // Our own index can be the cause, so the peer
                                // score does not change.
                                IndexAnswerRejection::DoesNotConnect(_) => {
                                    answers_that_do_not_connect += 1;
                                }
                            }
                        }
                    },
                    Err(error) => {
                        warn!(
                            peer.address = ?peer.address.gossip,
                            index.start = query.height,
                            index.limit = query.limit,
                            "Failed to fetch a block index from peer {:?}: {:?}",
                            peer_id, error
                        );
                    }
                }
            }

            if let Some(index) = longest_valid_answer {
                return Ok(index);
            }
        }

        sources.retain(|(peer_id, _, _)| !rejected_sources.contains(peer_id));
    }

    // No answer is valid. When each rejected answer broke only the anchor
    // rule, our own index is the most likely cause. Report a local problem,
    // not a sync failure.
    if answers_that_do_not_connect > 0 && !answer_contradicts_claims {
        return Err(ChainSyncError::LocalIndexMismatch(format!(
            "the answers of {} peer(s) do not start with our entry at height {}",
            answers_that_do_not_connect, query.height
        )));
    }

    // Each source that advertised entries broke its own claims. The other
    // sources advertise no entries from `start`, so there is nothing to fetch.
    if sources.is_empty() && answers_that_do_not_connect == 0 {
        return Ok(Vec::new());
    }

    Err(ChainSyncError::Network(
        "Failed to fetch block index from peer".to_string(),
    ))
}

/// The rule that a block index answer breaks.
#[derive(Debug, thiserror::Error)]
enum IndexAnswerRejection {
    /// The answer contradicts the `/info` claims of the peer.
    #[error("{0}")]
    ContradictsClaims(String),
    /// The first entry of the answer is not our anchor entry.
    #[error("{0}")]
    DoesNotConnect(String),
}

/// Checks a block index answer against the `/info` claims of the peer and
/// against our anchor entry. Returns the entries after the anchor entry, or
/// the rule that the answer breaks.
fn check_index_answer(
    mut answer: Vec<BlockIndexItem>,
    query: &BlockIndexQuery,
    anchor_hash: Option<BlockHash>,
    claims: &NodeInfo,
) -> Result<Vec<BlockIndexItem>, IndexAnswerRejection> {
    if !index_answer_length_matches(
        claims.block_index_height,
        query.height,
        query.limit,
        answer.len(),
    ) {
        return Err(IndexAnswerRejection::ContradictsClaims(format!(
            "{} entries from height {} do not match the advertised index height {}",
            answer.len(),
            query.height,
            claims.block_index_height
        )));
    }

    // The entry at the advertised index height must have the advertised hash.
    // The peer index can grow after `/info`, so this entry is not always the
    // last one. Growth does not change the entries at or below that height.
    if let Some(offset) = claims
        .block_index_height
        .checked_sub(query.height as u64)
        .and_then(|offset| usize::try_from(offset).ok())
        && let Some(entry) = answer.get(offset)
        && entry.block_hash != claims.block_index_hash
    {
        return Err(IndexAnswerRejection::ContradictsClaims(format!(
            "entry at the advertised index height {} has hash {}, not the advertised hash {}",
            claims.block_index_height, entry.block_hash, claims.block_index_hash
        )));
    }

    if let Some(anchor_hash) = anchor_hash
        && let Some(first) = answer.first()
    {
        if first.block_hash != anchor_hash {
            return Err(IndexAnswerRejection::DoesNotConnect(format!(
                "first entry at height {} has hash {}, not our hash {}",
                query.height, first.block_hash, anchor_hash
            )));
        }
        answer.remove(0);
    }

    Ok(answer)
}

/// The answer length must match the peer's advertised index height.
///
/// The index endpoint returns the entries at heights `start..start + limit`
/// that the peer has. A peer at index height `h` has the `h + 1` entries
/// `0..=h`, so it must return at least `min(limit, h + 1 - start)` entries.
/// More entries, up to `limit`, are valid: the peer index can grow between
/// `/info` and the index request. This is no weaker than an exact count,
/// because the same answer is valid from a peer that advertises a higher
/// height. The endpoint never returns more than `limit` entries.
///
/// `limit` is the limit sent in the query. `get_block_index` never sends 0.
fn index_answer_length_matches(
    advertised_index_height: u64,
    start: usize,
    limit: usize,
    answer_length: usize,
) -> bool {
    let entries_from_start = advertised_index_height
        .saturating_add(1)
        .saturating_sub(start as u64);
    let minimum_length = entries_from_start.min(limit as u64);
    answer_length as u64 >= minimum_length && answer_length <= limit
}

/// Local index compared with trusted peers that answered `/info`.
///
/// `behind` uses only peers that answered with `!is_syncing`. A syncing peer
/// cannot serve `sync_chain`, and spawning against it pauses the VDF before
/// the refusal. Its height is still recorded so the periodic check can warn
/// when the local index is behind a peer that is syncing.
#[derive(Debug)]
struct TrustedPeerIndexStatus {
    behind: bool,
    local_height: u64,
    /// Highest index height among trusted peers that answered with `!is_syncing`.
    /// `None` when every answering trusted peer is syncing.
    best_trusted_height: Option<u64>,
    /// Gossip address of the peer that reported `best_trusted_height`.
    best_peer_address: Option<SocketAddr>,
    /// Highest index height among trusted peers that answered with `is_syncing`.
    /// `None` when no trusted peer answered while syncing.
    best_syncing_height: Option<u64>,
    /// Gossip address of the peer that reported `best_syncing_height`.
    best_syncing_peer_address: Option<SocketAddr>,
    /// Trusted peers that answered with `!is_syncing` and whose own height is
    /// past the gap that makes `behind` true. Only these can supply the tip
    /// that triggered the check, so only these may start a sync.
    sync_source_peer_ids: Vec<IrysPeerId>,
}

/// Same gap as `behind`. The peer is syncing, so the check warns and does not
/// start a sync. Starting one would pause the VDF and then refuse.
fn warn_if_behind_syncing_trusted_peer(migration_depth: u64, status: &TrustedPeerIndexStatus) {
    let Some((best_syncing_height, best_syncing_peer_address)) = status
        .best_syncing_height
        .zip(status.best_syncing_peer_address)
    else {
        return;
    };
    // Same comparison as `behind`: local index + 2 * migration depth.
    if is_index_behind_trusted_height(status.local_height, best_syncing_height, migration_depth) {
        warn!(
            local_height = status.local_height,
            best_syncing_height,
            peer.address = %best_syncing_peer_address,
            "Periodic sync check: local index is behind a trusted peer that is syncing; not starting a sync"
        );
    }
}

/// Whether the periodic behind-check should start a chain sync.
///
/// `sync_chain` only makes progress with an active trusted peer that is not
/// syncing. Spawning without one pauses the VDF and sets `is_syncing`, then
/// skips or waits.
fn should_start_periodic_sync(behind: bool, has_active_not_syncing_trusted_peer: bool) -> bool {
    behind && has_active_not_syncing_trusted_peer
}

/// True when `trusted_height` is past the gap the local index can close
/// without a sync: `local + 2 * migration_depth`.
fn is_index_behind_trusted_height(
    local_height: u64,
    trusted_height: u64,
    migration_depth: u64,
) -> bool {
    local_height + (migration_depth * 2) < trusted_height
}

/// `is_active` is online and reputable. `sync_chain` waits on that set, then
/// drops peers that are still syncing.
fn has_active_not_syncing_trusted_peer(peer_list: &PeerList, peer_ids: &[IrysPeerId]) -> bool {
    peer_ids.iter().any(|peer_id| {
        peer_list
            .get_peer(peer_id)
            .is_some_and(|peer| peer.is_active())
    })
}

/// Compare the local index with the configured trusted set.
///
/// Queries run in parallel. Untrusted peers are not asked. Answers with
/// `is_syncing` set the syncing best height only. They do not set `behind`.
async fn is_local_index_is_behind_trusted_peers(
    config: &Config,
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    block_index: &BlockIndexReadGuard,
) -> ChainSyncResult<TrustedPeerIndexStatus> {
    let migration_depth = u64::from(config.consensus.block_migration_depth);

    // The configured trusted set, not the online subset. A trusted peer that
    // is only offline has not been disproven; this check is how we notice
    // the local index has fallen behind it.
    let trusted_peers = peer_list.all_trusted_peers();
    if trusted_peers.is_empty() {
        return Err(ChainSyncError::Network(
            "No trusted peers available".to_string(),
        ));
    }

    let futures = trusted_peers.iter().map(|(peer_id, peer)| {
        debug!("Sync task: Trusted peer: {:?}", peer);
        let gossip_client = gossip_client.clone();
        let peer_id = *peer_id;
        let gossip_address = peer.address.gossip;
        let address = peer.address;
        async move {
            match gossip_client.get_info(address).await {
                Ok(info) => Some((
                    peer_id,
                    gossip_address,
                    info.block_index_height,
                    info.is_syncing,
                )),
                Err(err) => {
                    // Queries run together, so a miss does not select another peer.
                    warn!("Sync task: Trusted peer {gossip_address} did not answer: {err}");
                    None
                }
            }
        }
    });

    let answers = futures::future::join_all(futures).await;

    // Migrated blocks land while `/info` is in flight. `behind` and the
    // sync-source set use the height after those calls return, so a node
    // that caught up during the wait is not reported behind.
    let local_height = block_index.read().latest_height();
    let is_ahead =
        |height: u64| is_index_behind_trusted_height(local_height, height, migration_depth);

    let mut any_answer = false;
    let mut best_trusted_height = None;
    let mut best_peer_address = None;
    let mut best_syncing_height = None;
    let mut best_syncing_peer_address = None;
    let mut sync_source_peer_ids = Vec::new();
    for (peer_id, gossip_address, height, is_syncing) in answers.into_iter().flatten() {
        any_answer = true;
        // The peer's index can be ahead of blocks it is willing to serve.
        // Keep the height for the warn. Do not let it set `behind`:
        // `sync_chain` refuses a syncing peer after the VDF is paused.
        if is_syncing {
            if best_syncing_height.is_none_or(|current| height > current) {
                best_syncing_height = Some(height);
                best_syncing_peer_address = Some(gossip_address);
            }
            continue;
        }
        // A peer at or near our height cannot serve the missing tip. A sync
        // started on its account pauses the VDF and makes no progress.
        if is_ahead(height) {
            sync_source_peer_ids.push(peer_id);
        }
        if best_trusted_height.is_none_or(|current| height > current) {
            best_trusted_height = Some(height);
            best_peer_address = Some(gossip_address);
        }
    }

    if !any_answer {
        return Err(ChainSyncError::Network(
            "Wasn't able to fetch node info from any of the trusted peers".to_string(),
        ));
    }

    let behind = best_trusted_height.is_some_and(is_ahead);

    Ok(TrustedPeerIndexStatus {
        behind,
        local_height,
        best_trusted_height,
        best_peer_address,
        best_syncing_height,
        best_syncing_peer_address,
        sync_source_peer_ids,
    })
}

/// Waits until the local canonical chain is as heavy as the chain that other nodes on
/// `chain_id` report. A report from another chain is ignored. Height is not sufficient:
/// a lighter fork can have the same height.
///
/// After the local chain reaches a reported tip, the tip is read again. The wait ends
/// when that read is missing or is not heavier than the local chain. A heavier read
/// becomes the new target.
///
/// The end of a chain sync does not show this: the last blocks are pulled, but they can
/// still wait for processing and validation. No pending validation does not show it
/// either, because a block enters the block tree only when its parent is there.
///
/// Only the trusted peers are asked when there are any. There is no time limit then: the
/// caller must not act on a chain that can be old. The caller cancels it at shutdown.
///
/// With no trusted peers, the active peers are asked, and the whole wait ends after
/// [`UNTRUSTED_PEER_TIP_WAIT_LIMIT`]. A node that knows no peers does not wait.
pub async fn wait_for_peer_tip(
    trusted_peers: &[PeerAddress],
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    chain_id: u64,
    local_difficulty: impl Fn() -> U256,
) {
    if !trusted_peers.is_empty() {
        wait_for_reported_tip(
            || trusted_peers.to_vec(),
            gossip_client,
            chain_id,
            local_difficulty,
        )
        .await;
        return;
    }

    if peer_list.all_peers_sorted_by_score().is_empty() {
        return;
    }
    let active_peers = || {
        peer_list
            .top_active_peers(None, None)
            .into_iter()
            .map(|(_, peer)| peer.address)
            .collect()
    };
    let caught_up = wait_for_reported_tip(active_peers, gossip_client, chain_id, &local_difficulty);
    if tokio::time::timeout(UNTRUSTED_PEER_TIP_WAIT_LIMIT, caught_up)
        .await
        .is_err()
    {
        warn!(
            local_difficulty = %local_difficulty(),
            "No trusted peers are configured, and the local tip did not reach the tip that other peers report in {:?}. Continuing with the local chain",
            UNTRUSTED_PEER_TIP_WAIT_LIMIT
        );
    }
}

/// Reads the heaviest tip that peers on `chain_id` report, then waits until the local
/// chain is at least that heavy. Asks again while no peer gives an answer for the first
/// target. After the local chain reaches the target, the tip is read again. No answer on
/// that read ends the wait: the target that was just reached is enough. A heavier read
/// becomes the new target.
///
/// While the local chain is behind a target, a warning is logged every
/// [`TIP_WAIT_PROGRESS_INTERVAL`] with both difficulties.
async fn wait_for_reported_tip(
    peers: impl Fn() -> Vec<PeerAddress>,
    gossip_client: &GossipClient,
    chain_id: u64,
    local_difficulty: impl Fn() -> U256,
) {
    let mut target_difficulty = loop {
        if let Some(difficulty) = heaviest_reported_tip(&peers(), gossip_client, chain_id).await {
            break difficulty;
        }
        warn!(
            "No peer that is in sync reported its tip, asking again in {:?}",
            PEER_TIP_RETRY_INTERVAL
        );
        tokio::time::sleep(PEER_TIP_RETRY_INTERVAL).await;
    };

    let mut next_warn = tokio::time::Instant::now() + TIP_WAIT_PROGRESS_INTERVAL;
    loop {
        info!(
            %target_difficulty,
            local_difficulty = %local_difficulty(),
            "Waiting for the local tip to reach the tip that peers report"
        );
        while local_difficulty() < target_difficulty {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if tokio::time::Instant::now() >= next_warn {
                warn!(
                    %target_difficulty,
                    local_difficulty = %local_difficulty(),
                    "The local tip is still behind the tip that peers report"
                );
                next_warn = tokio::time::Instant::now() + TIP_WAIT_PROGRESS_INTERVAL;
            }
        }

        let Some(fresh) = heaviest_reported_tip(&peers(), gossip_client, chain_id).await else {
            return;
        };
        if fresh <= local_difficulty() {
            return;
        }
        target_difficulty = fresh;
    }
}

/// The highest cumulative difficulty of a canonical tip that one of `peers` reports for
/// `chain_id`. A peer that is syncing does not count: its tip can be old. A peer on
/// another chain does not count.
async fn heaviest_reported_tip(
    peers: &[PeerAddress],
    gossip_client: &GossipClient,
    chain_id: u64,
) -> Option<U256> {
    let answers = futures::future::join_all(
        peers
            .iter()
            .map(|address| async move { (address, gossip_client.get_info(*address).await) }),
    )
    .await;

    answers
        .into_iter()
        .filter_map(|(address, answer)| match answer {
            Ok(info) if info.chain_id != chain_id => {
                warn!(
                    peer = %address.gossip,
                    reported_chain_id = info.chain_id,
                    local_chain_id = chain_id,
                    "Ignoring a tip from a different chain"
                );
                None
            }
            Ok(info) => (!info.is_syncing).then_some(info.cumulative_difficulty),
            Err(err) => {
                warn!("Peer {} did not answer: {}", address.gossip, err);
                None
            }
        })
        .max()
}

/// This function estimates the canonical height by querying trusted peers for their block index height.
/// It returns the highest block index height reported by trusted peers.
async fn estimate_canonical_height(
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    mut highest_trusted_peer_height: u64,
) -> u64 {
    let mut highest_difficulty = U256::zero();
    // Don't wait for hydration, since we're just asking the API endpoints of trusted peers
    let trusted_peers = peer_list.all_trusted_peers();
    if trusted_peers.is_empty() {
        warn!(
            "The node has no trusted peers configured, falling back to local index height for canonical height estimation"
        );
        return highest_trusted_peer_height;
    }

    let futures = trusted_peers.iter().map(|(_, peer)| {
        debug!("Sync task: Trusted peer: {:?}", peer);
        let gossip_client = gossip_client.clone();
        async move {
            match gossip_client.get_info(peer.address).await {
                Ok(info) => Some((info.block_index_height, info.cumulative_difficulty)),
                Err(err) => {
                    warn!("Sync task: Failed to fetch node info from trusted peer {}: {}, trying another peer", peer.address.gossip, err);
                    None
                }
            }
        }
    });

    let infos = futures::future::join_all(futures).await;

    for info in infos.into_iter().flatten() {
        let difficulty = info.1;
        if difficulty > highest_difficulty {
            debug!(
                "Sync task: Updating the highest trusted peer height from {} to the value from Info {:?}",
                highest_trusted_peer_height, info
            );
            highest_difficulty = difficulty;
            highest_trusted_peer_height = info.0;
        }
    }

    highest_trusted_peer_height
}

/// Peers grouped by advertised cumulative difficulty. Each peer comes with the
/// `/info` that it answered.
async fn synced_peers_sorted_by_cumulative_diff(
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    trusted_peers_only: bool,
) -> ChainSyncResult<BTreeMap<U256, Vec<(IrysPeerId, PeerListItem, NodeInfo)>>> {
    synced_peers_sorted_by_cumulative_diff_with_timeouts(
        peer_list,
        gossip_client,
        trusted_peers_only,
        SYNCED_PEER_DISCOVERY_TIMEOUT,
        SYNCED_PEER_DISCOVERY_INTERVAL,
    )
    .await
}

async fn synced_peers_sorted_by_cumulative_diff_with_timeouts(
    peer_list: &PeerList,
    gossip_client: &GossipClient,
    trusted_peers_only: bool,
    discovery_timeout: Duration,
    retry_interval: Duration,
) -> ChainSyncResult<BTreeMap<U256, Vec<(IrysPeerId, PeerListItem, NodeInfo)>>> {
    let deadline = tokio::time::Instant::now() + discovery_timeout;
    let mut seen_candidate = false;

    loop {
        let peers = if trusted_peers_only {
            peer_list.online_trusted_peers()
        } else {
            peer_list.top_active_peers(None, None)
        };
        if peers.is_empty() {
            // Only retry when a candidate has *previously* been observed —
            // a transient hydrate failure (probe racing peer.stop() during a
            // rapid restart) momentarily flips is_online=false. Without this
            // gate the helper would burn its 15s deadline on every cold
            // startup without peers, exceeding the caller's
            // `peer_wait_timeout_millis` budget and undermining the
            // hybrid-peer-wait contract.
            if !seen_candidate {
                return Err(ChainSyncError::Network(
                    "No online peers available".to_string(),
                ));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ChainSyncError::Network(
                    "No online peers available".to_string(),
                ));
            }
            debug!(
                "Peer set went empty after a candidate was seen; retrying in {:?}",
                retry_interval
            );
            tokio::time::sleep(retry_interval).await;
            continue;
        }
        seen_candidate = true;

        let mut had_syncing_peers = false;
        let mut had_non_syncing_errors = false;

        let peers_and_diffs_futures = peers.into_iter().map(|(addr, peer)| {
            let gossip_client = gossip_client.clone();
            async move {
                match gossip_client.get_info(peer.address).await {
                    Ok(info) => {
                        if !info.is_syncing {
                            Ok((addr, peer, info))
                        } else {
                            Err(ChainSyncError::PeerSyncing(addr))
                        }
                    }
                    Err(err) => Err(ChainSyncError::Network(format!(
                        "Failed to fetch node info from peer {:?}: {}",
                        addr, err
                    ))),
                }
            }
        });

        let mut peers_and_diffs = BTreeMap::new();
        for res in futures::future::join_all(peers_and_diffs_futures).await {
            match res {
                Ok((addr, peer, info)) => {
                    peers_and_diffs
                        .entry(info.cumulative_difficulty)
                        .or_insert_with(Vec::new)
                        .push((addr, peer, info));
                }
                Err(ref err) => {
                    if matches!(err, ChainSyncError::PeerSyncing(_)) {
                        had_syncing_peers = true;
                        trace!("{}", err);
                    } else {
                        had_non_syncing_errors = true;
                        warn!("{}", err);
                    }
                }
            }
        }

        if !peers_and_diffs.is_empty() {
            return Ok(peers_and_diffs);
        }

        // Only retry when all failures were PeerSyncing (no network/other errors).
        // Mixed failures or pure non-syncing errors should fail immediately.
        let only_syncing = had_syncing_peers && !had_non_syncing_errors;
        if !only_syncing || tokio::time::Instant::now() >= deadline {
            if only_syncing {
                return Err(ChainSyncError::Network(
                    "All peers are still syncing after timeout".to_string(),
                ));
            }
            return Err(ChainSyncError::Network(
                "No peers available after fetching cumulative difficulties".to_string(),
            ));
        }

        debug!(
            "All peers are currently syncing, retrying in {:?}",
            retry_interval
        );
        tokio::time::sleep(retry_interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_network_service::spawn_peer_network_service_with_client;
    use crate::tests::util::FakeGossipServer;
    use futures::future::BoxFuture;
    use futures::{FutureExt as _, future};
    use irys_types::RethPeerInfo;
    use std::sync::Arc;

    fn noop_reth_peer_sender() -> Arc<dyn Fn(RethPeerInfo) -> BoxFuture<'static, ()> + Send + Sync>
    {
        Arc::new(|peer_info: RethPeerInfo| {
            let _ = peer_info;
            future::ready(()).boxed()
        })
    }
    use irys_types::BlockHash;

    /// Pins the CAS-guarded pause/restore for a *pre-sync enabled* window via the
    /// production `VdfSyncPause` helper: sync snapshots the enabled flag,
    /// disables mining, then restores the SNAPSHOT. A concurrent disable during
    /// the window is still overwritten on restore (the CAS sees the flag `false`
    /// and re-enables to the snapshot).
    #[test]
    fn sync_pause_restore_is_last_writer_wins() {
        use std::sync::atomic::AtomicBool;

        let mining = Arc::new(AtomicBool::new(true));
        let controller = VdfController::new(&mining);

        // Begin: snapshot (true) + disable for the sync window.
        let pause = VdfSyncPause::begin(controller.clone());
        assert!(!controller.is_enabled(), "begin() disables mining");

        // Concurrent stop_vdf() during sync — will be lost on restore.
        controller.stop();

        // Restore the pre-sync snapshot (sync end).
        pause.restore();
        assert!(
            controller.is_enabled(),
            "restore re-enables to the pre-sync snapshot (last-writer-wins)"
        );
    }

    /// The panic/abort path: dropping the guard WITHOUT calling `restore()`
    /// (a sync task that unwinds or is aborted) must still write the snapshot
    /// back, so mining can never be left stuck disabled.
    #[test]
    fn sync_pause_drop_without_restore_still_restores_snapshot() {
        use std::sync::atomic::AtomicBool;

        let mining = Arc::new(AtomicBool::new(true));
        let controller = VdfController::new(&mining);

        {
            let _pause = VdfSyncPause::begin(controller.clone());
            assert!(!controller.is_enabled(), "begin() disables mining");
            // Guard dropped here without restore() — the abort path.
        }

        assert!(
            controller.is_enabled(),
            "Drop alone must restore the pre-sync snapshot"
        );
    }

    /// The fix target: a concurrent enable during a *disabled* sync window must
    /// survive the restore. `begin` snapshots `false` and disables; an external
    /// `start_mining()` re-enables mid-sync; the CAS-guarded restore must leave
    /// the flag enabled instead of clobbering it back to the snapshot.
    #[test]
    fn sync_pause_restore_preserves_concurrent_enable_when_snapshot_disabled() {
        use std::sync::atomic::AtomicBool;

        let mining = Arc::new(AtomicBool::new(false));
        let controller = VdfController::new(&mining);

        // Begin: snapshot (false) + disable for the sync window.
        let pause = VdfSyncPause::begin(controller.clone());
        assert!(!controller.is_enabled(), "begin() disables mining");

        // Concurrent start_mining() during sync — must NOT be lost on restore.
        controller.start();

        // Restore (sync end): the CAS fails because the flag is now `true`, so
        // the concurrent enable survives instead of reverting to the snapshot.
        pause.restore();
        assert!(
            controller.is_enabled(),
            "concurrent enable during a disabled sync window survives the CAS-guarded restore"
        );
    }

    /// The invariant that matters: a task holding the guard can be aborted
    /// mid-await (e.g. runtime shutdown, or any future cancellation) and the
    /// flag must still be cleared. A plain store at the end of
    /// `handle_periodic_sync_check` would miss this path entirely and leave
    /// every later periodic check silently disabled.
    #[tokio::test]
    async fn periodic_check_guard_clears_flag_when_task_is_aborted() {
        let flag = Arc::new(AtomicBool::new(true));
        let started = Arc::new(AtomicBool::new(false));

        let flag_clone = Arc::clone(&flag);
        let started_clone = Arc::clone(&started);
        let handle = tokio::spawn(async move {
            let _guard = PeriodicCheckGuard(flag_clone);
            started_clone.store(true, Ordering::Release);
            std::future::pending::<()>().await;
        });

        // Make sure the guard has actually been constructed before aborting.
        // Bounded so a task that never runs fails the test instead of hanging.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("spawned task must reach the guard");

        handle.abort();
        let result = handle.await;
        assert!(result.unwrap_err().is_cancelled());
        assert!(
            !flag.load(Ordering::Acquire),
            "aborting the task must still clear the flag via Drop"
        );
    }

    /// The window the abort test cannot reach: a task dropped before its first
    /// poll. This is why the guard is built at the spawn site — a guard
    /// constructed in the future body never exists on this path, so the flag
    /// would stay set and disable every later periodic check.
    #[test]
    fn periodic_check_guard_clears_flag_when_task_is_dropped_before_first_poll() {
        let flag = Arc::new(AtomicBool::new(true));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("to build a test runtime");
        let guard = PeriodicCheckGuard(Arc::clone(&flag));
        runtime.handle().spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });

        // The runtime is never driven, so dropping it drops an unpolled future.
        drop(runtime);

        assert!(
            !flag.load(Ordering::Acquire),
            "dropping the task before its first poll must still clear the flag"
        );
    }

    /// The loop also exits by `?`, not just by `break`, so the flag is set from
    /// a guard rather than after the loop.
    #[test]
    fn shutdown_flag_is_set_on_every_exit_from_the_service_loop() {
        let flag = Arc::new(AtomicBool::new(false));

        let exit_by_error = || -> ChainSyncResult<()> {
            let _guard = ShutdownFlagGuard(Arc::clone(&flag));
            Err(ChainSyncError::Internal("loop bailed".into()))
        };
        assert!(exit_by_error().is_err());

        assert!(
            flag.load(Ordering::Acquire),
            "an early return must still mark the service as shutting down"
        );
    }

    /// A sync task that panics must hand the slot back. Releasing it by hand at
    /// the end of the task would skip this path, and a slot that is never
    /// released makes every later sync request a silent no-op.
    #[tokio::test]
    async fn sync_task_slot_is_released_when_the_task_panics() {
        let flag = Arc::new(AtomicBool::new(true));

        let guard = SyncTaskSlotGuard(Arc::clone(&flag));
        let handle = tokio::spawn(async move {
            let _guard = guard;
            panic!("sync task blew up");
        });
        assert!(handle.await.unwrap_err().is_panic());

        assert!(
            !flag.load(Ordering::Acquire),
            "a panicking sync task must still release the slot"
        );
    }

    /// A panic mid-sync must also clear the syncing flag. It gates later sync
    /// requests and disables gossip broadcast, so leaving it set stops the node
    /// from both catching up and broadcasting — releasing only the spawn slot
    /// would not be enough.
    #[tokio::test]
    async fn sync_state_is_finished_when_the_task_panics() {
        let sync_state = ChainSyncState::new(false, false);
        sync_state.set_is_syncing(true);
        assert!(!sync_state.is_gossip_broadcast_enabled());

        let guarded_state = sync_state.clone();
        let handle = tokio::spawn(async move {
            let _guard = SyncInProgressGuard::new(guarded_state);
            panic!("sync blew up mid-flight");
        });
        assert!(handle.await.unwrap_err().is_panic());

        assert!(
            !sync_state.is_syncing(),
            "a panicking sync task must clear the syncing flag"
        );
        assert!(
            sync_state.is_gossip_broadcast_enabled(),
            "clearing the flag must re-enable gossip broadcast"
        );
    }

    /// Once `sync_chain` returns, the flag belongs to its own success and error
    /// paths again — the guard must not clear a state a later sync just claimed.
    #[tokio::test]
    async fn disarmed_sync_guard_leaves_the_syncing_flag_alone() {
        let sync_state = ChainSyncState::new(false, false);
        sync_state.set_is_syncing(true);

        {
            let mut guard = SyncInProgressGuard::new(sync_state.clone());
            guard.disarm();
        }

        assert!(
            sync_state.is_syncing(),
            "a disarmed guard must leave the flag as it found it"
        );
    }

    mod catch_up_task {
        use super::*;
        use crate::tests::util::data_handler_stub;
        use crate::types::GossipResponse;
        use irys_database::DatabaseProviderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::v2::{GossipDataRequestV2, GossipDataV2};
        use irys_types::{
            Config, IrysAddress, IrysBlockHeader, IrysPeerId, NodeConfig, PeerAddress,
            PeerListItem, PeerNetworkSender, PeerScore,
        };
        use std::net::SocketAddr;
        use std::sync::{Arc, Mutex};

        #[tokio::test]
        async fn should_sync_and_change_status() -> eyre::Result<()> {
            let temp_dir = TempDirBuilder::new().with_tracing().build();
            let start_from = 10;
            let sync_state = ChainSyncState::new(true, false);

            let _cache_dir = TempDirBuilder::new().build();
            let db =
                irys_database::DatabaseProvider::for_testing(temp_dir.path(), _cache_dir.path())
                    .expect("test db setup");

            let block_requests = Arc::new(Mutex::new(vec![]));
            let block_requests_clone = block_requests.clone();
            let fake_gossip_server = FakeGossipServer::new();
            let sync_state_clone = sync_state.clone();
            fake_gossip_server.set_on_pull_data_request(move |data_request| {
                match data_request {
                    GossipDataRequestV2::ExecutionPayload(_) => GossipResponse::Accepted(None),
                    GossipDataRequestV2::BlockHeader(block_hash) => {
                        info!("Fake server pull data request: {block_hash:?}");
                        let mut block_requests = block_requests.lock().unwrap();
                        let requests_len = block_requests.len();
                        block_requests.push(block_hash);

                        // Simulating one false response so the block gets requested again
                        if requests_len == 0 {
                            GossipResponse::Accepted(None)
                        } else {
                            sync_state_clone.mark_processed(start_from + requests_len);
                            let random_signer = NodeConfig::testing().new_random_signer();
                            let mut mock_header = IrysBlockHeader::new_mock_header();
                            random_signer
                                .sign_block_header(&mut mock_header)
                                .expect("to sign mock header");
                            mock_header.block_hash = block_hash;
                            GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::new(
                                mock_header,
                            ))))
                        }
                    }
                    GossipDataRequestV2::Chunk(_) => GossipResponse::Accepted(None),
                    GossipDataRequestV2::BlockBody(_) => GossipResponse::Accepted(None),
                    GossipDataRequestV2::Transaction(_) => GossipResponse::Accepted(None),
                }
            });

            let calls = Arc::new(Mutex::new(vec![]));
            let block_index_requests = calls.clone();
            // The peer advertises the entry at height 11 that its next index
            // answer gives.
            let calls_for_info = calls.clone();
            fake_gossip_server.set_on_info_request(move || {
                let calls_len = calls_for_info.lock().unwrap().len();
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: 11,
                    block_index_hash: BlockHash::repeat_byte(if calls_len == 0 { 1 } else { 2 }),
                    ..NodeInfo::default()
                })
            });
            fake_gossip_server.set_on_block_index_request(move |query| {
                let mut calls_ref = calls.lock().unwrap();
                let calls_len = calls_ref.len();
                calls_ref.push(query);

                // Simulate a process needing to make two calls
                if calls_len == 0 {
                    GossipResponse::Accepted(vec![BlockIndexItem {
                        block_hash: BlockHash::repeat_byte(1),
                        num_ledgers: 0,
                        ledgers: vec![],
                    }])
                } else if calls_len == 1 {
                    GossipResponse::Accepted(vec![BlockIndexItem {
                        block_hash: BlockHash::repeat_byte(2),
                        num_ledgers: 0,
                        ledgers: vec![],
                    }])
                } else {
                    GossipResponse::Accepted(vec![])
                }
            });

            let fake_gossip_address = fake_gossip_server.spawn();
            let fake_peer_address = PeerAddress {
                gossip: fake_gossip_address,
                api: fake_gossip_address,
                execution: Default::default(),
            };

            let mut node_config = NodeConfig::testing();
            node_config.sync_mode = SyncMode::Full;
            node_config.trusted_peers = vec![fake_peer_address];
            node_config.genesis_peer_discovery_timeout_millis = 10;
            let config = Config::new_with_random_peer_id(node_config);

            let (sender, receiver) = PeerNetworkSender::new_with_receiver();

            let tokio_handle = tokio::runtime::Handle::current();
            let reth_peer_sender = noop_reth_peer_sender();

            let (_peer_network_handle, peer_list_guard) = spawn_peer_network_service_with_client(
                db.clone(),
                &config,
                reth_peer_sender,
                receiver,
                sender,
                tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
                tokio_handle,
            );

            let fake_mining_addr = IrysAddress::repeat_byte(2);
            peer_list_guard.add_or_update_peer(
                PeerListItem {
                    peer_id: IrysPeerId::from(fake_mining_addr),
                    mining_address: fake_mining_addr,
                    reputation_score: PeerScore::new(100),
                    response_time: 0,
                    address: fake_peer_address,
                    last_seen: 0,
                    is_online: true,
                    protocol_version: Default::default(),
                    ..Default::default()
                },
                true,
            );

            let data_handler =
                data_handler_stub(&config, &peer_list_guard, db.clone(), sync_state.clone());

            // Check that the sync status is syncing
            assert!(sync_state.is_syncing());

            sync_chain(
                sync_state.clone(),
                &peer_list_guard,
                10,
                &config,
                data_handler,
                &tokio::runtime::Handle::current(),
            )
            .await
            .expect("to finish catching up");

            // Two calls that got items. The peer advertises no entries above
            // height 11, so the sync ends with no third call.
            {
                let data_requests = block_index_requests.lock().unwrap();
                assert_eq!(data_requests.len(), 2);
                debug!("Data requests: {:?}", data_requests);
                assert_eq!(data_requests[0].height, 11);
                assert_eq!(data_requests[1].height, 11);
                assert_eq!(data_requests[0].limit, 50);
                assert_eq!(data_requests[1].limit, 50);
            }

            // Check that the sync status has changed to synced
            assert!(!sync_state.is_syncing());

            // Wait for all block requests to complete (with timeout)
            let start = std::time::Instant::now();
            let timeout = Duration::from_secs(5);
            while start.elapsed() < timeout {
                let len = block_requests_clone.lock().unwrap().len();
                if len >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            let block_requests = block_requests_clone.lock().unwrap();
            // The first block should have been requested at least twice (initial + retry)
            let first_block_request_count = block_requests
                .iter()
                .filter(|&block_hash| block_hash == &BlockHash::repeat_byte(1))
                .count();
            let requested_second_block = block_requests
                .iter()
                .find(|&block_hash| block_hash == &BlockHash::repeat_byte(2));
            assert!(
                first_block_request_count >= 2,
                "Expected first block to be requested at least twice (retry), but was requested {} times",
                first_block_request_count
            );
            assert!(requested_second_block.is_some());

            Ok(())
        }

        #[tokio::test]
        async fn should_sync_and_change_status_for_the_non_zero_genesis_with_offline_peers()
        -> eyre::Result<()> {
            let temp_dir = TempDirBuilder::new().with_tracing().build();
            let start_from = 10;
            let sync_state = ChainSyncState::new(true, false);

            let _cache_dir = TempDirBuilder::new().build();
            let db =
                irys_database::DatabaseProvider::for_testing(temp_dir.path(), _cache_dir.path())
                    .expect("test db setup");

            let mut node_config = NodeConfig::testing();
            node_config.node_mode = NodeMode::Genesis;
            node_config.trusted_peers = vec![];
            node_config.genesis_peer_discovery_timeout_millis = 10;
            let config = Config::new_with_random_peer_id(node_config);

            let (sender, receiver) = PeerNetworkSender::new_with_receiver();
            let runtime_handle = tokio::runtime::Handle::current();
            let reth_peer_sender = noop_reth_peer_sender();

            let (_peer_network_handle, peer_list) = spawn_peer_network_service_with_client(
                db.clone(),
                &config,
                reth_peer_sender,
                receiver,
                sender,
                tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
                runtime_handle,
            );

            let fake_peer_address = PeerAddress {
                gossip: SocketAddr::from(([127, 0, 0, 1], 1279)),
                api: SocketAddr::from(([127, 0, 0, 1], 1270)),
                execution: Default::default(),
            };

            let fake_mining_addr = IrysAddress::repeat_byte(2);
            peer_list.add_or_update_peer(
                PeerListItem {
                    peer_id: IrysPeerId::from(fake_mining_addr),
                    mining_address: fake_mining_addr,
                    reputation_score: PeerScore::new(100),
                    response_time: 0,
                    address: fake_peer_address,
                    last_seen: 0,
                    is_online: true,
                    protocol_version: Default::default(),
                    ..Default::default()
                },
                true,
            );

            let data_handler = data_handler_stub(&config, &peer_list, db, sync_state.clone());

            // Check that the sync status is syncing
            assert!(sync_state.is_syncing());

            sync_chain(
                sync_state.clone(),
                &peer_list,
                start_from,
                &config,
                data_handler,
                &tokio::runtime::Handle::current(),
            )
            .await
            .expect("to finish catching up");

            // Check that the sync status has changed to synced
            assert!(!sync_state.is_syncing());

            Ok(())
        }
    }

    mod post_sync_unique_highest_blocks {
        use super::*;
        use crate::tests::util::FakeGossipServer;
        use crate::tests::util::data_handler_stub;
        use crate::types::GossipResponse;
        use eyre::Result as EyreResult;
        use irys_database::DatabaseProviderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::v2::{GossipDataRequestV2, GossipDataV2};
        use irys_types::{
            Config, IrysAddress, NodeConfig, NodeInfo, PeerAddress, PeerListItem,
            PeerNetworkSender, PeerScore, SyncMode,
        };
        use std::net::SocketAddr;
        use std::sync::{Arc, Mutex};

        #[tokio::test]
        async fn should_retry_next_peer_for_same_hash_and_succeed() -> EyreResult<()> {
            let sync_state = ChainSyncState::new(true, false);
            let temp_block_hash = BlockHash::repeat_byte(9);

            // Fake servers: first returns None for block, second returns a block
            let server1 = FakeGossipServer::new();
            let server2 = FakeGossipServer::new();

            let s1_calls = Arc::new(Mutex::new(0_usize));
            let s2_calls = Arc::new(Mutex::new(0_usize));
            let s1_calls_clone = s1_calls.clone();
            server1.set_on_pull_data_request(move |req| match req {
                GossipDataRequestV2::BlockHeader(_hash) => {
                    let mut c = s1_calls_clone.lock().unwrap();
                    *c += 1;
                    GossipResponse::Accepted(None)
                }
                _ => GossipResponse::Accepted(None),
            });

            let s2_calls_clone = s2_calls.clone();
            server2.set_on_pull_data_request(move |req| match req {
                GossipDataRequestV2::BlockHeader(hash) => {
                    let mut c = s2_calls_clone.lock().unwrap();
                    *c += 1;
                    let mut header = irys_testing_utils::new_mock_signed_header();
                    header.block_hash = hash;
                    GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::new(header))))
                }
                _ => GossipResponse::Accepted(None),
            });

            // Set info handler to return the same hash
            server1.set_on_info_request(move || {
                let info = NodeInfo {
                    block_hash: temp_block_hash,
                    ..NodeInfo::default()
                };
                GossipResponse::Accepted(info)
            });
            server2.set_on_info_request(move || {
                let info = NodeInfo {
                    block_hash: temp_block_hash,
                    ..NodeInfo::default()
                };
                GossipResponse::Accepted(info)
            });

            let addr1 = server1.spawn();
            let addr2 = server2.spawn();

            // Config and services
            let mut node_config = NodeConfig::testing();
            node_config.sync_mode = SyncMode::Full;
            let config = Config::new_with_random_peer_id(node_config);

            let retry_timeout = config.node_config.sync.retry_block_request_timeout_secs;

            let (sender, receiver) = PeerNetworkSender::new_with_receiver();
            let temp_dir = TempDirBuilder::new().with_tracing().build();
            let _cache_dir = TempDirBuilder::new().build();
            let db =
                irys_database::DatabaseProvider::for_testing(temp_dir.path(), _cache_dir.path())
                    .expect("test db setup");

            let runtime_handle = tokio::runtime::Handle::current();
            let reth_peer_sender = noop_reth_peer_sender();

            let (_peer_network_handle, peer_list_guard) = spawn_peer_network_service_with_client(
                db.clone(),
                &config,
                reth_peer_sender,
                receiver,
                sender,
                tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
                runtime_handle,
            );

            // Add two peers reporting the same highest hash
            let addr_a = IrysAddress::repeat_byte(0xA0);
            let addr_b = IrysAddress::repeat_byte(0xB0);
            let peer1 = PeerListItem {
                peer_id: IrysPeerId::from(addr_a),
                mining_address: addr_a,
                reputation_score: PeerScore::new(100),
                response_time: 0,
                address: PeerAddress {
                    gossip: addr1,
                    api: addr1,
                    execution: Default::default(),
                },
                last_seen: 0,
                is_online: true,
                protocol_version: Default::default(),
                ..Default::default()
            };
            let peer2 = PeerListItem {
                peer_id: IrysPeerId::from(addr_b),
                mining_address: addr_b,
                reputation_score: PeerScore::new(99),
                response_time: 0,
                address: PeerAddress {
                    gossip: addr2,
                    api: addr2,
                    execution: Default::default(),
                },
                last_seen: 0,
                is_online: true,
                protocol_version: Default::default(),
                ..Default::default()
            };

            peer_list_guard.add_or_update_peer(peer1, true);
            peer_list_guard.add_or_update_peer(peer2, true);

            // Build data handler
            let db = db.clone();
            let data_handler = data_handler_stub(&config, &peer_list_guard, db, sync_state.clone());

            // Execute helper
            pull_unique_highest_blocks::<_, _>(
                &peer_list_guard,
                &data_handler.gossip_client,
                data_handler.clone(),
                false,
                retry_timeout,
            )
            .await?;

            // Validate retries occurred: first peer attempted, second peer attempted and succeeded
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                *s1_calls.lock().unwrap() >= 1,
                "expected the first peer to be attempted"
            );
            assert!(
                *s2_calls.lock().unwrap() >= 1,
                "expected retry to second peer"
            );
            Ok(())
        }

        #[tokio::test]
        async fn should_try_all_peers_when_all_fail() -> EyreResult<()> {
            let sync_state = ChainSyncState::new(true, false);
            let temp_block_hash = BlockHash::repeat_byte(7);

            let server1 = FakeGossipServer::new();
            let server2 = FakeGossipServer::new();
            let s1_calls = Arc::new(Mutex::new(0_usize));
            let s2_calls = Arc::new(Mutex::new(0_usize));
            let s1_calls_clone = s1_calls.clone();
            server1.set_on_pull_data_request(move |req| match req {
                GossipDataRequestV2::BlockHeader(_hash) => {
                    *s1_calls_clone.lock().unwrap() += 1;
                    GossipResponse::Accepted(None)
                }
                _ => GossipResponse::Accepted(None),
            });
            let s2_calls_clone = s2_calls.clone();
            server2.set_on_pull_data_request(move |req| match req {
                GossipDataRequestV2::BlockHeader(_hash) => {
                    *s2_calls_clone.lock().unwrap() += 1;
                    GossipResponse::Accepted(None)
                }
                _ => GossipResponse::Accepted(None),
            });

            server1.set_on_info_request(move || {
                let info = NodeInfo {
                    block_hash: temp_block_hash,
                    ..NodeInfo::default()
                };
                GossipResponse::Accepted(info)
            });
            server2.set_on_info_request(move || {
                let info = NodeInfo {
                    block_hash: temp_block_hash,
                    ..NodeInfo::default()
                };
                GossipResponse::Accepted(info)
            });

            let addr1: SocketAddr = server1.spawn();
            let addr2: SocketAddr = server2.spawn();

            let mut node_config = NodeConfig::testing();
            node_config.sync_mode = SyncMode::Full;
            let config = Config::new_with_random_peer_id(node_config);
            let retry_timeout = config.node_config.sync.retry_block_request_timeout_secs;

            let (sender, receiver) = PeerNetworkSender::new_with_receiver();
            let temp_dir = TempDirBuilder::new().with_tracing().build();
            let _cache_dir = TempDirBuilder::new().build();
            let db =
                irys_database::DatabaseProvider::for_testing(temp_dir.path(), _cache_dir.path())
                    .expect("test db setup");

            let runtime_handle = tokio::runtime::Handle::current();
            let reth_peer_sender = noop_reth_peer_sender();

            let (_peer_network_handle, peer_list_guard) = spawn_peer_network_service_with_client(
                db.clone(),
                &config,
                reth_peer_sender,
                receiver,
                sender,
                tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
                runtime_handle,
            );

            let addr_a = IrysAddress::repeat_byte(0xA1);
            let addr_b = IrysAddress::repeat_byte(0xB1);
            let peer1 = PeerListItem {
                peer_id: IrysPeerId::from(addr_a),
                mining_address: addr_a,
                reputation_score: PeerScore::new(100),
                response_time: 0,
                address: PeerAddress {
                    gossip: addr1,
                    api: addr1,
                    execution: Default::default(),
                },
                last_seen: 0,
                is_online: true,
                protocol_version: Default::default(),
                ..Default::default()
            };
            let peer2 = PeerListItem {
                peer_id: IrysPeerId::from(addr_b),
                mining_address: addr_b,
                reputation_score: PeerScore::new(99),
                response_time: 0,
                address: PeerAddress {
                    gossip: addr2,
                    api: addr2,
                    execution: Default::default(),
                },
                last_seen: 0,
                is_online: true,
                protocol_version: Default::default(),
                ..Default::default()
            };
            peer_list_guard.add_or_update_peer(peer1, true);
            peer_list_guard.add_or_update_peer(peer2, true);

            let db = db.clone();
            let data_handler = data_handler_stub(&config, &peer_list_guard, db, sync_state.clone());

            pull_unique_highest_blocks::<_, _>(
                &peer_list_guard,
                &data_handler.gossip_client,
                data_handler.clone(),
                false,
                retry_timeout,
            )
            .await?;

            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                *s1_calls.lock().unwrap() >= 1 && *s2_calls.lock().unwrap() >= 1,
                "expected both peers to be attempted"
            );
            Ok(())
        }
    }

    mod synced_peers_sorted_by_cumulative_diff_tests {
        use super::*;
        use crate::tests::util::FakeGossipServer;
        use crate::types::GossipResponse;
        use irys_types::{
            IrysAddress, IrysPeerId, NodeInfo, PeerAddress, PeerListItem, PeerScore, U256,
        };
        use irys_utils::circuit_breaker::CircuitBreakerConfig;
        use std::net::SocketAddr;

        fn make_peer(byte: u8, addr: SocketAddr) -> PeerListItem {
            let mining_address = IrysAddress::repeat_byte(byte);
            PeerListItem {
                peer_id: IrysPeerId::from(mining_address),
                mining_address,
                reputation_score: PeerScore::new(100),
                response_time: 0,
                address: PeerAddress {
                    gossip: addr,
                    api: addr,
                    execution: Default::default(),
                },
                last_seen: 0,
                is_online: true,
                protocol_version: Default::default(),
                ..Default::default()
            }
        }

        fn setup() -> (PeerList, GossipClient) {
            let peer_list = PeerList::test_mock().expect("test_mock peer list");
            let gossip_client = GossipClient::with_circuit_breaker_config(
                Duration::from_secs(5),
                IrysAddress::repeat_byte(0xFF),
                IrysPeerId::from([0xAA_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                CircuitBreakerConfig::testing(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            );
            (peer_list, gossip_client)
        }

        /// Two servers: one syncing, one not. The non-syncing peer
        /// should appear in the returned BTreeMap.
        #[tokio::test]
        async fn success_non_syncing_peer() {
            let (peer_list, gossip_client) = setup();

            let server_syncing = FakeGossipServer::new();
            server_syncing.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    is_syncing: true,
                    cumulative_difficulty: U256::from(10),
                    ..NodeInfo::default()
                })
            });

            let server_ok = FakeGossipServer::new();
            server_ok.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    is_syncing: false,
                    cumulative_difficulty: U256::from(42),
                    ..NodeInfo::default()
                })
            });

            let addr_syncing = server_syncing.spawn();
            let addr_ok = server_ok.spawn();

            let peer_syncing = make_peer(0x01, addr_syncing);
            let peer_ok = make_peer(0x02, addr_ok);
            let expected_peer_id = peer_ok.peer_id;

            peer_list.add_or_update_peer(peer_syncing, true);
            peer_list.add_or_update_peer(peer_ok, true);

            let result = synced_peers_sorted_by_cumulative_diff_with_timeouts(
                &peer_list,
                &gossip_client,
                false,
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await;

            let map = result.expect("expected Ok(BTreeMap)");
            assert_eq!(map.len(), 1, "expected exactly one difficulty bucket");
            let (difficulty, peers) = map.into_iter().next().unwrap();
            assert_eq!(difficulty, U256::from(42));
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].0, expected_peer_id);
        }

        /// Both peers report is_syncing = true. The function should
        /// retry until SYNCED_PEER_DISCOVERY_TIMEOUT, then return
        /// the "still syncing after timeout" error.
        #[tokio::test]
        async fn all_peers_syncing_timeout() {
            let (peer_list, gossip_client) = setup();

            let server1 = FakeGossipServer::new();
            server1.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    is_syncing: true,
                    cumulative_difficulty: U256::from(5),
                    ..NodeInfo::default()
                })
            });
            let server2 = FakeGossipServer::new();
            server2.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    is_syncing: true,
                    cumulative_difficulty: U256::from(8),
                    ..NodeInfo::default()
                })
            });

            let addr1 = server1.spawn();
            let addr2 = server2.spawn();

            peer_list.add_or_update_peer(make_peer(0x10, addr1), true);
            peer_list.add_or_update_peer(make_peer(0x11, addr2), true);

            let result = synced_peers_sorted_by_cumulative_diff_with_timeouts(
                &peer_list,
                &gossip_client,
                false,
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await;

            let err = result.expect_err("expected error when all peers are syncing");
            let msg = format!("{err}");
            assert!(
                msg.contains("All peers are still syncing after timeout"),
                "unexpected error message: {msg}"
            );
            assert!(
                matches!(err, ChainSyncError::Network(_)),
                "expected ChainSyncError::Network, got: {err:?}"
            );
        }

        /// One peer returns is_syncing = true, the other causes a
        /// network error (via Rejected response). The function
        /// should fail immediately (no retry).
        #[tokio::test]
        async fn mixed_failures_immediate_error() {
            let (peer_list, gossip_client) = setup();

            let server_syncing = FakeGossipServer::new();
            server_syncing.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    is_syncing: true,
                    cumulative_difficulty: U256::from(1),
                    ..NodeInfo::default()
                })
            });

            let server_error = FakeGossipServer::new();
            server_error.set_on_info_request(|| {
                GossipResponse::Rejected(crate::types::RejectionReason::GossipDisabled)
            });

            let addr_syncing = server_syncing.spawn();
            let addr_error = server_error.spawn();

            peer_list.add_or_update_peer(make_peer(0x20, addr_syncing), true);
            peer_list.add_or_update_peer(make_peer(0x21, addr_error), true);

            let result = synced_peers_sorted_by_cumulative_diff_with_timeouts(
                &peer_list,
                &gossip_client,
                false,
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await;

            let err = result.expect_err("expected error when mixed syncing + network failures");
            let msg = format!("{err}");
            assert!(
                msg.contains("No peers available after fetching cumulative difficulties"),
                "unexpected error message: {msg}"
            );
            assert!(
                matches!(err, ChainSyncError::Network(_)),
                "expected ChainSyncError::Network, got: {err:?}"
            );
        }
    }

    mod get_block_index_tests {
        use super::behind_trusted_peers_tests::{gossip_client, peer_list_with_trusted};
        use super::*;
        use crate::tests::util::{FakeGossipServer, peer_list_item};
        use crate::types::GossipResponse;
        use irys_database::DatabaseProvider;
        use irys_database::DatabaseProviderTestExt as _;
        use irys_domain::BlockIndex;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{NodeConfig, PeerListItem};
        use std::sync::atomic::AtomicUsize;

        /// The first height that the sync needs. Our index has the main chain
        /// entries `0..START`.
        const START: usize = 5;
        const LIMIT: usize = 10;
        const RETRIES: usize = 5;
        const MAIN_CHAIN: u8 = 0x01;
        const OTHER_CHAIN: u8 = 0x02;

        fn entry_hash(chain: u8, height: u64) -> BlockHash {
            let mut hash = BlockHash::from_low_u64_be(height);
            hash.0[0] = chain;
            hash
        }

        /// The entries `first..=last` of `chain`.
        fn entries(chain: u8, first: u64, last: u64) -> Vec<BlockIndexItem> {
            (first..=last)
                .map(|height| BlockIndexItem {
                    block_hash: entry_hash(chain, height),
                    ..BlockIndexItem::default()
                })
                .collect()
        }

        fn local_index(dir: &std::path::Path) -> BlockIndexReadGuard {
            let db = DatabaseProvider::for_testing(dir, &dir.join("cache")).expect("open test db");
            let index = BlockIndexReadGuard::new(BlockIndex::new_for_testing(db));
            for (height, item) in entries(MAIN_CHAIN, 0, START as u64 - 1)
                .into_iter()
                .enumerate()
            {
                index
                    .read()
                    .push_item(&item, height as u64)
                    .expect("push index item");
            }
            index
        }

        /// The entries of `chain` that an index with the last entry at
        /// `last_height` returns for `query`.
        fn chain_answer(
            chain: u8,
            last_height: u64,
        ) -> impl Fn(&BlockIndexQuery) -> Vec<BlockIndexItem> + Send + Sync + 'static {
            move |query| {
                let first = query.height as u64;
                let last = last_height.min(first + query.limit as u64 - 1);
                if first > last {
                    Vec::new()
                } else {
                    entries(chain, first, last)
                }
            }
        }

        /// A source that advertises `cumulative_difficulty`, `index_height` and
        /// `index_hash`, and answers each index request with `answer`. The
        /// counter records the index requests that the source gets.
        fn index_source(
            peer_byte: u8,
            cumulative_difficulty: u64,
            index_height: u64,
            index_hash: BlockHash,
            answer: impl Fn(&BlockIndexQuery) -> Vec<BlockIndexItem> + Send + Sync + 'static,
        ) -> (PeerListItem, Arc<AtomicUsize>) {
            let server = FakeGossipServer::new();
            server.set_on_info_request(move || {
                GossipResponse::Accepted(NodeInfo {
                    cumulative_difficulty: U256::from(cumulative_difficulty),
                    block_index_height: index_height,
                    block_index_hash: index_hash,
                    ..NodeInfo::default()
                })
            });
            let index_requests = Arc::new(AtomicUsize::new(0));
            let index_requests_in_server = index_requests.clone();
            server.set_on_block_index_request(move |query| {
                index_requests_in_server.fetch_add(1, Ordering::SeqCst);
                GossipResponse::Accepted(answer(&query))
            });
            let peer = peer_list_item(peer_byte, server.spawn(), true, 100);
            (peer, index_requests)
        }

        /// A source with the main chain up to `index_height`, whose answers
        /// agree with its claims.
        fn consistent_source(
            peer_byte: u8,
            cumulative_difficulty: u64,
            index_height: u64,
        ) -> (PeerListItem, Arc<AtomicUsize>) {
            index_source(
                peer_byte,
                cumulative_difficulty,
                index_height,
                entry_hash(MAIN_CHAIN, index_height),
                chain_answer(MAIN_CHAIN, index_height),
            )
        }

        /// A source with another chain up to `START + 8`, whose answers agree
        /// with its claims but do not start with our entry.
        fn source_on_other_chain(peer_byte: u8) -> (PeerListItem, Arc<AtomicUsize>) {
            index_source(
                peer_byte,
                1,
                START as u64 + 8,
                entry_hash(OTHER_CHAIN, START as u64 + 8),
                chain_answer(OTHER_CHAIN, START as u64 + 8),
            )
        }

        fn trusted_peer_list(peers: Vec<PeerListItem>) -> PeerList {
            let trusted = peers.iter().map(|peer| peer.address).collect();
            peer_list_with_trusted(peers, trusted).1
        }

        fn score(peer_list: &PeerList, peer: &PeerListItem) -> u16 {
            peer_list
                .peer_by_id(&peer.peer_id)
                .expect("peer in the list")
                .reputation_score
                .get()
        }

        async fn fetch(
            peer_list: &PeerList,
            index: &BlockIndexReadGuard,
            peer_count: usize,
            trusted_only: bool,
        ) -> ChainSyncResult<Vec<BlockIndexItem>> {
            get_block_index(
                peer_list,
                &gossip_client(),
                index,
                START,
                LIMIT,
                peer_count,
                RETRIES,
                trusted_only,
            )
            .await
        }

        #[tokio::test]
        async fn sources_in_a_group_are_asked_at_the_same_time_and_the_longest_valid_answer_wins() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            // Ranked first: it has entries up to START + 2.
            let (first, first_requests) = consistent_source(0x11, 1, START as u64 + 2);
            // Ranked second: it advertises START + 1, but its index grew to
            // START + 6 before the index request.
            let (second, second_requests) = index_source(
                0x12,
                1,
                START as u64 + 1,
                entry_hash(MAIN_CHAIN, START as u64 + 1),
                chain_answer(MAIN_CHAIN, START as u64 + 6),
            );
            // It advertises no entries after our tip, so it is not asked.
            let (third, third_requests) = consistent_source(0x13, 1, START as u64 - 1);
            let peer_list = trusted_peer_list(vec![first, second, third]);

            let fetched = fetch(&peer_list, &index, 3, true)
                .await
                .expect("block index");

            assert_eq!(fetched, entries(MAIN_CHAIN, START as u64, START as u64 + 6));
            for requests in [first_requests, second_requests] {
                assert_eq!(requests.load(Ordering::SeqCst), 1);
            }
            assert_eq!(third_requests.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn no_source_advertises_entries_gives_an_empty_index_with_no_request() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let (first, first_requests) = consistent_source(0x11, 1, START as u64 - 1);
            let (second, second_requests) = consistent_source(0x12, 1, START as u64 - 1);
            let peer_list = trusted_peer_list(vec![first, second]);

            let fetched = fetch(&peer_list, &index, 2, true)
                .await
                .expect("block index");

            assert!(fetched.is_empty());
            assert_eq!(first_requests.load(Ordering::SeqCst), 0);
            assert_eq!(second_requests.load(Ordering::SeqCst), 0);
        }

        /// A source that advertises the main chain up to `START + 2` and
        /// fails its first `failures` index requests. The counter records the
        /// index requests that the source gets.
        fn source_that_fails_first(
            peer_byte: u8,
            failures: usize,
        ) -> (PeerListItem, Arc<AtomicUsize>) {
            let index_height = START as u64 + 2;
            let server = FakeGossipServer::new();
            server.set_on_info_request(move || {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: index_height,
                    block_index_hash: entry_hash(MAIN_CHAIN, index_height),
                    ..NodeInfo::default()
                })
            });
            let index_requests = Arc::new(AtomicUsize::new(0));
            let index_requests_in_server = index_requests.clone();
            let answer = chain_answer(MAIN_CHAIN, index_height);
            server.set_on_block_index_request(move |query| {
                if index_requests_in_server.fetch_add(1, Ordering::SeqCst) < failures {
                    GossipResponse::Rejected(crate::types::RejectionReason::GossipDisabled)
                } else {
                    GossipResponse::Accepted(answer(&query))
                }
            });
            let peer = peer_list_item(peer_byte, server.spawn(), true, 100);
            (peer, index_requests)
        }

        #[tokio::test]
        async fn failed_source_with_entries_is_asked_again_and_a_source_behind_is_not_asked() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let (first, first_requests) = source_that_fails_first(0x11, 1);
            let (second, second_requests) = consistent_source(0x12, 1, START as u64 - 1);
            let peer_list = trusted_peer_list(vec![first, second]);

            let fetched = fetch(&peer_list, &index, 1, true)
                .await
                .expect("block index");

            assert_eq!(fetched, entries(MAIN_CHAIN, START as u64, START as u64 + 2));
            assert_eq!(first_requests.load(Ordering::SeqCst), 2);
            assert_eq!(second_requests.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn failed_source_with_entries_gives_a_network_error_not_an_empty_index() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let (first, first_requests) = source_that_fails_first(0x11, usize::MAX);
            let (second, second_requests) = consistent_source(0x12, 1, START as u64 - 1);
            let peer_list = trusted_peer_list(vec![first, second]);

            let error = fetch(&peer_list, &index, 1, true)
                .await
                .expect_err("no valid answer");

            assert!(
                matches!(error, ChainSyncError::Network(_)),
                "got: {error:?}"
            );
            assert_eq!(first_requests.load(Ordering::SeqCst), RETRIES);
            assert_eq!(second_requests.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn sources_that_contradict_their_claims_give_an_empty_index_when_no_other_source_has_entries()
         {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            // It advertises entries but answers empty.
            let (first, first_requests) = index_source(
                0x11,
                1,
                START as u64 + 8,
                entry_hash(MAIN_CHAIN, START as u64 + 8),
                |_: &BlockIndexQuery| Vec::new(),
            );
            let (second, second_requests) = consistent_source(0x12, 1, START as u64 - 1);
            let peer_list = trusted_peer_list(vec![first.clone(), second]);

            let fetched = fetch(&peer_list, &index, 1, true)
                .await
                .expect("block index");

            assert!(fetched.is_empty());
            assert_eq!(first_requests.load(Ordering::SeqCst), 1);
            assert!(score(&peer_list, &first) < 100);
            assert_eq!(second_requests.load(Ordering::SeqCst), 0);
        }

        #[rstest::rstest]
        #[case::trusted_mode(true)]
        #[case::full_mode(false)]
        #[tokio::test]
        async fn sources_are_ranked_by_advertised_index_height(#[case] trusted_only: bool) {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            // The higher cumulative difficulty, but the lower index height.
            let (first, first_requests) = consistent_source(0x11, 100, START as u64 + 1);
            let (second, _) = consistent_source(0x12, 1, START as u64 + 20);
            let peers = vec![first, second];
            let peer_list = if trusted_only {
                trusted_peer_list(peers)
            } else {
                peer_list_with_trusted(peers, vec![]).1
            };

            let fetched = fetch(&peer_list, &index, 1, trusted_only)
                .await
                .expect("block index");

            assert_eq!(
                fetched,
                entries(MAIN_CHAIN, START as u64, START as u64 + LIMIT as u64 - 1)
            );
            assert_eq!(first_requests.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn block_index_peer_count_from_the_config_sets_the_group_size() {
            let mut node_config = NodeConfig::testing();
            node_config.sync.block_index_peer_count = 2;
            let params = SyncParams::from_config(&Config::new_with_random_peer_id(node_config));
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let sources: Vec<_> = (0x11..=0x13)
                .map(|peer_byte| consistent_source(peer_byte, 1, START as u64 + 2))
                .collect();
            let peer_list =
                trusted_peer_list(sources.iter().map(|(peer, _)| peer.clone()).collect());

            fetch(&peer_list, &index, params.block_index_peer_count, true)
                .await
                .expect("block index");

            let requests: usize = sources
                .iter()
                .map(|(_, requests)| requests.load(Ordering::SeqCst))
                .sum();
            assert_eq!(requests, 2);
        }

        /// Each case is a source ranked first whose answer contradicts its own
        /// claims. The fetch takes the answer of the next source, and the
        /// score of the first source goes down.
        #[rstest::rstest]
        #[case::other_hash_at_the_advertised_height(index_source(
            0x11,
            1,
            START as u64 + 8,
            entry_hash(OTHER_CHAIN, START as u64 + 8),
            chain_answer(MAIN_CHAIN, START as u64 + 8),
        ))]
        #[case::empty_while_it_advertises_entries(index_source(
            0x11,
            1,
            START as u64 + 8,
            entry_hash(MAIN_CHAIN, START as u64 + 8),
            |_: &BlockIndexQuery| Vec::new(),
        ))]
        #[case::shorter_than_the_advertised_height(index_source(
            0x11,
            1,
            START as u64 + 8,
            entry_hash(MAIN_CHAIN, START as u64 + 8),
            chain_answer(MAIN_CHAIN, START as u64 + 6),
        ))]
        #[case::longer_than_the_limit(index_source(
            0x11,
            1,
            START as u64 + 8,
            entry_hash(MAIN_CHAIN, START as u64 + 8),
            |query: &BlockIndexQuery| {
                entries(
                    MAIN_CHAIN,
                    query.height as u64,
                    (query.height + query.limit) as u64,
                )
            },
        ))]
        #[tokio::test]
        async fn answer_that_breaks_a_rule_is_rejected_and_lowers_the_score(
            #[case] first: (PeerListItem, Arc<AtomicUsize>),
        ) {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let (first, _) = first;
            let (second, _) = consistent_source(0x12, 1, START as u64 + 2);
            let peer_list = trusted_peer_list(vec![first.clone(), second.clone()]);

            let fetched = fetch(&peer_list, &index, 1, true)
                .await
                .expect("block index");

            assert_eq!(fetched, entries(MAIN_CHAIN, START as u64, START as u64 + 2));
            assert!(score(&peer_list, &first) < 100);
            assert_eq!(score(&peer_list, &second), 100);
        }

        /// An answer that does not start with our entry is rejected, but our
        /// own index can be the cause, so the score does not change.
        #[tokio::test]
        async fn answer_that_does_not_connect_to_our_index_does_not_lower_the_score() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let (first, first_requests) = source_on_other_chain(0x11);
            let (second, _) = consistent_source(0x12, 1, START as u64 + 2);
            let peer_list = trusted_peer_list(vec![first.clone(), second]);

            let fetched = fetch(&peer_list, &index, 1, true)
                .await
                .expect("block index");

            assert_eq!(fetched, entries(MAIN_CHAIN, START as u64, START as u64 + 2));
            assert_eq!(first_requests.load(Ordering::SeqCst), 1);
            assert_eq!(score(&peer_list, &first), 100);
        }

        /// No source is asked again after a rejection, and no score changes.
        #[tokio::test]
        async fn every_answer_that_does_not_connect_gives_a_local_index_error() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let sources = [source_on_other_chain(0x11), source_on_other_chain(0x12)];
            let peer_list =
                trusted_peer_list(sources.iter().map(|(peer, _)| peer.clone()).collect());

            let error = fetch(&peer_list, &index, 1, true)
                .await
                .expect_err("no valid answer");

            assert!(
                matches!(error, ChainSyncError::LocalIndexMismatch(_)),
                "got: {error:?}"
            );
            for (peer, requests) in &sources {
                assert_eq!(requests.load(Ordering::SeqCst), 1);
                assert_eq!(score(&peer_list, peer), 100);
            }
        }

        /// An answer that contradicts its own claims is a fault of that peer,
        /// so the error is not a local index error.
        #[tokio::test]
        async fn answer_that_contradicts_its_claims_gives_a_network_error() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let (first, _) = source_on_other_chain(0x11);
            // It advertises entries but answers empty.
            let (second, _) = index_source(
                0x12,
                1,
                START as u64 + 8,
                entry_hash(MAIN_CHAIN, START as u64 + 8),
                |_: &BlockIndexQuery| Vec::new(),
            );
            let peer_list = trusted_peer_list(vec![first, second]);

            let error = fetch(&peer_list, &index, 2, true)
                .await
                .expect_err("no valid answer");

            assert!(
                matches!(error, ChainSyncError::Network(_)),
                "got: {error:?}"
            );
        }

        /// With a batch at the server maximum, the anchored query asks for
        /// the anchor entry and one new entry fewer, not more than the
        /// server accepts.
        #[tokio::test]
        async fn anchored_query_does_not_exceed_the_server_maximum() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let index_height = START as u64 + 2 * MAX_BLOCK_INDEX_QUERY_LIMIT as u64;
            let server = FakeGossipServer::new();
            server.set_on_info_request(move || {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: index_height,
                    block_index_hash: entry_hash(MAIN_CHAIN, index_height),
                    ..NodeInfo::default()
                })
            });
            // The server rejects a limit above its maximum.
            let answer = chain_answer(MAIN_CHAIN, index_height);
            server.set_on_block_index_request(move |query| {
                if query.limit > MAX_BLOCK_INDEX_QUERY_LIMIT {
                    GossipResponse::Rejected(crate::types::RejectionReason::InvalidData)
                } else {
                    GossipResponse::Accepted(answer(&query))
                }
            });
            let peer_list =
                trusted_peer_list(vec![peer_list_item(0x11, server.spawn(), true, 100)]);

            let fetched = get_block_index(
                &peer_list,
                &gossip_client(),
                &index,
                START,
                MAX_BLOCK_INDEX_QUERY_LIMIT,
                1,
                RETRIES,
                true,
            )
            .await
            .expect("block index");

            assert_eq!(
                fetched,
                entries(
                    MAIN_CHAIN,
                    START as u64,
                    (START + MAX_BLOCK_INDEX_QUERY_LIMIT - 2) as u64
                )
            );
        }

        /// A batch size of 0 asks for the default page size explicitly, so a
        /// short answer breaks the length rule.
        #[rstest::rstest]
        #[case::full_page(DEFAULT_BLOCK_INDEX_QUERY_LIMIT + 1, DEFAULT_BLOCK_INDEX_QUERY_LIMIT)]
        // The only source breaks its claims, so there is nothing to fetch.
        #[case::short_page(DEFAULT_BLOCK_INDEX_QUERY_LIMIT, 0)]
        #[tokio::test]
        async fn zero_batch_size_asks_for_the_default_page(
            #[case] answer_length: usize,
            #[case] fetched_length: usize,
        ) {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            let index_height = START as u64 + 2 * DEFAULT_BLOCK_INDEX_QUERY_LIMIT as u64;
            let server = FakeGossipServer::new();
            server.set_on_info_request(move || {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: index_height,
                    block_index_hash: entry_hash(MAIN_CHAIN, index_height),
                    ..NodeInfo::default()
                })
            });
            let sent_limit = Arc::new(AtomicUsize::new(0));
            let sent_limit_in_server = Arc::clone(&sent_limit);
            server.set_on_block_index_request(move |query| {
                sent_limit_in_server.store(query.limit, std::sync::atomic::Ordering::SeqCst);
                let first = query.height as u64;
                GossipResponse::Accepted(entries(
                    MAIN_CHAIN,
                    first,
                    first + answer_length as u64 - 1,
                ))
            });
            let peer_list =
                trusted_peer_list(vec![peer_list_item(0x11, server.spawn(), true, 100)]);

            let fetched = get_block_index(
                &peer_list,
                &gossip_client(),
                &index,
                START,
                0,
                1,
                RETRIES,
                true,
            )
            .await;

            // The anchored query asks for the anchor entry and a full page.
            assert_eq!(
                sent_limit.load(std::sync::atomic::Ordering::SeqCst),
                DEFAULT_BLOCK_INDEX_QUERY_LIMIT + 1
            );
            let fetched = fetched.expect("block index");
            assert_eq!(
                fetched,
                entries(
                    MAIN_CHAIN,
                    START as u64,
                    (START + fetched_length) as u64 - 1
                )
            );
        }

        #[tokio::test]
        async fn rejected_source_is_not_asked_again_in_the_same_fetch() {
            let dir = TempDirBuilder::new().build();
            let index = local_index(dir.path());
            // It advertises entries but answers empty.
            let (first, first_requests) = index_source(
                0x11,
                1,
                START as u64 + 8,
                entry_hash(MAIN_CHAIN, START as u64 + 8),
                |_: &BlockIndexQuery| Vec::new(),
            );
            // It fails each index request, so the fetch uses all its retries.
            let failing_server = FakeGossipServer::new();
            failing_server.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: START as u64 + 8,
                    ..NodeInfo::default()
                })
            });
            failing_server.set_on_block_index_request(|_| {
                GossipResponse::Rejected(crate::types::RejectionReason::GossipDisabled)
            });
            let second = peer_list_item(0x12, failing_server.spawn(), true, 100);
            let peer_list = trusted_peer_list(vec![first.clone(), second]);

            fetch(&peer_list, &index, 2, true)
                .await
                .expect_err("no valid answer");

            assert_eq!(first_requests.load(Ordering::SeqCst), 1);
            assert_eq!(score(&peer_list, &first), 95);
        }

        #[rstest::rstest]
        // The peer has entries START..=20: the full page.
        #[case(20, LIMIT, true)]
        #[case(20, LIMIT - 1, false)]
        #[case(20, LIMIT + 1, false)]
        // The peer has entries START..=7: three entries.
        #[case(7, 3, true)]
        #[case(7, 2, false)]
        // The index grew after `/info`.
        #[case(7, 4, true)]
        #[case(7, LIMIT, true)]
        // The peer has no entries from START.
        #[case(START as u64 - 1, 0, true)]
        #[case(0, 0, true)]
        #[case(START as u64, 0, false)]
        fn answer_length_rule(
            #[case] advertised_index_height: u64,
            #[case] answer_length: usize,
            #[case] matches: bool,
        ) {
            assert_eq!(
                index_answer_length_matches(advertised_index_height, START, LIMIT, answer_length),
                matches
            );
        }
    }

    /// The periodic behind-check asks the configured trusted set. The online
    /// flag is for peer selection, not for "who is trusted".
    mod behind_trusted_peers_tests {
        use super::*;
        use crate::tests::util::{FakeGossipServer, peer_list_item};
        use crate::types::GossipResponse;
        use irys_database::DatabaseProvider;
        use irys_database::DatabaseProviderTestExt as _;
        use irys_domain::BlockIndex;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{
            IrysAddress, IrysPeerId, NodeConfig, NodeInfo, PeerAddress, PeerListItem,
            PeerNetworkSender, PeerScore,
        };
        use irys_utils::circuit_breaker::CircuitBreakerConfig;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        pub(super) fn gossip_client() -> GossipClient {
            GossipClient::with_circuit_breaker_config(
                Duration::from_secs(5),
                IrysAddress::repeat_byte(0xFF),
                IrysPeerId::from([0xAA_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                CircuitBreakerConfig::testing(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
        }

        pub(super) fn peer_list_with_trusted(
            peers: Vec<PeerListItem>,
            trusted: Vec<PeerAddress>,
        ) -> (Config, PeerList) {
            let mut node_config = NodeConfig::testing();
            node_config.trusted_peers = trusted;
            let config = Config::new_with_random_peer_id(node_config);
            let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
            let peer_list = PeerList::from_peers(
                peers,
                PeerNetworkSender::new(sender),
                &config,
                tokio::sync::broadcast::channel(8).0,
            )
            .expect("peer list");
            (config, peer_list)
        }

        fn empty_index(dir: &std::path::Path) -> BlockIndexReadGuard {
            let db = DatabaseProvider::for_testing(dir, &dir.join("cache")).expect("open test db");
            BlockIndexReadGuard::new(BlockIndex::new_for_testing(db))
        }

        fn push_index_height(index: &BlockIndexReadGuard, height: u64) {
            index
                .read()
                .push_item(
                    &BlockIndexItem {
                        block_hash: irys_types::H256::repeat_byte(height as u8),
                        ..BlockIndexItem::default()
                    },
                    height,
                )
                .expect("push index item");
        }

        fn info_at_height(height: u64) -> GossipResponse<NodeInfo> {
            GossipResponse::Accepted(NodeInfo {
                block_index_height: height,
                ..NodeInfo::default()
            })
        }

        /// Testing migration depth is 6, so an empty index (height 0) is behind
        /// when a trusted index tip is above 12.
        #[tokio::test]
        async fn offline_trusted_peer_is_queried_for_the_behind_check() {
            let server = FakeGossipServer::new();
            server.set_on_info_request(|| info_at_height(100));
            let addr = server.spawn();

            let peer = peer_list_item(0x31, addr, false, PeerScore::MAX);
            let peer_id = peer.peer_id;
            let (config, peer_list) = peer_list_with_trusted(
                vec![peer],
                vec![PeerAddress {
                    gossip: addr,
                    api: addr,
                    execution: Default::default(),
                }],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let status = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await;

            assert!(
                status
                    .expect("an offline trusted peer must still be asked")
                    .behind
            );
            assert!(
                !peer_list.get_peer(&peer_id).expect("peer exists").is_online,
                "the behind-check must not mark the peer online"
            );
        }

        #[tokio::test]
        async fn untrusted_peer_height_does_not_count() {
            let trusted_server = FakeGossipServer::new();
            trusted_server.set_on_info_request(|| info_at_height(1));
            let trusted_addr = trusted_server.spawn();

            let untrusted_hits = Arc::new(AtomicUsize::new(0));
            let hits = Arc::clone(&untrusted_hits);
            let untrusted_server = FakeGossipServer::new();
            untrusted_server.set_on_info_request(move || {
                hits.fetch_add(1, Ordering::SeqCst);
                info_at_height(10_000)
            });
            let untrusted_addr = untrusted_server.spawn();

            let trusted = peer_list_item(0x32, trusted_addr, false, PeerScore::MAX);
            let untrusted = peer_list_item(0x33, untrusted_addr, true, PeerScore::MAX);
            let (config, peer_list) = peer_list_with_trusted(
                vec![trusted, untrusted],
                vec![PeerAddress {
                    gossip: trusted_addr,
                    api: trusted_addr,
                    execution: Default::default(),
                }],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let status = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await;

            assert!(
                !status
                    .expect("the offline trusted peer answers with a low tip")
                    .behind,
                "an untrusted tip must not make the local index look behind"
            );
            assert_eq!(
                untrusted_hits.load(Ordering::SeqCst),
                0,
                "the behind-check must not query an untrusted peer"
            );
        }

        #[tokio::test]
        async fn empty_trusted_set_errors() {
            let (config, peer_list) = peer_list_with_trusted(vec![], vec![]);
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let err = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await
            .expect_err("an empty trusted set is an error");
            let msg = err.to_string();
            assert!(
                msg.contains("No trusted peers available") && !msg.contains("that are online"),
                "unexpected error message: {msg}"
            );
        }

        #[tokio::test]
        async fn trusted_peer_that_does_not_answer_errors() {
            let server = FakeGossipServer::new();
            server.set_on_info_request(|| {
                GossipResponse::Rejected(crate::types::RejectionReason::GossipDisabled)
            });
            let addr = server.spawn();
            let peer = peer_list_item(0x34, addr, false, PeerScore::MAX);
            let (config, peer_list) = peer_list_with_trusted(
                vec![peer],
                vec![PeerAddress {
                    gossip: addr,
                    api: addr,
                    execution: Default::default(),
                }],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let err = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await
            .expect_err("no answer is an error");
            let msg = err.to_string();
            assert!(
                msg.contains("Wasn't able to fetch node info from any of the trusted peers"),
                "unexpected error message: {msg}"
            );
        }

        fn trusted_address(server: FakeGossipServer) -> PeerAddress {
            let addr = server.spawn();
            PeerAddress {
                gossip: addr,
                api: addr,
                execution: Default::default(),
            }
        }

        /// Not the default chain id of `NodeInfo`. A report must name this chain.
        const TEST_CHAIN_ID: u64 = 1270;

        fn info_at_tip(difficulty: u64, is_syncing: bool) -> GossipResponse<NodeInfo> {
            GossipResponse::Accepted(NodeInfo {
                // The same at every tip: height does not show the heavier fork.
                height: 1,
                cumulative_difficulty: U256::from(difficulty),
                is_syncing,
                chain_id: TEST_CHAIN_ID,
                ..NodeInfo::default()
            })
        }

        /// Blocks arrive slowly, with the tip still below the trusted tip. The wait
        /// must not end before the last one.
        #[tokio::test]
        async fn tip_wait_ends_only_at_the_heaviest_trusted_tip() {
            let low = FakeGossipServer::new();
            low.set_on_info_request(|| info_at_tip(6, false));
            let high = FakeGossipServer::new();
            high.set_on_info_request(|| info_at_tip(9, false));
            let trusted = [trusted_address(low), trusted_address(high)];

            let client = gossip_client();
            let (_config, peer_list) = peer_list_with_trusted(vec![], vec![]);
            let local = AtomicUsize::new(6);
            let mut wait = std::pin::pin!(wait_for_peer_tip(
                &trusted,
                &peer_list,
                &client,
                TEST_CHAIN_ID,
                || U256::from(local.load(Ordering::SeqCst)),
            ));
            for difficulty in 6..9 {
                local.store(difficulty, Ordering::SeqCst);
                assert!(
                    tokio::time::timeout(Duration::from_millis(600), &mut wait)
                        .await
                        .is_err(),
                    "the wait ended at difficulty {difficulty}"
                );
            }
            local.store(9, Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the wait ends at the trusted tip");
        }

        /// The tip of a syncing peer can be old, so it is not a target. The wait asks
        /// again until the peer is in sync.
        #[tokio::test]
        async fn tip_wait_does_not_use_the_tip_of_a_syncing_peer() {
            let requests = Arc::new(AtomicUsize::new(0));
            let server = FakeGossipServer::new();
            let seen = Arc::clone(&requests);
            server.set_on_info_request(move || match seen.fetch_add(1, Ordering::SeqCst) {
                0 => info_at_tip(1, true),
                _ => info_at_tip(3, false),
            });
            let trusted = [trusted_address(server)];
            let (_config, peer_list) = peer_list_with_trusted(vec![], vec![]);

            tokio::time::timeout(
                Duration::from_secs(20),
                wait_for_peer_tip(
                    &trusted,
                    &peer_list,
                    &gossip_client(),
                    TEST_CHAIN_ID,
                    || U256::from(3),
                ),
            )
            .await
            .expect("the wait ends after the peer is in sync");
            // The first answer is a syncing peer and is not a target. The second is in
            // sync at the local difficulty, so that target is already reached. The third
            // reads the tip again and it is not heavier, so the wait ends.
            assert_eq!(requests.load(Ordering::SeqCst), 3);
        }

        /// A new network starts with one node.
        #[tokio::test]
        async fn tip_wait_returns_immediately_when_the_node_knows_no_peers() {
            let (_config, peer_list) = peer_list_with_trusted(vec![], vec![]);
            tokio::time::timeout(
                Duration::from_secs(1),
                wait_for_peer_tip(&[], &peer_list, &gossip_client(), TEST_CHAIN_ID, U256::zero),
            )
            .await
            .expect("there is no tip to wait for");
        }

        /// With no trusted peers, the wait uses the tip of the other peers.
        #[tokio::test]
        async fn tip_wait_uses_the_active_peers_when_none_is_trusted() {
            let server = FakeGossipServer::new();
            server.set_on_info_request(|| info_at_tip(9, false));
            let peer = peer_list_item(1, server.spawn(), true, 100);
            let (_config, peer_list) = peer_list_with_trusted(vec![peer], vec![]);

            let client = gossip_client();
            let local = AtomicUsize::new(8);
            let mut wait = std::pin::pin!(wait_for_peer_tip(
                &[],
                &peer_list,
                &client,
                TEST_CHAIN_ID,
                || U256::from(local.load(Ordering::SeqCst)),
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(600), &mut wait)
                    .await
                    .is_err(),
                "the wait ended below the reported tip"
            );
            local.store(9, Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the wait ends at the reported tip");
        }

        /// A peer that is not trusted can report a tip that does not exist. It can
        /// delay the caller, but not stop it.
        #[tokio::test]
        async fn tip_wait_ends_when_an_untrusted_peer_reports_a_false_tip() {
            let server = FakeGossipServer::new();
            server.set_on_info_request(|| info_at_tip(u64::MAX, false));
            let peer = peer_list_item(1, server.spawn(), true, 100);
            let (_config, peer_list) = peer_list_with_trusted(vec![peer], vec![]);

            let client = gossip_client();
            let mut wait = std::pin::pin!(wait_for_peer_tip(
                &[],
                &peer_list,
                &client,
                TEST_CHAIN_ID,
                || U256::from(3),
            ));
            // The request needs real time. Skip only the wait that follows it.
            assert!(
                tokio::time::timeout(Duration::from_millis(600), &mut wait)
                    .await
                    .is_err(),
                "the wait ended before its limit"
            );
            tokio::time::pause();
            assert!(
                tokio::time::timeout(UNTRUSTED_PEER_TIP_WAIT_LIMIT.mul_f32(0.9), &mut wait)
                    .await
                    .is_err(),
                "the wait ended before its limit"
            );
            tokio::time::timeout(UNTRUSTED_PEER_TIP_WAIT_LIMIT, wait)
                .await
                .expect("the wait ends at its limit");
        }

        /// A heavier tip on another chain is not a target. The wait ends at the tip
        /// reported for this chain.
        #[tokio::test]
        async fn tip_wait_ignores_a_tip_from_another_chain() {
            let foreign = FakeGossipServer::new();
            foreign.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    height: 1,
                    cumulative_difficulty: U256::from(20),
                    is_syncing: false,
                    chain_id: TEST_CHAIN_ID + 1,
                    ..NodeInfo::default()
                })
            });
            let same_chain = FakeGossipServer::new();
            same_chain.set_on_info_request(|| info_at_tip(4, false));
            let trusted = [trusted_address(foreign), trusted_address(same_chain)];

            let client = gossip_client();
            let (_config, peer_list) = peer_list_with_trusted(vec![], vec![]);
            let local = AtomicUsize::new(3);
            let mut wait = std::pin::pin!(wait_for_peer_tip(
                &trusted,
                &peer_list,
                &client,
                TEST_CHAIN_ID,
                || U256::from(local.load(Ordering::SeqCst)),
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(600), &mut wait)
                    .await
                    .is_err(),
                "the wait ended below the tip on this chain"
            );
            local.store(4, Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the wait ends at the tip on this chain");
        }

        /// Peers can extend the chain while this node is still catching the previous tip.
        /// The wait follows that new tip, and ends when a later read is not heavier.
        #[tokio::test]
        async fn tip_wait_follows_a_tip_that_moves_while_the_node_catches_up() {
            let reported = Arc::new(AtomicUsize::new(5));
            let server = FakeGossipServer::new();
            let reported_for_handler = Arc::clone(&reported);
            server.set_on_info_request(move || {
                info_at_tip(reported_for_handler.load(Ordering::SeqCst) as u64, false)
            });
            let trusted = [trusted_address(server)];

            let client = gossip_client();
            let (_config, peer_list) = peer_list_with_trusted(vec![], vec![]);
            let local = AtomicUsize::new(4);
            let mut wait = std::pin::pin!(wait_for_peer_tip(
                &trusted,
                &peer_list,
                &client,
                TEST_CHAIN_ID,
                || U256::from(local.load(Ordering::SeqCst)),
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(600), &mut wait)
                    .await
                    .is_err(),
                "the wait ended below the reported tip"
            );

            // Raise the reported tip before the local chain reaches the old target, so
            // the confirmation read cannot observe the old tip.
            reported.store(8, Ordering::SeqCst);
            local.store(5, Ordering::SeqCst);
            assert!(
                tokio::time::timeout(Duration::from_millis(600), &mut wait)
                    .await
                    .is_err(),
                "the wait ended at a tip the peers have already left"
            );

            local.store(8, Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the wait ends when a new read is not heavier");
        }

        fn decides_to_start(status: &TrustedPeerIndexStatus, peer_list: &PeerList) -> bool {
            should_start_periodic_sync(
                status.behind,
                has_active_not_syncing_trusted_peer(peer_list, &status.sync_source_peer_ids),
            )
        }

        /// One trusted peer. The query runs before the server is dropped.
        async fn single_trusted_peer_status(
            byte: u8,
            is_online: bool,
            score: u16,
            height: u64,
            is_syncing: bool,
        ) -> (TrustedPeerIndexStatus, PeerList, SocketAddr, IrysPeerId) {
            let server = FakeGossipServer::new();
            server.set_on_info_request(move || {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: height,
                    is_syncing,
                    ..NodeInfo::default()
                })
            });
            let addr = server.spawn();
            let peer = peer_list_item(byte, addr, is_online, score);
            let peer_id = peer.peer_id;
            let (config, peer_list) = peer_list_with_trusted(
                vec![peer],
                vec![PeerAddress {
                    gossip: addr,
                    api: addr,
                    execution: Default::default(),
                }],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());
            let status = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await
            .expect("the trusted peer answered");
            (status, peer_list, addr, peer_id)
        }

        /// A trusted peer that is still syncing cannot serve `sync_chain`.
        /// Its height must not set `behind`, or the periodic check spawns a
        /// sync that pauses the VDF and then waits. The height is still
        /// recorded so the check can warn without starting that sync.
        #[tokio::test]
        async fn syncing_trusted_peer_ahead_does_not_count_as_behind() {
            let (status, peer_list, addr, peer_id) =
                single_trusted_peer_status(0x35, true, PeerScore::MAX, 100, true).await;

            assert!(
                !status.behind,
                "a syncing trusted peer must not count as ahead"
            );
            assert_eq!(status.best_trusted_height, None);
            assert_eq!(status.best_peer_address, None);
            assert_eq!(status.best_syncing_height, Some(100));
            assert_eq!(status.best_syncing_peer_address, Some(addr));
            assert!(
                !status.sync_source_peer_ids.contains(&peer_id),
                "a syncing answer must not be a usable peer"
            );
            assert!(
                peer_list
                    .get_peer(&peer_id)
                    .expect("peer exists")
                    .is_active(),
                "the peer is online and reputable; only is_syncing excludes it"
            );
            assert!(
                !decides_to_start(&status, &peer_list),
                "a syncing trusted peer must not start a sync"
            );
        }

        /// A not-syncing answer sets `behind`. A syncing answer does not, even
        /// when it is the one past the migration gap. Both heights are kept.
        #[tokio::test]
        async fn syncing_trusted_peer_and_not_syncing_peer_report_both_heights() {
            let syncing_server = FakeGossipServer::new();
            syncing_server.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: 100,
                    is_syncing: true,
                    ..NodeInfo::default()
                })
            });
            let syncing_addr = syncing_server.spawn();

            let ready_server = FakeGossipServer::new();
            ready_server.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: 5,
                    is_syncing: false,
                    ..NodeInfo::default()
                })
            });
            let ready_addr = ready_server.spawn();

            let syncing_peer = peer_list_item(0x3A, syncing_addr, true, PeerScore::MAX);
            let ready_peer = peer_list_item(0x3B, ready_addr, true, PeerScore::MAX);
            let syncing_peer_id = syncing_peer.peer_id;
            let ready_peer_id = ready_peer.peer_id;
            let (config, peer_list) = peer_list_with_trusted(
                vec![syncing_peer, ready_peer],
                vec![
                    PeerAddress {
                        gossip: syncing_addr,
                        api: syncing_addr,
                        execution: Default::default(),
                    },
                    PeerAddress {
                        gossip: ready_addr,
                        api: ready_addr,
                        execution: Default::default(),
                    },
                ],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let status = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await
            .expect("both trusted peers answered");

            // Testing migration depth is 6. Height 5 is inside the gap.
            // Height 100 is not. Only the not-syncing height may set `behind`.
            assert!(!status.behind);
            assert_eq!(status.local_height, 0);
            assert_eq!(status.best_trusted_height, Some(5));
            assert_eq!(status.best_peer_address, Some(ready_addr));
            assert_eq!(status.best_syncing_height, Some(100));
            assert_eq!(status.best_syncing_peer_address, Some(syncing_addr));
            assert!(
                status.sync_source_peer_ids.is_empty(),
                "a not-syncing peer inside the gap cannot supply the tip"
            );
            assert!(
                !status.sync_source_peer_ids.contains(&syncing_peer_id),
                "a syncing answer must not be a usable peer"
            );
            assert!(
                peer_list
                    .get_peer(&ready_peer_id)
                    .expect("peer exists")
                    .is_active(),
                "the not-syncing peer is active, so only `behind` can refuse the sync"
            );
            assert!(
                !decides_to_start(&status, &peer_list),
                "a syncing height must not start a sync"
            );
        }

        /// One trusted peer fails `/info`. Another answers, is not syncing, and
        /// is ahead. The miss must not hide the peer that can serve the sync.
        #[tokio::test]
        async fn trusted_peer_error_and_ahead_not_syncing_peer_is_behind_and_starts() {
            let error_server = FakeGossipServer::new();
            error_server.set_on_info_request(|| {
                GossipResponse::Rejected(crate::types::RejectionReason::GossipDisabled)
            });
            let error_addr = error_server.spawn();

            let ahead_server = FakeGossipServer::new();
            ahead_server.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: 100,
                    is_syncing: false,
                    ..NodeInfo::default()
                })
            });
            let ahead_addr = ahead_server.spawn();

            let error_peer = peer_list_item(0x36, error_addr, true, PeerScore::MAX);
            let ahead_peer = peer_list_item(0x37, ahead_addr, true, PeerScore::MAX);
            let error_peer_id = error_peer.peer_id;
            let ahead_peer_id = ahead_peer.peer_id;
            let (config, peer_list) = peer_list_with_trusted(
                vec![error_peer, ahead_peer],
                vec![
                    PeerAddress {
                        gossip: error_addr,
                        api: error_addr,
                        execution: Default::default(),
                    },
                    PeerAddress {
                        gossip: ahead_addr,
                        api: ahead_addr,
                        execution: Default::default(),
                    },
                ],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let status = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await
            .expect("one trusted peer answered");

            assert!(status.behind);
            assert_eq!(status.local_height, 0);
            assert_eq!(status.best_trusted_height, Some(100));
            assert_eq!(status.best_peer_address, Some(ahead_addr));
            assert_eq!(status.best_syncing_height, None);
            assert_eq!(status.best_syncing_peer_address, None);
            assert_eq!(status.sync_source_peer_ids, vec![ahead_peer_id]);
            assert!(
                !status.sync_source_peer_ids.contains(&error_peer_id),
                "a peer that did not answer is not usable"
            );
            assert!(
                peer_list
                    .get_peer(&ahead_peer_id)
                    .expect("peer exists")
                    .is_active()
            );
            assert!(
                decides_to_start(&status, &peer_list),
                "an active trusted peer that is ahead and not syncing starts a sync"
            );
        }

        /// The peer that is ahead is offline. Another trusted peer is active but
        /// at our height. That peer cannot supply the tip, so the check must not
        /// start a sync that would pause the VDF and make no progress.
        #[tokio::test]
        async fn active_trusted_peer_that_is_not_ahead_does_not_start_a_sync() {
            let ahead_server = FakeGossipServer::new();
            ahead_server.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: 100,
                    is_syncing: false,
                    ..NodeInfo::default()
                })
            });
            let ahead_addr = ahead_server.spawn();

            let level_server = FakeGossipServer::new();
            level_server.set_on_info_request(|| {
                GossipResponse::Accepted(NodeInfo {
                    block_index_height: 5,
                    is_syncing: false,
                    ..NodeInfo::default()
                })
            });
            let level_addr = level_server.spawn();

            let ahead_peer = peer_list_item(0x3C, ahead_addr, false, PeerScore::MAX);
            let level_peer = peer_list_item(0x3D, level_addr, true, PeerScore::MAX);
            let ahead_peer_id = ahead_peer.peer_id;
            let level_peer_id = level_peer.peer_id;
            let (config, peer_list) = peer_list_with_trusted(
                vec![ahead_peer, level_peer],
                vec![
                    PeerAddress {
                        gossip: ahead_addr,
                        api: ahead_addr,
                        execution: Default::default(),
                    },
                    PeerAddress {
                        gossip: level_addr,
                        api: level_addr,
                        execution: Default::default(),
                    },
                ],
            );
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());

            let status = is_local_index_is_behind_trusted_peers(
                &config,
                &peer_list,
                &gossip_client(),
                &index,
            )
            .await
            .expect("both trusted peers answered");

            assert!(status.behind);
            assert_eq!(status.sync_source_peer_ids, vec![ahead_peer_id]);
            assert!(
                peer_list
                    .get_peer(&level_peer_id)
                    .expect("peer exists")
                    .is_active(),
                "precondition: the level peer is active"
            );
            assert!(
                !decides_to_start(&status, &peer_list),
                "only an active peer that is ahead may start a sync"
            );
        }

        /// Ahead and not syncing, but offline. The height counts. The peer is
        /// not active, so the check must not spawn.
        #[tokio::test]
        async fn trusted_peer_ahead_not_syncing_but_offline_does_not_start_a_sync() {
            let (status, peer_list, addr, peer_id) =
                single_trusted_peer_status(0x38, false, PeerScore::MAX, 100, false).await;

            assert!(status.behind);
            assert_eq!(status.best_trusted_height, Some(100));
            assert_eq!(status.best_peer_address, Some(addr));
            assert_eq!(status.best_syncing_height, None);
            assert_eq!(status.best_syncing_peer_address, None);
            assert_eq!(status.sync_source_peer_ids, vec![peer_id]);
            assert!(
                !peer_list
                    .get_peer(&peer_id)
                    .expect("peer exists")
                    .is_active()
            );
            assert!(
                !decides_to_start(&status, &peer_list),
                "an offline trusted peer must not start a sync"
            );
        }

        /// Ahead, not syncing, and online, but below the reputation threshold.
        /// `online` is not enough: `sync_chain` waits for `is_active`.
        #[tokio::test]
        async fn trusted_peer_ahead_not_syncing_but_below_reputation_does_not_start_a_sync() {
            let (status, peer_list, addr, peer_id) =
                single_trusted_peer_status(0x39, true, PeerScore::ACTIVE_THRESHOLD - 1, 100, false)
                    .await;

            let peer = peer_list.get_peer(&peer_id).expect("peer exists");
            assert!(peer.is_online);
            assert!(!peer.is_active());
            assert!(status.behind);
            assert_eq!(status.best_trusted_height, Some(100));
            assert_eq!(status.best_peer_address, Some(addr));
            assert_eq!(status.best_syncing_height, None);
            assert_eq!(status.best_syncing_peer_address, None);
            assert_eq!(status.sync_source_peer_ids, vec![peer_id]);
            assert!(
                !decides_to_start(&status, &peer_list),
                "a trusted peer below the reputation threshold must not start a sync"
            );
        }

        /// `sync_chain` needs an active trusted peer that is not syncing.
        /// Spawning without one pauses the VDF and turns broadcast off, then
        /// skips or waits.
        #[test]
        fn behind_with_no_active_not_syncing_trusted_peer_does_not_start_a_sync() {
            assert!(
                !should_start_periodic_sync(true, false),
                "no active trusted peer that is done syncing means the sync cannot make progress"
            );
            assert!(
                !should_start_periodic_sync(false, false),
                "an up-to-date index does not start a sync"
            );
        }

        #[test]
        fn behind_with_an_active_not_syncing_trusted_peer_starts_a_sync() {
            assert!(should_start_periodic_sync(true, true));
            assert!(
                !should_start_periodic_sync(false, true),
                "an active trusted peer does not start a sync when the index is up to date"
            );
        }

        /// Testing migration depth is 6, so the gap is 12. The peer answers
        /// while the local index moves. `behind` uses the height after `/info`
        /// returns.
        async fn status_while_info_advances_index(
            peer_height: u64,
            advanced_local_height: u64,
        ) -> TrustedPeerIndexStatus {
            let dir = TempDirBuilder::new().with_tracing().build();
            let index = empty_index(dir.path());
            let index_during_info = index.clone();
            let server = FakeGossipServer::new();
            server.set_on_info_request(move || {
                push_index_height(&index_during_info, advanced_local_height);
                info_at_height(peer_height)
            });
            let addr = server.spawn();
            let peer = peer_list_item(0x41, addr, true, PeerScore::MAX);
            let (config, peer_list) = peer_list_with_trusted(
                vec![peer],
                vec![PeerAddress {
                    gossip: addr,
                    api: addr,
                    execution: Default::default(),
                }],
            );

            is_local_index_is_behind_trusted_peers(&config, &peer_list, &gossip_client(), &index)
                .await
                .expect("the trusted peer answered")
        }

        /// A trusted `/info` that reports a tip just past the gap must not
        /// count as `behind` when the local index moves past that gap while
        /// the call is in flight.
        #[tokio::test]
        async fn index_advance_during_info_is_not_behind() {
            // Empty index is height 0. Peer tip 13 is just past 0 + 12.
            // Advancing to 1 during the call makes 1 + 12 < 13 false.
            let status = status_while_info_advances_index(13, 1).await;

            assert_eq!(status.local_height, 1);
            assert_eq!(status.best_trusted_height, Some(13));
            assert!(
                !status.behind,
                "the height after /info returns is inside the gap"
            );
            assert!(
                status.sync_source_peer_ids.is_empty(),
                "a peer inside the gap is not a sync source"
            );
        }

        /// The same in-flight advance still reports `behind` when the fresh
        /// height remains past the gap from the trusted tip.
        #[tokio::test]
        async fn index_advance_during_info_that_stays_behind_is_behind() {
            let status = status_while_info_advances_index(100, 1).await;

            assert_eq!(status.local_height, 1);
            assert_eq!(status.best_trusted_height, Some(100));
            assert!(status.behind);
            assert_eq!(status.sync_source_peer_ids.len(), 1);
        }

        fn service_at_index_height(
            height: u64,
        ) -> (
            irys_testing_utils::tempfile::TempDir,
            ChainSyncServiceInner<
                crate::tests::util::BlockDiscoveryStub,
                crate::tests::util::MempoolStub,
            >,
            VdfController,
        ) {
            use crate::tests::util::data_handler_stub;
            use irys_database::DatabaseProvider;
            use irys_database::DatabaseProviderTestExt as _;
            use irys_domain::PeerList;
            use irys_domain::chain_sync_state::ChainSyncState;
            use irys_testing_utils::utils::TempDirBuilder;
            use irys_types::{Config, NodeConfig};

            let dir = TempDirBuilder::new().with_tracing().build();
            let mut node_config = NodeConfig::testing();
            node_config.base_directory = dir.path().to_path_buf();
            let config = Config::new_with_random_peer_id(node_config);
            let db = DatabaseProvider::for_testing(
                &config.node_config.base_directory,
                &config.node_config.irys_cache_data_dir(),
            )
            .expect("open test db");
            let peer_list = PeerList::test_mock().expect("peer list");
            let handler =
                data_handler_stub(&config, &peer_list, db, ChainSyncState::new(false, false));
            push_index_height(&handler.block_index, height);
            let mining = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let controller = VdfController::new(&mining);
            let service = ChainSyncServiceInner::new(
                handler.sync_state.clone(),
                handler.peer_list.clone(),
                handler.config.clone(),
                handler.block_index.clone(),
                Arc::clone(&handler.block_pool),
                Arc::clone(&handler),
                controller.clone(),
                tokio::runtime::Handle::current(),
            );
            (dir, service, controller)
        }

        /// The sync task re-reads the index after peer hydration and before
        /// the VDF pause. A height that is no longer past the gap does not
        /// pause mining.
        #[tokio::test]
        async fn sync_task_does_not_pause_when_the_live_index_caught_up() {
            // Migration depth 6. At spawn, local 2 is behind trusted 30:
            // 2 + 12 < 30.
            let (_dir, service, controller) = service_at_index_height(2);
            assert!(is_index_behind_trusted_height(2, 30, 6));
            service.spawn_chain_sync_task(None, false, Some(30));
            // This runtime has one thread, so the sync task has not run yet.
            // The index catches up after the spawn reads its start height and
            // before the task's re-read. Local 20 is not behind: 20 + 12 < 30
            // is false. Only the re-read sees 20.
            push_index_height(&service.block_index, 20);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                assert!(
                    controller.is_enabled(),
                    "a caught-up index must not pause the VDF"
                );
                if !service.is_sync_task_spawned.load(Ordering::Acquire) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "sync task kept the spawn slot"
                );
                tokio::task::yield_now().await;
            }
            assert!(controller.is_enabled());
        }

        /// The same re-check still pauses when the live height is behind the
        /// trusted tip the periodic check selected.
        #[tokio::test]
        async fn sync_task_pauses_when_the_live_index_is_still_behind() {
            // Local 2 is behind trusted 100: 2 + 12 < 100.
            let (_dir, service, controller) = service_at_index_height(2);
            service.spawn_chain_sync_task(None, false, Some(100));

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while controller.is_enabled() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "a node that is still behind must pause the VDF"
                );
                tokio::task::yield_now().await;
            }
            assert!(!controller.is_enabled());
        }
    }

    /// A parent request that fails must not delete a block another path
    /// already stored. The requested bit is still cleared.
    #[tokio::test]
    async fn failed_parent_request_keeps_a_block_another_path_stored() {
        use crate::tests::util::data_handler_stub;
        use irys_database::DatabaseProvider;
        use irys_database::DatabaseProviderTestExt as _;
        use irys_domain::PeerList;
        use irys_domain::chain_sync_state::ChainSyncState;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{BlockBody, Config, H256, NodeConfig, SealedBlock};
        use irys_vdf::state::VdfController;
        use std::sync::atomic::AtomicBool;

        let dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = dir.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let db = DatabaseProvider::for_testing(
            &config.node_config.base_directory,
            &config.node_config.irys_cache_data_dir(),
        )
        .expect("open test db");
        let peer_list = PeerList::test_mock().expect("peer list");
        let handler = data_handler_stub(&config, &peer_list, db, ChainSyncState::new(false, false));

        let mut header = irys_testing_utils::new_mock_signed_header();
        header.height = 1;
        header.previous_block_hash = H256::random();
        header.test_sign();
        let block_hash = header.block_hash;
        let sealed = Arc::new(
            SealedBlock::new(
                header,
                BlockBody {
                    block_hash,
                    data_transactions: vec![],
                    commitment_transactions: vec![],
                },
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .expect("sealed block"),
        );
        handler
            .block_pool
            .test_insert_block_into_cache(sealed, false)
            .await;

        let service = ChainSyncServiceInner::new(
            handler.sync_state.clone(),
            handler.peer_list.clone(),
            handler.config.clone(),
            handler.block_index.clone(),
            Arc::clone(&handler.block_pool),
            Arc::clone(&handler),
            VdfController::new(&Arc::new(AtomicBool::new(false))),
            tokio::runtime::Handle::current(),
        );

        let err = service
            .request_block_from_the_network(block_hash)
            .await
            .expect_err("a parent pull with no peers fails");
        let _ = err;
        assert!(
            !handler.block_pool.is_block_requested(&block_hash).await,
            "a failed request clears the requested bit"
        );
        assert!(
            handler.block_pool.contains_block(&block_hash).await,
            "a failed parent request must not delete a block another path stored"
        );
    }

    /// A block stored after the pull fails and before the cache cleanup
    /// stays in the cache. The store is injected at the cleanup window,
    /// not with a sleep.
    #[tokio::test]
    async fn failed_parent_request_keeps_a_block_stored_during_cleanup() {
        use crate::tests::util::data_handler_stub;
        use irys_database::DatabaseProvider;
        use irys_database::DatabaseProviderTestExt as _;
        use irys_domain::PeerList;
        use irys_domain::chain_sync_state::ChainSyncState;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{BlockBody, Config, H256, NodeConfig, SealedBlock};
        use irys_vdf::state::VdfController;
        use std::sync::atomic::AtomicBool;

        let dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = dir.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let db = DatabaseProvider::for_testing(
            &config.node_config.base_directory,
            &config.node_config.irys_cache_data_dir(),
        )
        .expect("open test db");
        let peer_list = PeerList::test_mock().expect("peer list");
        let handler = data_handler_stub(&config, &peer_list, db, ChainSyncState::new(false, false));

        let mut header = irys_testing_utils::new_mock_signed_header();
        header.height = 1;
        header.previous_block_hash = H256::random();
        header.test_sign();
        let block_hash = header.block_hash;
        let sealed = Arc::new(
            SealedBlock::new(
                header,
                BlockBody {
                    block_hash,
                    data_transactions: vec![],
                    commitment_transactions: vec![],
                },
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .expect("sealed block"),
        );

        let service = ChainSyncServiceInner::new(
            handler.sync_state.clone(),
            handler.peer_list.clone(),
            handler.config.clone(),
            handler.block_index.clone(),
            Arc::clone(&handler.block_pool),
            Arc::clone(&handler),
            VdfController::new(&Arc::new(AtomicBool::new(false))),
            tokio::runtime::Handle::current(),
        );

        let (reached_tx, reached_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let request = PARENT_PULL_CLEANUP_WINDOW.scope(
            std::sync::Mutex::new(Some(ParentPullCleanupWindow {
                reached: reached_tx,
                resume: resume_rx,
            })),
            service.request_block_from_the_network(block_hash),
        );

        tokio::pin!(request);
        tokio::select! {
            biased;
            reached = reached_rx => {
                reached.expect("cleanup window opened");
                handler
                    .block_pool
                    .test_insert_block_into_cache(sealed, false)
                    .await;
                resume_tx.send(()).expect("resume cleanup");
            }
            _ = &mut request => {
                panic!("parent pull finished before the cleanup window");
            }
        }

        let err = request
            .await
            .expect_err("a parent pull with no peers fails");
        let _ = err;
        assert!(
            !handler.block_pool.is_block_requested(&block_hash).await,
            "a failed request clears the requested bit"
        );
        assert!(
            handler.block_pool.contains_block(&block_hash).await,
            "a block stored before the cache removal stays in the cache"
        );
    }
}
