use crate::block_status_provider::{BlockStatus, BlockStatusProvider};
use crate::chain_sync::SyncChainServiceMessage;
use crate::types::InternalGossipError;
use crate::{GossipDataHandler, GossipError, GossipResult};
use irys_actors::block_discovery::{BlockDiscoveryError, BlockDiscoveryFacade};
use irys_actors::block_validation::{ErrorClass, PreValidationError};
use irys_actors::mempool_guard::MempoolReadGuard;
use irys_actors::reth_service::{ForkChoiceUpdateMessage, RethServiceMessage};
use irys_actors::services::ServiceSenders;
use irys_actors::{MempoolFacade, TxIngressError};
use irys_domain::chain_sync_state::ChainSyncState;

#[cfg(test)]
use irys_domain::execution_payload_cache::RethBlockProvider;

use irys_database::DatabaseProvider;
use irys_domain::ExecutionPayloadCache;
use irys_domain::execution_payload_cache::PayloadBodyMismatchError;
use irys_domain::forkchoice_markers::ForkChoiceMarkers;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    BlockBody, BlockHash, Config, DataLedger, EvmBlockHash, H256, IrysBlockHeader,
    IrysTransactionResponse, PeerNetworkError, SealedBlock, SendTraced as _, SystemLedger, Traced,
};
use lru::LruCache;
use reth::revm::primitives::B256;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio::time::Instant;
use tracing::{debug, error, info, instrument, warn};

const BLOCK_POOL_CACHE_SIZE: usize = 250;
const RECENTLY_PROCESSED_CACHE_SIZE: usize = 20;
const BACKFILL_DEPTH: u64 = 100;

/// Minimum interval between successive `AttemptReprocessingBlock`
/// re-emissions for the same parked block. Without a cooldown a gossip
/// storm against a parked-tip block becomes a reprocessing storm,
/// re-spawning `process_block` faster than each attempt can finish.
///
/// The window is sized to comfortably exceed the typical SoftInternal
/// recovery time. `wait_for_payload` defaults to 60 s in production
/// (`SyncConfig::execution_payload_wait_timeout_millis`), so attempts
/// blocking on payload availability finish at most ~1 minute after they
/// started. A 10 s cooldown is long enough to absorb a gossip burst (the
/// in-flight reprocess will still be running, but the inner
/// `process_block` `is_processing=true` check already deduplicates
/// concurrent reprocesses), short enough to redrive promptly once the
/// previous attempt has failed and parked the block again.
const REPROCESSING_COOLDOWN: Duration = Duration::from_secs(10);

/// Outcome of the gossip-dedup check used by gossip and periodic-sync
/// pull paths. Separates "fresh — proceed with `process_block`" from
/// three distinct "skip" reasons so callers can react appropriately:
/// in particular, [`Self::ParkedReadyForRetry`] is the tip-stall
/// recovery hook — a parked SoftInternal block whose cooldown has
/// elapsed must have `AttemptReprocessingBlock` re-emitted, not be
/// silently skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockDedupStatus {
    /// Block is unknown locally. Proceed into `process_block`.
    Fresh,
    /// Block is actively being processed, already in the tree (pending
    /// validation, validated-reorgable, finalized), or known to belong
    /// to a pruned fork. No action required.
    KnownInFlight,
    /// Block is parked in `blocks_cache` after a SoftInternal failure
    /// (`is_processing = false`) and its per-block cooldown has elapsed
    /// (or never fired). The caller should emit
    /// `AttemptReprocessingBlock(hash)` to re-drive `process_block`.
    /// The cooldown timestamp is updated by the dedup check itself so a
    /// concurrent caller observing the same parked entry will see
    /// `ParkedCoolingDown` until the window elapses again — preventing
    /// a gossip storm from amplifying into a reprocessing storm.
    ParkedReadyForRetry,
    /// Block is parked but the cooldown window has not yet elapsed.
    /// Skip; a prior caller has already requested reprocessing, or the
    /// previous attempt has not had time to finish.
    ParkedCoolingDown,
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum CriticalBlockPoolError {
    #[error("Database error: {0}")]
    DatabaseError(String),
    #[error("Mempool error: {0}")]
    MempoolError(String),
    #[error("Internal BlockPool error: {0}")]
    OtherInternal(String),
    #[error("Block error: {0}")]
    BlockError(String),
    /// Local block-tree cache is unrecoverably corrupted (e.g. RwLock poisoned
    /// by a prior caller's panic). Distinct from `BlockError` so the gossip
    /// server does not penalise the peer who happened to deliver the next
    /// block, and so the lifecycle can route this to a controlled shutdown
    /// instead of running on with a broken cache.
    #[error("Fatal block-tree cache corruption: {0}")]
    FatalCacheCorruption(String),
    /// Parent block is missing from the local cache. This is a local
    /// prune/reorg race against the in-flight block, not bogus data from the
    /// peer. Distinct from `BlockError` so the gossip server's peer-scoring
    /// does not penalise an honest peer for our own cache pruning timing.
    #[error("Parent block not in cache: {0}")]
    ParentNotInCache(String),
    #[error("Block {0:?} is already being fast tracked")]
    AlreadyFastTracking(BlockHash),
    #[error("Block {0:?} is already being processed or has been processed")]
    TryingToReprocessFinalizedBlock(BlockHash),
    #[error("Block mismatch: {0}")]
    PreviousBlockDoesNotMatch(String),
    #[error("VDF Fast Forward error: {0}")]
    VdfFFError(String),
    #[error("Reth ForkChoiceUpdate failed: {0}")]
    ForkChoiceFailed(String),
    #[error("Previous block {0:?} not found")]
    PreviousBlockNotFound(BlockHash),
    #[error("Block {0:?} is a part of a pruned fork")]
    ForkedBlock(BlockHash),
    #[error("Transaction validation for the block {0:?} failed: {1:?}")]
    TransactionValidationFailed(BlockHash, TxIngressError),
    #[error("Trying to reprocess block {0:?} that is not in the pool")]
    TryingToReprocessBlockThatIsNotInPool(BlockHash),
    #[error(
        "Header/body mismatch in block {block_hash:?}: {ledger} ledger expects {expected} txs but found {found}. Missing tx IDs: {missing_ids:?}"
    )]
    HeaderBodyMismatch {
        block_hash: BlockHash,
        ledger: String,
        expected: usize,
        found: usize,
        missing_ids: Vec<H256>,
    },
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum AdvisoryBlockPoolError {
    #[error("Block {0:?} has already been processed")]
    AlreadyProcessed(BlockHash),
    /// Transient internal failure (not peer-attributable) that should NOT
    /// evict the block from cache. Routed by the `SoftInternal` arm of
    /// prevalidation classification so the next gossip arrival (or orphan
    /// resolve) retries against the same cached block. No peer-scoring
    /// penalty because the error reflects local state, not the peer's data.
    #[error("Transient internal block-pool failure (block stays cached for retry): {0}")]
    TransientInternal(String),
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum BlockPoolError {
    #[error(transparent)]
    Critical(#[from] CriticalBlockPoolError),
    #[error(transparent)]
    Advisory(#[from] AdvisoryBlockPoolError),
}

impl From<PeerNetworkError> for BlockPoolError {
    fn from(err: PeerNetworkError) -> Self {
        Self::Critical(CriticalBlockPoolError::OtherInternal(format!(
            "Peer list error: {:?}",
            err
        )))
    }
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum ProcessBlockResult {
    /// Block has been processed successfully
    Processed,
    /// Block has been added to the pool, waiting for the parent block
    ParentRequested,
    /// Block has been added to the pool, but the parent block is already in the cache, so no request was made
    ParentAlreadyInCache,
    /// Block has been added to the pool, and the request for the parent block failed
    ParentRequestFailed,
    /// Block has been added to the pool, but no request for the parent block was made (too far ahead of canonical)
    ParentTooFarAhead,
}

#[derive(Debug, Clone)]
pub struct BlockPool<B, M>
where
    B: BlockDiscoveryFacade,
    M: MempoolFacade,
{
    /// Database provider for accessing transaction headers and related data.
    pub(crate) db: DatabaseProvider,

    blocks_cache: BlockCacheGuard,

    block_discovery: B,
    mempool: M,
    sync_service_sender: mpsc::UnboundedSender<SyncChainServiceMessage>,

    sync_state: ChainSyncState,

    block_status_provider: BlockStatusProvider,
    pub execution_payload_provider: ExecutionPayloadCache,

    config: Config,
    service_senders: ServiceSenders,
    pub mempool_guard: MempoolReadGuard,
    runtime_handle: tokio::runtime::Handle,
}

#[derive(Clone, Debug)]
pub(crate) struct CachedBlock {
    pub(crate) block: Arc<SealedBlock>,
    pub(crate) is_processing: bool,
    pub(crate) is_fast_tracking: bool,
    /// Timestamp of the most recent `AttemptReprocessingBlock` emission
    /// for this block while parked (`is_processing = false`). `None`
    /// means no reprocessing attempt has been requested yet — the next
    /// dedup check that observes the entry parked will mark it ready
    /// for retry. See [`BlockDedupStatus`] and `REPROCESSING_COOLDOWN`.
    pub(crate) last_reprocess_at: Option<Instant>,
}

#[derive(Clone, Debug)]
struct BlockCacheInner {
    pub(crate) orphaned_blocks_by_parent: LruCache<BlockHash, HashSet<BlockHash>>,
    pub(crate) blocks: LruCache<BlockHash, CachedBlock>,
    pub(crate) requested_blocks: HashSet<BlockHash>,
    /// Per-block fetched transactions cache. Groups transactions by the block they belong to.
    pub(crate) txs_by_block: LruCache<BlockHash, Vec<IrysTransactionResponse>>,
    /// Recently processed blocks kept for serving to peers after removal from the in-flight cache.
    pub(crate) recently_processed: LruCache<BlockHash, Arc<SealedBlock>>,
}

#[derive(Clone, Debug)]
pub(crate) struct BlockCacheGuard {
    inner: Arc<RwLock<BlockCacheInner>>,
}

#[derive(Clone, Debug)]
pub(crate) enum BlockRemovalReason {
    SuccessfullyProcessed,
    FailedToProcess(FailureReason),
}

impl Display for BlockRemovalReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SuccessfullyProcessed => {
                write!(f, "Block was successfully processed")
            }
            Self::FailedToProcess(reason) => {
                write!(f, "Block processing failed due to: {}", reason)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum FailureReason {
    ParentIsAPartOfAPrunedFork,
    WasNotAbleToFetchRethPayload,
    BlockPrevalidationFailed,
    FailedToPull(GossipError),
}

impl Display for FailureReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParentIsAPartOfAPrunedFork => {
                write!(f, "Parent block is a part of a pruned fork")
            }
            Self::WasNotAbleToFetchRethPayload => {
                write!(f, "Was not able to fetch Reth execution payload")
            }
            Self::BlockPrevalidationFailed => {
                write!(f, "Block prevalidation failed")
            }
            Self::FailedToPull(err) => {
                write!(f, "Failed to pull block because: {}", err)
            }
        }
    }
}

impl BlockCacheGuard {
    fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(BlockCacheInner::new())),
        }
    }

    #[cfg(test)]
    async fn add_block(
        &self,
        block: Arc<SealedBlock>,
        is_fast_tracking: bool,
    ) -> Option<(BlockHash, CachedBlock)> {
        self.inner.write().await.add_block(block, is_fast_tracking)
    }

    /// Check and insert under one write lock. `None` when another call is
    /// already processing this hash.
    async fn add_block_unless_processing(
        &self,
        block: Arc<SealedBlock>,
        is_fast_tracking: bool,
    ) -> Option<Option<(BlockHash, CachedBlock)>> {
        self.inner
            .write()
            .await
            .add_block_unless_processing(block, is_fast_tracking)
    }

    async fn remove_block(&self, block_hash: &BlockHash, reason: BlockRemovalReason) {
        debug!("Block {block_hash:?} has been removed from BlockPool because {reason}",);
        self.inner.write().await.remove_block(block_hash, &reason);
    }

    /// Remove the entry only when it is not in `blocks` or
    /// `recently_processed`. The check and the remove share this write lock.
    async fn remove_block_unless_cached(&self, block_hash: &BlockHash, reason: BlockRemovalReason) {
        let mut cache = self.inner.write().await;
        if cache.blocks.contains(block_hash) || cache.recently_processed.contains(block_hash) {
            return;
        }
        cache.remove_block(block_hash, &reason);
        // `remove_block` pops transactions only when a block entry existed.
        // A hash that was never stored can still have fetched transactions.
        cache.txs_by_block.pop(block_hash);
    }

    async fn get_block_cloned(&self, block_hash: &BlockHash) -> Option<CachedBlock> {
        self.inner.write().await.get_block_header_cloned(block_hash)
    }

    async fn get_recently_processed(&self, block_hash: &BlockHash) -> Option<Arc<SealedBlock>> {
        self.inner.write().await.get_recently_processed(block_hash)
    }

    async fn contains_block(&self, block_hash: &BlockHash) -> bool {
        self.inner.write().await.blocks.contains(block_hash)
    }

    async fn contains_recently_processed(&self, block_hash: &BlockHash) -> bool {
        // `LruCache::contains` takes `&self`, so a shared lock is enough.
        self.inner
            .read()
            .await
            .recently_processed
            .contains(block_hash)
    }

    async fn orphaned_blocks_for_parent(
        &self,
        block_hash: &BlockHash,
    ) -> Option<HashSet<BlockHash>> {
        self.inner
            .write()
            .await
            .orphaned_blocks_by_parent
            .get(block_hash)
            .cloned()
    }

    async fn mark_block_as_requested(&self, block_hash: BlockHash) {
        self.inner.write().await.requested_blocks.insert(block_hash);
    }

    async fn remove_requested_block(&self, block_hash: &BlockHash) {
        self.inner.write().await.requested_blocks.remove(block_hash);
    }

    async fn is_block_requested(&self, block_hash: &BlockHash) -> bool {
        self.inner
            .write()
            .await
            .requested_blocks
            .contains(block_hash)
    }

    async fn is_block_processing(&self, block_hash: &BlockHash) -> bool {
        self.inner.write().await.is_block_processing(block_hash)
    }

    async fn change_block_processing_status(&self, block_hash: BlockHash, is_processing: bool) {
        self.inner
            .write()
            .await
            .change_block_processing_status(block_hash, is_processing);
    }

    async fn cache_dedup_status(
        &self,
        block_hash: &BlockHash,
        now: Instant,
    ) -> Option<BlockDedupStatus> {
        self.inner.write().await.cache_dedup_status(block_hash, now)
    }

    async fn take_txs_for_block(&self, block_hash: &BlockHash) -> Vec<IrysTransactionResponse> {
        self.inner.write().await.take_txs_for_block(block_hash)
    }

    async fn add_txs_for_block(&self, block_hash: BlockHash, txs: Vec<IrysTransactionResponse>) {
        self.inner.write().await.add_txs_for_block(block_hash, txs);
    }
}

impl BlockCacheInner {
    fn new() -> Self {
        Self {
            orphaned_blocks_by_parent: LruCache::new(
                NonZeroUsize::new(BLOCK_POOL_CACHE_SIZE).unwrap(),
            ),
            blocks: LruCache::new(NonZeroUsize::new(BLOCK_POOL_CACHE_SIZE).unwrap()),
            requested_blocks: HashSet::new(),
            txs_by_block: LruCache::new(NonZeroUsize::new(BLOCK_POOL_CACHE_SIZE).unwrap()),
            recently_processed: LruCache::new(
                NonZeroUsize::new(RECENTLY_PROCESSED_CACHE_SIZE).unwrap(),
            ),
        }
    }

    /// Return a block if the previous record has been updated or evicted
    fn add_block(
        &mut self,
        block: Arc<SealedBlock>,
        fast_track: bool,
    ) -> Option<(BlockHash, CachedBlock)> {
        let block_hash = block.header().block_hash;
        let previous_block_hash = block.header().previous_block_hash;
        // Preserve `last_reprocess_at` across re-inserts. When a parked
        // block re-enters `process_block` (via `AttemptReprocessingBlock`),
        // `add_block` is called again with the same hash. Resetting the
        // field to `None` would bypass the 10s `REPROCESSING_COOLDOWN`
        // for subsequent gossip while this reprocess is in flight, and —
        // worse — for the next park if processing finds the parent still
        // missing. Carry the prior stamp forward so the cooldown survives
        // the retry.
        let previous_last_reprocess_at = self
            .blocks
            .peek(&block_hash)
            .and_then(|cached| cached.last_reprocess_at);
        let evicted = self.blocks.push(
            block.header().block_hash,
            CachedBlock {
                block: Arc::clone(&block),
                is_processing: true,
                is_fast_tracking: fast_track,
                last_reprocess_at: previous_last_reprocess_at,
            },
        );

        if let Some(set) = self.orphaned_blocks_by_parent.get_mut(&previous_block_hash) {
            set.insert(block_hash);
        } else {
            let mut set = HashSet::new();
            set.insert(block_hash);
            self.orphaned_blocks_by_parent.put(previous_block_hash, set);
        }

        evicted
    }

    /// `add_block`, unless a call is already processing this hash. A separate
    /// check and insert let two concurrent arrivals both pass and both run
    /// prevalidation.
    fn add_block_unless_processing(
        &mut self,
        block: Arc<SealedBlock>,
        fast_track: bool,
    ) -> Option<Option<(BlockHash, CachedBlock)>> {
        if self.is_block_processing(&block.header().block_hash) {
            return None;
        }
        Some(self.add_block(block, fast_track))
    }

    fn is_block_processing(&mut self, block_hash: &BlockHash) -> bool {
        self.blocks
            .get(block_hash)
            .map(|block| block.is_processing)
            .unwrap_or(false)
    }

    fn change_block_processing_status(&mut self, block_hash: BlockHash, is_processing: bool) {
        if let Some(block) = self.blocks.get_mut(&block_hash) {
            block.is_processing = is_processing
        }
    }

    /// Cache-side half of the gossip dedup check. Classifies the block's
    /// presence and, when it returns [`BlockDedupStatus::ParkedReadyForRetry`],
    /// stamps `last_reprocess_at = now` atomically so a concurrent caller
    /// observing the same entry sees [`BlockDedupStatus::ParkedCoolingDown`]
    /// until the window elapses again. Returns `None` when the block is
    /// not in `blocks`; the surrounding [`BlockPool::dedup_status_for_gossip`]
    /// then falls through to the `block_status_provider` lookup for
    /// in-tree / pruned-fork classification.
    fn cache_dedup_status(
        &mut self,
        block_hash: &BlockHash,
        now: Instant,
    ) -> Option<BlockDedupStatus> {
        let cached = self.blocks.get_mut(block_hash)?;
        if cached.is_processing {
            return Some(BlockDedupStatus::KnownInFlight);
        }
        let ready = match cached.last_reprocess_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= REPROCESSING_COOLDOWN,
        };
        if ready {
            cached.last_reprocess_at = Some(now);
            Some(BlockDedupStatus::ParkedReadyForRetry)
        } else {
            Some(BlockDedupStatus::ParkedCoolingDown)
        }
    }

    fn remove_block(&mut self, block_hash: &BlockHash, reason: &BlockRemovalReason) {
        if let Some(removed_block) = self.blocks.pop(block_hash) {
            // On successful processing, keep the block in the recently_processed cache
            // so we can serve it to peers without expensive reconstruction.
            if matches!(reason, BlockRemovalReason::SuccessfullyProcessed) {
                self.recently_processed
                    .put(*block_hash, Arc::clone(&removed_block.block));
            }

            let parent_hash = removed_block.block.header().previous_block_hash;
            let mut set_is_empty = false;
            if let Some(set) = self.orphaned_blocks_by_parent.get_mut(&parent_hash) {
                set.remove(block_hash);
                if set.is_empty() {
                    set_is_empty = true;
                }
            }
            if set_is_empty {
                self.orphaned_blocks_by_parent.pop(&parent_hash);
            }
            // Remove any transactions cached for this block (if present)
            self.txs_by_block.pop(block_hash);
        }
    }

    fn get_recently_processed(&mut self, block_hash: &BlockHash) -> Option<Arc<SealedBlock>> {
        self.recently_processed.get(block_hash).cloned()
    }

    fn get_block_header_cloned(&mut self, block_hash: &BlockHash) -> Option<CachedBlock> {
        self.blocks.get(block_hash).cloned()
    }

    fn take_txs_for_block(&mut self, block_hash: &BlockHash) -> Vec<IrysTransactionResponse> {
        self.txs_by_block.pop(block_hash).unwrap_or_default()
    }

    fn add_txs_for_block(&mut self, block_hash: BlockHash, txs: Vec<IrysTransactionResponse>) {
        self.txs_by_block.put(block_hash, txs);
    }
}

impl<B, M> BlockPool<B, M>
where
    B: BlockDiscoveryFacade,
    M: MempoolFacade,
{
    #[tracing::instrument(level = "trace", skip_all, err)]
    fn fcu_markers(&self) -> eyre::Result<ForkChoiceMarkers> {
        let migration_depth = self.config.consensus.block_migration_depth as usize;
        let prune_depth = self.config.consensus.block_tree_depth as usize;
        let tree = self.block_status_provider.block_tree_read_guard().read();
        let index = self.block_status_provider.block_index_read_guard().read();
        ForkChoiceMarkers::from_block_tree(&tree, index, &self.db, migration_depth, prune_depth)
    }

    pub(crate) fn new(
        db: DatabaseProvider,
        block_discovery: B,
        mempool: M,
        sync_service_sender: mpsc::UnboundedSender<SyncChainServiceMessage>,
        sync_state: ChainSyncState,
        block_status_provider: BlockStatusProvider,
        execution_payload_provider: ExecutionPayloadCache,
        config: Config,
        service_senders: ServiceSenders,
        mempool_guard: MempoolReadGuard,
        runtime_handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            db,
            blocks_cache: BlockCacheGuard::new(),
            block_discovery,
            mempool,
            sync_service_sender,
            sync_state,
            block_status_provider,
            execution_payload_provider,
            config,
            service_senders,
            mempool_guard,
            runtime_handle,
        }
    }

    async fn validate_and_submit_reth_payload(
        &self,
        block_header: &IrysBlockHeader,
        reth_service: Option<mpsc::UnboundedSender<Traced<RethServiceMessage>>>,
        gossip_data_handler: Arc<GossipDataHandler<M, B>>,
    ) -> Result<(), BlockPoolError> {
        // This function repairs missing execution payloads for already-validated blocks.
        // Since blocks have been validated when accepted into the block index, we
        // presume that the block is valid and submit the payload to reth
        debug!(
            "Block pool: Repairing missing execution payload for block {:?}",
            block_header.block_hash
        );

        // For tests that specifically want to mock the payload provider
        // All tests that do not is going to use the real provider
        #[cfg(test)]
        {
            if let RethBlockProvider::Mock(_) =
                &self.execution_payload_provider.reth_payload_provider
            {
                return Ok(());
            }
        }

        let adapter = self
            .execution_payload_provider
            .reth_payload_provider
            .as_irys_reth_adapter()
            .ok_or(CriticalBlockPoolError::OtherInternal(
                "Reth payload provider is not set".into(),
            ))?;

        Self::pull_and_seal_execution_payload(
            &self.execution_payload_provider,
            &self.sync_service_sender,
            block_header.evm_block_hash,
            false,
            Some(Arc::clone(&gossip_data_handler)),
        )
        .await
        .map_err(|error| {
            CriticalBlockPoolError::OtherInternal(format!(
                "Encountered a problem while trying to fix payload {:?}: {error:?}",
                block_header.evm_block_hash
            ))
        })?;

        // Fetch the execution data that was already pulled and sealed.
        // `wait_for_payload` returns one of two typed soft errors when
        // the payload cannot be delivered: `ReceiverDisrupted` (LRU
        // eviction of `payload_senders` or explicit cache removal) or
        // `WaitTimeout` (bounded `execution_payload_wait_timeout`
        // elapsed against a peer that advertised the header but never
        // served the EVM payload). The block-pool repair path treats
        // both as a soft `OtherInternal` so the caller retries via
        // re-entry rather than misattributing to an EL fault; the
        // variant-specific message (carried by thiserror's `Display`)
        // surfaces in the formatted error for operator log grep.
        let execution_data = self
            .execution_payload_provider
            .wait_for_payload(&block_header.evm_block_hash)
            .await
            .map_err(|err| {
                CriticalBlockPoolError::OtherInternal(format!(
                    "Failed to fetch execution payload for block {:?}: {err}",
                    block_header.evm_block_hash
                ))
            })?;

        // Directly submit the payload to reth
        irys_actors::block_validation::submit_payload_to_reth(
            block_header,
            adapter,
            execution_data,
        )
        .await
        .map_err(|err| {
            CriticalBlockPoolError::OtherInternal(format!(
                "Failed to submit payload to reth for block {:?}: {:?}",
                block_header.block_hash, err
            ))
        })?;
        debug!(
            "Block pool: Execution payload for block {:?} repaired and submitted",
            block_header.block_hash
        );

        if let Some(reth_service) = reth_service {
            let fcu_markers = self.fcu_markers().map_err(|_err| {
                CriticalBlockPoolError::OtherInternal("FCU marker computation failed".to_string())
            })?;
            fcu_markers.store_finalized_block(&self.db).map_err(|err| {
                CriticalBlockPoolError::OtherInternal(format!(
                    "Failed to store the finalized block before the FCU: {err}"
                ))
            })?;
            let head_hash = fcu_markers.head.block_hash;
            let confirmed_hash = fcu_markers.migration_block.block_hash;
            let finalized_hash = fcu_markers.prune_block.block_hash;
            debug!(
                fcu.head = %head_hash,
                fcu.confirmed = %confirmed_hash,
                fcu.finalized = %finalized_hash,
                "Sending ForkChoiceUpdateMessage to Reth service"
            );
            let (tx, rx) = oneshot::channel();

            reth_service
                .send_traced(RethServiceMessage::ForkChoice {
                    update: ForkChoiceUpdateMessage {
                        head_hash,
                        confirmed_hash,
                        finalized_hash,
                    },
                    response: tx,
                })
                .map_err(|err| {
                    CriticalBlockPoolError::OtherInternal(format!(
                        "Failed to send ForkChoiceUpdateMessage to Reth service: {:?}",
                        err
                    ))
                })?;

            rx.await.map_err(|err| {
                CriticalBlockPoolError::ForkChoiceFailed(format!(
                    "Reth service dropped FCU acknowledgment: {:?}",
                    err
                ))
            })?;
        }

        // Remove the payload from the cache after it has been processed to prevent excessive memory usage
        // during the fast track process (The cache is LRU, but its upper limit is more for unexpected situations)
        self.execution_payload_provider
            .remove_payload_from_cache(&block_header.evm_block_hash)
            .await;

        Ok(())
    }

    #[instrument(err, skip_all)]
    pub async fn repair_missing_payloads_if_any(
        &self,
        reth_service: Option<mpsc::UnboundedSender<Traced<RethServiceMessage>>>,
        gossip_data_handler: Arc<GossipDataHandler<M, B>>,
    ) -> Result<(), BlockPoolError> {
        if reth_service.is_none() {
            error!("Reth service is not available, skipping payload repair");
            return Ok(());
        }

        let Some(latest_block_in_index) = self.block_status_provider.latest_block_in_index() else {
            debug!("No payloads to repair");
            return Ok(());
        };

        let mut block_hash = latest_block_in_index.block_hash;
        debug!("Latest block in index: {}", &block_hash);
        let mut blocks_with_missing_payloads = vec![];

        loop {
            let block = self
                .get_block_header(&block_hash)
                .await?
                .ok_or(CriticalBlockPoolError::PreviousBlockNotFound(block_hash))?;

            let prev_payload_exists = self
                .execution_payload_provider
                .is_stored_in_reth(&block.evm_block_hash);

            // Found a block with a payload or reached the genesis block
            if prev_payload_exists || block.height <= 1 {
                break;
            }

            block_hash = block.previous_block_hash;
            debug!(
                "Found block with missing payload: {} {} {}",
                &block.block_hash, &block.height, &block.evm_block_hash
            );
            blocks_with_missing_payloads.push(block);
        }

        if blocks_with_missing_payloads.is_empty() {
            debug!("No missing payloads found");
            return Ok(());
        }

        // The last block in the list is the oldest block with a missing payload
        while let Some(block) = blocks_with_missing_payloads.pop() {
            debug!(
                "Repairing a missing payload for the block {:?}",
                block.block_hash
            );
            self.validate_and_submit_reth_payload(
                &block,
                reth_service.clone(),
                Arc::clone(&gossip_data_handler),
            )
            .await?;
        }

        Ok(())
    }

    /// Process a block with provided BlockTransactions.
    ///
    /// This method handles:
    /// - Block status validation
    /// - Parent block resolution (caches txs if block becomes orphan)
    /// - Mempool synchronization (inserting txs for validation service)
    /// - Block discovery processing
    /// - Cleanup and notifications
    #[instrument(
        skip_all,
        target = "BlockPool",
        fields(block.hash = ?block.header().block_hash, block.height = block.header().height),
    )]
    pub(crate) async fn process_block(
        &self,
        block: Arc<SealedBlock>,
        skip_validation_for_fast_track: bool,
    ) -> Result<ProcessBlockResult, BlockPoolError> {
        let block_hash = block.header().block_hash;
        let block_height = block.header().height;

        check_block_status(&self.block_status_provider, block_hash, block_height)?;

        let Some(maybe_evicted_or_updated) = self
            .blocks_cache
            .add_block_unless_processing(Arc::clone(&block), skip_validation_for_fast_track)
            .await
        else {
            warn!(
                "Block pool: Block {:?} is already being processed or fast-tracked, skipping",
                block_hash
            );
            crate::metrics::record_block_pool_rejection("already_processed");
            return Err(BlockPoolError::Advisory(
                AdvisoryBlockPoolError::AlreadyProcessed(block_hash),
            ));
        };

        if let Some((evicted_hash, _)) = maybe_evicted_or_updated {
            let is_evicted = evicted_hash != block_hash;
            if is_evicted {
                warn!("Block {evicted_hash:?} has been evicted from BlockPool cache");
            }
        }

        debug!(
            "Block pool: Processing block {:?} (height {})",
            block_hash, block_height,
        );

        let current_block_height = block_height;
        let prev_block_hash = block.header().previous_block_hash;
        let current_block_hash = block_hash;

        let previous_block_status = self
            .block_status_provider
            .block_status(block_height.saturating_sub(1), &prev_block_hash);

        debug!(
            "Previous block status for the parent block of the block {:?}: {:?}: {:?}",
            current_block_hash, prev_block_hash, previous_block_status
        );

        if previous_block_status.is_a_part_of_pruned_fork() {
            error!(
                "Block pool: Parent block ({:?}) for block {:?} is a part of a pruned fork, removing block from the pool",
                prev_block_hash, current_block_hash
            );
            self.blocks_cache
                .remove_block(
                    &block_hash,
                    BlockRemovalReason::FailedToProcess(FailureReason::ParentIsAPartOfAPrunedFork),
                )
                .await;
            let err = CriticalBlockPoolError::ForkedBlock(block.header().block_hash);
            self.sync_state
                .record_block_processing_error(err.to_string());
            crate::metrics::record_block_pool_rejection("part_of_pruned_fork");
            return Err(err.into());
        }

        if !previous_block_status.is_in_tree() {
            // For orphan blocks, we already have ordered transactions from SealedBlock
            let block_transactions = block.transactions();

            self.blocks_cache
                .change_block_processing_status(block_hash, false)
                .await;

            // Cache transactions for this orphan block so they're available when reprocessed
            let txs_to_cache: Vec<IrysTransactionResponse> = block_transactions
                .all_data_txs()
                .map(|tx| IrysTransactionResponse::Storage(tx.clone()))
                .chain(
                    block_transactions
                        .all_system_txs()
                        .map(|tx| IrysTransactionResponse::Commitment(tx.clone())),
                )
                .collect();
            if !txs_to_cache.is_empty() {
                debug!(
                    "Caching {} transactions for orphan block {:?}",
                    txs_to_cache.len(),
                    current_block_hash
                );
                self.blocks_cache
                    .add_txs_for_block(current_block_hash, txs_to_cache)
                    .await;
            }

            debug!(
                "Parent block for block {:?} is not found in the db",
                current_block_hash
            );

            let is_already_in_cache = self.blocks_cache.contains_block(&prev_block_hash).await;

            if is_already_in_cache {
                // Route through the shared dedup/cooldown helper so an orphan-child
                // storm against one parked parent cannot bypass the per-block
                // reprocess cooldown. Prior shape emitted `AttemptReprocessingBlock`
                // raw on every child arrival until the parent's `is_processing`
                // flag flipped, defeating the rate guard that `dedup_status_for_gossip`
                // enforces for the gossip path.
                let parent_height = current_block_height.saturating_sub(1);
                self.dedup_and_maybe_emit_reprocess(&prev_block_hash, parent_height)
                    .await;
                return Ok(ProcessBlockResult::ParentAlreadyInCache);
            } else {
                debug!(
                    "Parent block for block {:?} is not in the cache either",
                    current_block_hash
                );
            }

            let canonical_height = self.block_status_provider.canonical_height();

            if current_block_height > canonical_height + BACKFILL_DEPTH {
                // IMPORTANT! If the node is just processing blocks slower than the network, the sync service should catch it up eventually.
                warn!(
                    "Block pool: The block {:?} (height {}) is too far ahead of the latest canonical block (height {}). This might indicate a potential issue.",
                    current_block_hash, current_block_height, canonical_height
                );

                return Ok(ProcessBlockResult::ParentTooFarAhead);
            }

            debug!(
                "Requesting parent block {:?} for block {:?} from the network",
                prev_block_hash, current_block_hash
            );
            // Use the sync service to request parent block (fire and forget)
            if let Err(send_err) =
                self.sync_service_sender
                    .send(SyncChainServiceMessage::RequestBlockFromTheNetwork {
                        block_hash: prev_block_hash,
                        response: None,
                    })
            {
                error!(
                    "BlockPool: Failed to send RequestBlockFromTheNetwork message: {:?}",
                    send_err
                );
                return Ok(ProcessBlockResult::ParentRequestFailed);
            } else {
                debug!(
                    "Block pool: Requested parent block {:?} for block {:?} from the network",
                    prev_block_hash, current_block_hash
                );
                return Ok(ProcessBlockResult::ParentRequested);
            }
        }

        if skip_validation_for_fast_track {
            // Preemptively handle reth payload for the trusted sync path
            if let Err(err) = Self::pull_and_seal_execution_payload(
                &self.execution_payload_provider,
                &self.sync_service_sender,
                block.header().evm_block_hash,
                skip_validation_for_fast_track,
                None,
            )
            .await
            {
                error!(
                    "Block pool: Reth payload fetching error for block {:?}: {:?}. Removing block from the pool",
                    block_hash, err
                );
                self.blocks_cache
                    .remove_block(
                        &block_hash,
                        BlockRemovalReason::FailedToProcess(
                            FailureReason::WasNotAbleToFetchRethPayload,
                        ),
                    )
                    .await;
                self.sync_state
                    .record_block_processing_error(err.to_string());
                crate::metrics::record_block_pool_rejection("reth_payload_unavailable");
                return Err(CriticalBlockPoolError::BlockError(err.to_string()).into());
            }
        }

        info!(
            "Found parent block for block {:?}, checking if tree has enough capacity",
            current_block_hash
        );

        // The height is untrusted until checked against the parent. The parent-height rule is
        // checked before the capacity wait. Prevalidation enforces the same rule
        // (`height_is_valid`), so no valid block is affected. A parent that is only in the index
        // (finalized) was looked up by `height - 1`, so it matches by construction.
        let parent_height = self
            .block_status_provider
            .block_tree_read_guard()
            .read()
            .get_block(&prev_block_hash)
            .map(|parent| parent.height);
        if let Some(parent_height) = parent_height
            && block_height != parent_height.saturating_add(1)
        {
            warn!(
                "Block pool: block {:?} has height {} but its parent {:?} has height {}, removing block from the pool",
                current_block_hash, block_height, prev_block_hash, parent_height
            );
            self.blocks_cache
                .remove_block(
                    &block_hash,
                    BlockRemovalReason::FailedToProcess(FailureReason::BlockPrevalidationFailed),
                )
                .await;
            let err = CriticalBlockPoolError::BlockError(format!(
                "Block {:?} height {} does not follow parent height {}",
                current_block_hash, block_height, parent_height
            ));
            self.sync_state
                .record_block_processing_error(err.to_string());
            crate::metrics::record_block_pool_rejection("height_mismatch");
            return Err(err.into());
        }

        self.block_status_provider
            .wait_for_block_tree_can_process_height(block_height)
            .await;

        // Transactions are already ordered in SealedBlock
        let block_transactions = block.transactions();

        debug!(
            "Block pool: Processing block {:?} with {} submit, {} publish, {} commitment txs",
            current_block_hash,
            block_transactions.get_ledger_txs(DataLedger::Submit).len(),
            block_transactions.get_ledger_txs(DataLedger::Publish).len(),
            block_transactions
                .get_ledger_system_txs(SystemLedger::Commitment)
                .len()
        );

        // Spawn mempool ingestion in the background - validation no longer needs
        // transactions to be in the mempool, but the mempool lifecycle still saves them to DB.
        {
            let mempool = self.mempool.clone();
            let block_transactions = Arc::clone(block_transactions);
            self.runtime_handle.spawn(async move {
                for commitment_tx in
                    block_transactions.get_ledger_system_txs(SystemLedger::Commitment)
                {
                    if let Err(err) = mempool
                        .handle_commitment_transaction_ingress_gossip(commitment_tx.clone())
                        .await
                        && !matches!(err, TxIngressError::Skipped) {
                            warn!(
                                "Block pool: Failed to insert commitment tx {} into mempool for block {:?}: {:?}",
                                commitment_tx.id(), current_block_hash, err
                            );
                        }
                }
                for data_tx in block_transactions.all_data_txs() {
                    if let Err(err) = mempool
                        .handle_data_transaction_ingress_gossip(data_tx.clone())
                        .await
                        && !matches!(err, TxIngressError::Skipped) {
                            warn!(
                                "Block pool: Failed to insert data tx {} into mempool for block {:?}: {:?}",
                                data_tx.id, current_block_hash, err
                            );
                        }
                }
            });
        }

        if let Err(block_discovery_error) = self
            .block_discovery
            .handle_block(Arc::clone(&block), skip_validation_for_fast_track)
            .await
        {
            // Cache poisoning is unrecoverable; surface as critical so the
            // service can escalate. `ParentNotInCache` is a local
            // prune/reorg race — the peer is innocent — so it gets its own
            // non-penalising variant. Internal verifier failures (e.g. a
            // panic propagating through spawn_blocking) MUST NOT be peer-
            // attributed either: the peer's block may have been valid; we
            // simply couldn't verify it locally. All remaining variants are
            // genuine consensus rejections and route to `BlockError`.
            if let BlockDiscoveryError::BlockValidationError(pre_err) = &block_discovery_error {
                // Single dispatch table for prevalidation-error handling. Two
                // variants short-circuit ahead of the class-based match because
                // their action differs from the rest of their class
                // (`CachePoisoned` is a NodeFault but takes the graceful
                // shutdown path; `ParentNotInCache` is SoftInternal but evicts
                // from cache so a re-pull can fix it). All other dispatch
                // happens via `classify()` to avoid duplicating the
                // variant-classification table from `block_validation.rs` —
                // adding a new `PreValidationError` variant only needs
                // updating `classify()`, and the `ErrorClass` match here stays
                // exhaustive automatically (3 fixed variants, no `_`).
                if let PreValidationError::CachePoisoned { .. } = pre_err {
                    // Cache poisoning is unrecoverable (RwLock poisoned by a
                    // prior panic); retry will hit the same poison. Surface
                    // as critical so the service can escalate via the
                    // well-tested `FatalCacheCorruption` graceful-shutdown
                    // path rather than the generic node-fault panic.
                    error!(
                        block.hash = ?block_hash,
                        error = ?pre_err,
                        "Block pool: fatal block-tree cache corruption; cannot continue"
                    );
                    self.blocks_cache
                        .remove_block(
                            &block_hash,
                            BlockRemovalReason::FailedToProcess(
                                FailureReason::BlockPrevalidationFailed,
                            ),
                        )
                        .await;
                    self.sync_state
                        .record_block_processing_error(pre_err.to_string());
                    crate::metrics::record_block_pool_rejection("fatal_cache_corruption");
                    return Err(
                        CriticalBlockPoolError::FatalCacheCorruption(pre_err.to_string()).into(),
                    );
                }

                if let PreValidationError::ParentNotInCache { .. } = pre_err {
                    // Parent missing from the in-memory block-tree cache due
                    // to a local prune/reorg race. Peer is innocent. Evict
                    // this block from cache so a re-pull (driven by a child
                    // arriving and orphan-resolving) can re-stitch the chain;
                    // unlike the generic SoftInternal path we do NOT park it
                    // in cache, because nothing local will re-invoke
                    // process_block on it.
                    warn!(
                        block.hash = ?block_hash,
                        error = ?pre_err,
                        "Block pool: parent block not in cache (local prune/reorg race; peer not at fault)"
                    );
                    self.blocks_cache
                        .remove_block(
                            &block_hash,
                            BlockRemovalReason::FailedToProcess(
                                FailureReason::BlockPrevalidationFailed,
                            ),
                        )
                        .await;
                    self.sync_state
                        .record_block_processing_error(pre_err.to_string());
                    crate::metrics::record_block_pool_rejection("parent_not_in_cache");
                    return Err(
                        CriticalBlockPoolError::ParentNotInCache(pre_err.to_string()).into(),
                    );
                }

                // Exhaustive match — no `_` wildcard. If `ErrorClass` gains a
                // new variant the compiler forces us to decide the dispatch
                // here rather than silently peer-attributing a local fault
                // (or vice versa).
                match pre_err.classify() {
                    ErrorClass::NodeFault => {
                        // Node fault (verifier panic, DB I/O, local arithmetic
                        // bug, internal channel dead, OS clock failure, local
                        // cache mutation failure): the fault is in this node,
                        // not the peer's block. Retrying will hit the same
                        // fault. Panic so `setup_panic_hook` converts to a
                        // graceful SIGINT and the supervisor restarts the node
                        // clean. Same never-mislabel rationale as the VDF
                        // stall watchdog: a node fault tells us nothing about
                        // block validity, and either misclassification forks
                        // us off the network.
                        panic!(
                            "block pool: prevalidation hit a node fault (block={:?}, error={}); aborting node — see PreValidationError::is_node_fault for rationale",
                            block_hash, pre_err
                        );
                    }
                    ErrorClass::SoftInternal => {
                        error!(
                            block.hash = ?block_hash,
                            error = ?pre_err,
                            "Block pool: internal prevalidation failure (not peer-attributed); block validity is unknown, keeping in cache for retry"
                        );
                        // Keep the block in cache and clear `is_processing` so the next
                        // gossip arrival (or orphan-resolve when a child arrives) re-runs
                        // prevalidation. Removing would force a refetch round-trip even
                        // though our local state is intact — the verifier crashed in an
                        // isolated spawn_blocking thread, not in shared state.
                        self.blocks_cache
                            .change_block_processing_status(block_hash, false)
                            .await;
                        self.sync_state
                            .record_block_processing_error(pre_err.to_string());
                        crate::metrics::record_block_pool_rejection(
                            "internal_prevalidation_failure",
                        );
                        // Route through `Advisory` so `GossipError::is_advisory()`
                        // returns true and chain-sync's eviction (chain_sync.rs:461)
                        // is skipped — the block stays in cache for the next
                        // gossip arrival or orphan-resolve to retry. The intent
                        // here was always "keep cached + clear is_processing",
                        // but returning `Critical` defeated it via chain-sync's
                        // non-advisory eviction path.
                        return Err(BlockPoolError::Advisory(
                            AdvisoryBlockPoolError::TransientInternal(pre_err.to_string()),
                        ));
                    }
                    // Consensus rejection: peer's block is genuinely invalid.
                    // Fall through to the outer error/remove/return path so
                    // the existing `BlockError` reporting (which logs the
                    // full `block_discovery_error`, not just `pre_err`)
                    // remains the single point that handles peer-attributed
                    // failures across all `BlockDiscoveryError` variants.
                    ErrorClass::Consensus => {}
                }
            }

            error!(
                "Block pool: Block validation error for block {:?}: {:?}. Removing block from the pool",
                block_hash, block_discovery_error
            );
            self.blocks_cache
                .remove_block(
                    &block_hash,
                    BlockRemovalReason::FailedToProcess(FailureReason::BlockPrevalidationFailed),
                )
                .await;
            self.sync_state
                .record_block_processing_error(block_discovery_error.to_string());
            crate::metrics::record_block_pool_rejection("block_validation_error");
            return Err(
                CriticalBlockPoolError::BlockError(block_discovery_error.to_string()).into(),
            );
        }

        info!(
            "Block pool: Block {:?} has been processed",
            current_block_hash
        );

        if !skip_validation_for_fast_track {
            self.pull_and_seal_execution_payload_in_background(
                block.header().evm_block_hash,
                skip_validation_for_fast_track,
            );
        }

        debug!(
            "Block pool: Marking block {:?} as processed",
            current_block_hash
        );
        self.sync_state
            .mark_processed(current_block_height as usize);
        self.sync_state
            .record_successful_block_processing(current_block_hash);
        self.blocks_cache
            .remove_block(&block_hash, BlockRemovalReason::SuccessfullyProcessed)
            .await;

        debug!(
            "Block pool: Notifying sync service to process orphaned ancestors of block {:?}",
            current_block_hash
        );
        if let Err(send_err) =
            self.sync_service_sender
                .send(SyncChainServiceMessage::BlockProcessedByThePool {
                    block_hash: current_block_hash,
                    response: None,
                })
        {
            error!(
                "Block pool: Failed to send BlockProcessedByThePool message: {:?}",
                send_err
            );
        }

        Ok(ProcessBlockResult::Processed)
    }

    pub(crate) async fn pull_and_seal_execution_payload(
        execution_payload_provider: &ExecutionPayloadCache,
        sync_service_sender: &mpsc::UnboundedSender<SyncChainServiceMessage>,
        evm_block_hash: EvmBlockHash,
        use_trusted_peers_only: bool,
        gossip_data_handler: Option<Arc<GossipDataHandler<M, B>>>,
    ) -> GossipResult<()> {
        debug!(
            "Block pool: Forcing handling of execution payload for EVM block hash: {:?}",
            evm_block_hash
        );
        let (response_sender, response_receiver) = oneshot::channel();

        if !execution_payload_provider
            .is_payload_in_cache(&evm_block_hash)
            .await
        {
            debug!(
                "BlockPool: Execution payload for EVM block hash {:?} is not in cache, requesting from the network",
                evm_block_hash
            );

            if let Some(gossip_data_handler) = gossip_data_handler {
                let result = gossip_data_handler
                    .pull_and_add_execution_payload_to_cache(evm_block_hash, use_trusted_peers_only)
                    .await;
                if let Err(e) = response_sender.send(result) {
                    let err_text = format!(
                        "BlockPool: Failed to send response from pull_and_add_execution_payload_to_cache: {:?}",
                        e
                    );
                    error!(err_text);
                    return Err(GossipError::Internal(InternalGossipError::Unknown(
                        err_text,
                    )));
                }
            } else if let Err(send_err) =
                sync_service_sender.send(SyncChainServiceMessage::PullPayloadFromTheNetwork {
                    evm_block_hash,
                    use_trusted_peers_only,
                    response: response_sender,
                })
            {
                let err_text = format!(
                    "BlockPool: Failed to send PullPayloadFromTheNetwork message: {:?}",
                    send_err
                );
                error!(err_text);
                return Err(GossipError::Internal(InternalGossipError::Unknown(
                    err_text,
                )));
            }

            response_receiver.await.map_err(|recv_err| {
                let err_text = format!(
                    "BlockPool: Failed to receive response from PullPayloadFromTheNetwork: {:?}",
                    recv_err
                );
                error!(err_text);
                GossipError::Internal(InternalGossipError::Unknown(err_text))
            })?
        } else {
            debug!(
                "BlockPool: Payload for EVM block hash {:?} is already in cache, no need to request",
                evm_block_hash
            );
            Ok(())
        }
    }

    /// Requests the execution payload for the given EVM block hash if it is not already stored
    /// locally. After that, it waits for the payload to arrive and broadcasts it.
    /// This function spawns a new task to fire the request without waiting for the response.
    pub(crate) fn pull_and_seal_execution_payload_in_background(
        &self,
        evm_block_hash: B256,
        use_trusted_peers_only: bool,
    ) {
        debug!(
            "Block pool: Handling execution payload for EVM block hash: {:?}",
            evm_block_hash
        );
        let execution_payload_provider = self.execution_payload_provider.clone();
        let gossip_broadcast_sender = self.service_senders.gossip_broadcast.clone();
        let chain_sync_sender = self.sync_service_sender.clone();
        self.runtime_handle.spawn(async move {
            match Self::pull_and_seal_execution_payload(
                &execution_payload_provider,
                &chain_sync_sender,
                evm_block_hash,
                use_trusted_peers_only,
                None,
            )
            .await
            {
                Ok(()) => {
                    let gossip_payload = execution_payload_provider
                        .get_sealed_block_from_cache(&evm_block_hash)
                        .await
                        .map(GossipBroadcastMessageV2::from);

                    if let Some(payload) = gossip_payload {
                        if let Err(err) = gossip_broadcast_sender.send_traced(payload) {
                            error!(
                                "Block pool: Failed to broadcast execution payload for EVM block hash {:?}: {:?}",
                                evm_block_hash, err
                            );
                        } else {
                            debug!(
                                "Block pool: Broadcasted execution payload for EVM block hash {:?}",
                                evm_block_hash
                            );
                        }
                    }
                }
                Err(err) => {
                    error!(
                        "Block pool: Failed to handle execution payload for EVM block hash {:?}: {:?}",
                        evm_block_hash, err
                    );
                }
            }
        });
    }

    pub(crate) async fn is_block_requested(&self, block_hash: &BlockHash) -> bool {
        self.blocks_cache.is_block_requested(block_hash).await
    }

    /// Classify a gossip-arrived (or periodic-sync-pulled) block for
    /// dedup purposes. Splits the prior boolean predicate into an
    /// explicit state machine — see [`BlockDedupStatus`] — so callers
    /// can act on the parked-but-out-of-cooldown case rather than
    /// silently skipping a parked tip block whose only recovery path
    /// would otherwise be LRU eviction (the parked-tip-stall hazard).
    ///
    /// Returning [`BlockDedupStatus::ParkedReadyForRetry`] has the side
    /// effect of stamping the entry's `last_reprocess_at` to the
    /// current monotonic time; a concurrent caller observing the same
    /// entry will therefore see [`BlockDedupStatus::ParkedCoolingDown`]
    /// for `REPROCESSING_COOLDOWN` before another retry is allowed.
    /// This is what prevents a gossip storm from amplifying into a
    /// reprocessing storm (the inner `process_block` `is_processing`
    /// check also dedups concurrent reprocesses, but only after the
    /// expensive send + spawn round-trip).
    pub(crate) async fn dedup_status_for_gossip(
        &self,
        block_hash: &BlockHash,
        block_height: u64,
    ) -> BlockDedupStatus {
        // Cache-resident entries (actively processing or parked after
        // SoftInternal failure) take priority over the block-status
        // provider: the block has already started traversing
        // `process_block`, regardless of whether it has reached the
        // tree yet.
        if let Some(status) = self
            .blocks_cache
            .cache_dedup_status(block_hash, Instant::now())
            .await
        {
            return status;
        }
        let status = self
            .block_status_provider
            .block_status(block_height, block_hash);
        // Full "already-known locally" predicate: gossip handlers must not
        // re-enter `process_block` for any block whose status we've already
        // determined. The union covers two disjoint sets:
        //   - `is_in_tree()` -> InTreePendingValidation |
        //     ProcessedButCanBeReorganized | Finalized (in-memory tree, or
        //     migrated into the index)
        //   - `is_a_part_of_pruned_fork()` -> PartOfAPrunedFork (known to the
        //     index at this height under a different canonical hash; would
        //     re-classify as pruned on every gossip cycle if not short-
        //     circuited here)
        // Only `NotProcessed` returns Fresh — the one variant where
        // `process_block` legitimately needs to run.
        if status.is_in_tree() || status.is_a_part_of_pruned_fork() {
            BlockDedupStatus::KnownInFlight
        } else {
            BlockDedupStatus::Fresh
        }
    }

    /// Gossip-handler entry point that combines the dedup classification
    /// with the side-effecting reprocess emit. Returns `true` when the
    /// caller should skip the gossip arrival (already known) and `false`
    /// only when the block is fresh and `process_block` should run.
    ///
    /// For [`BlockDedupStatus::ParkedReadyForRetry`] this sends an
    /// `AttemptReprocessingBlock(hash)` to the chain-sync service —
    /// the same recovery message used when a child arrives — so a
    /// parked tip block (which has no child to trigger its
    /// orphan-resolve) recovers from honest gossip re-arrivals or
    /// periodic-sync re-pulls instead of waiting for LRU eviction.
    pub(crate) async fn dedup_and_maybe_emit_reprocess(
        &self,
        block_hash: &BlockHash,
        block_height: u64,
    ) -> bool {
        match self.dedup_status_for_gossip(block_hash, block_height).await {
            BlockDedupStatus::Fresh => false,
            BlockDedupStatus::KnownInFlight | BlockDedupStatus::ParkedCoolingDown => true,
            BlockDedupStatus::ParkedReadyForRetry => {
                debug!(
                    block.hash = ?block_hash,
                    block.height = block_height,
                    "Block pool: re-emitting AttemptReprocessingBlock for parked SoftInternal block (gossip-driven recovery)"
                );
                match self.sync_service_sender.send(
                    SyncChainServiceMessage::AttemptReprocessingBlock(*block_hash),
                ) {
                    Ok(()) => crate::metrics::record_block_pool_orphan_retry(),
                    Err(err) => error!(
                        "Block pool: failed to send AttemptReprocessingBlock for parked block {:?}: {:?}",
                        block_hash, err
                    ),
                }
                true
            }
        }
    }

    /// Inserts an execution payload into the internal cache so that it can be
    /// retrieved by the [`irys_domain::execution_payload_cache::RethBlockProvider`].
    pub async fn add_execution_payload_to_cache(
        &self,
        sealed_block: reth::primitives::SealedBlock<reth_ethereum_primitives::Block>,
    ) -> Result<(), PayloadBodyMismatchError> {
        self.execution_payload_provider
            .add_payload_to_cache(sealed_block)
            .await
    }

    pub async fn get_block_header(
        &self,
        block_hash: &BlockHash,
    ) -> Result<Option<Arc<IrysBlockHeader>>, BlockPoolError> {
        if let Some(cached) = self.blocks_cache.get_block_cloned(block_hash).await {
            return Ok(Some(Arc::clone(cached.block.header())));
        }

        if let Some(sealed) = self.blocks_cache.get_recently_processed(block_hash).await {
            return Ok(Some(Arc::clone(sealed.header())));
        }

        irys_actors::block_tree_service::get_block_header(
            self.block_status_provider.block_tree_read_guard(),
            &self.db,
            *block_hash,
            true,
        )
        .map_err(|db_error| {
            CriticalBlockPoolError::DatabaseError(format!("block_hash={block_hash}: {db_error:?}"))
                .into()
        })
        .map(|block| block.map(Arc::new))
    }

    pub async fn get_cached_block_body(&self, block_hash: &BlockHash) -> Option<Arc<BlockBody>> {
        if let Some(cached) = self.blocks_cache.get_block_cloned(block_hash).await {
            return Some(Arc::new(cached.block.to_block_body()));
        }

        if let Some(sealed) = self.blocks_cache.get_recently_processed(block_hash).await {
            return Some(Arc::new(sealed.to_block_body()));
        }

        None
    }

    /// Get orphaned block by parent hash - for orphan block processing
    pub(crate) async fn get_orphaned_blocks_by_parent(
        &self,
        parent_hash: &BlockHash,
    ) -> Option<Vec<CachedBlock>> {
        let orphaned_hashes = self
            .blocks_cache
            .orphaned_blocks_for_parent(parent_hash)
            .await;

        if let Some(hashes) = orphaned_hashes {
            let mut orphaned_blocks = Vec::new();
            for hash in hashes {
                if let Some(block) = self.blocks_cache.get_block_cloned(&hash).await {
                    orphaned_blocks.push(block);
                }
            }
            Some(orphaned_blocks)
        } else {
            None
        }
    }

    /// Check if parent hash exists in block cache - for orphan block processing
    pub async fn contains_block(&self, block_hash: &BlockHash) -> bool {
        self.blocks_cache.contains_block(block_hash).await
    }

    /// True when this node already holds the block: in the in-flight cache
    /// (including a parked orphan), recently processed, or in the block tree.
    ///
    /// The seen cache is the broadcast-exclusion set, so a hash can be
    /// recorded before the body lands. A seen-skip must not use this alone:
    /// a parked cache entry is held but is not making progress. See
    /// [`Self::is_block_parked`].
    pub async fn is_block_known_locally(&self, block_hash: &BlockHash) -> bool {
        if self.blocks_cache.contains_block(block_hash).await {
            return true;
        }
        if self
            .blocks_cache
            .contains_recently_processed(block_hash)
            .await
        {
            return true;
        }
        self.block_status_provider.is_block_in_the_tree(block_hash)
    }

    pub async fn is_block_processing(&self, block_hash: &BlockHash) -> bool {
        self.blocks_cache.is_block_processing(block_hash).await
    }

    /// In the pool cache, not processing, and not held in the tree or the
    /// recently-processed cache.
    ///
    /// Side-effect free: does not stamp the reprocess cooldown. A seen-skip
    /// must let this case through so `dedup_and_maybe_emit_reprocess` can
    /// re-emit `AttemptReprocessingBlock` once that cooldown has elapsed.
    pub(crate) async fn is_block_parked(&self, block_hash: &BlockHash) -> bool {
        if !self.blocks_cache.contains_block(block_hash).await {
            return false;
        }
        if self.blocks_cache.is_block_processing(block_hash).await {
            return false;
        }
        if self
            .blocks_cache
            .contains_recently_processed(block_hash)
            .await
        {
            return false;
        }
        !self.block_status_provider.is_block_in_the_tree(block_hash)
    }

    /// Mark the block as requested - for orphan block processing
    pub(crate) async fn mark_block_as_requested(&self, block_hash: BlockHash) {
        self.blocks_cache.mark_block_as_requested(block_hash).await;
    }

    /// Remove requested block - for orphan block processing
    pub(crate) async fn remove_requested_block(&self, block_hash: &BlockHash) {
        self.blocks_cache.remove_requested_block(block_hash).await;
    }

    /// Remove block from cache - for orphan block processing.
    ///
    /// Test-only: remove unconditionally. Production uses
    /// [`Self::remove_block_from_cache_unless_known_locally`] so a block stored
    /// by another path is not evicted.
    #[cfg(test)]
    pub(crate) async fn remove_block_from_cache(
        &self,
        block_hash: &BlockHash,
        reason: BlockRemovalReason,
    ) {
        self.blocks_cache.remove_block(block_hash, reason).await;
        // Remove associated transactions as well
        self.blocks_cache.take_txs_for_block(block_hash).await;
    }

    /// Remove the cache entry only when the block is not known locally.
    ///
    /// The cache check uses the same sets as [`Self::is_block_known_locally`]:
    /// `blocks`, `recently_processed`, and the block tree. The two cache
    /// checks and the remove share one write lock, so a store that arrives
    /// after a failed pull and before this call keeps the block. The block
    /// tree is a separate lock. A tree-only block is not a cache entry, so
    /// it is checked first, and this method does not hold the cache lock
    /// across that read.
    pub(crate) async fn remove_block_from_cache_unless_known_locally(
        &self,
        block_hash: &BlockHash,
        reason: BlockRemovalReason,
    ) {
        if self.block_status_provider.is_block_in_the_tree(block_hash) {
            return;
        }
        self.blocks_cache
            .remove_block_unless_cached(block_hash, reason)
            .await;
    }

    /// Take cached transactions for a block (removes them from cache).
    /// Used by GossipDataHandler for network-enabled tx fetching.
    pub async fn take_cached_txs_for_block(
        &self,
        block_hash: &BlockHash,
    ) -> Vec<IrysTransactionResponse> {
        self.blocks_cache.take_txs_for_block(block_hash).await
    }

    /// Get a cached block header by hash.
    /// Used by GossipDataHandler for network-enabled tx fetching.
    pub(crate) async fn get_cached_block(&self, block_hash: &BlockHash) -> Option<CachedBlock> {
        self.blocks_cache.get_block_cloned(block_hash).await
    }

    /// Test-only: insert a block directly into the internal cache, then set
    /// its `is_processing` flag. Lets tests exercise the parked-block
    /// (`is_processing = false`) branch of `is_block_processing_or_processed`
    /// without driving the full `process_block` flow.
    #[cfg(test)]
    pub(crate) async fn test_insert_block_into_cache(
        &self,
        block: Arc<SealedBlock>,
        is_processing: bool,
    ) {
        let block_hash = block.header().block_hash;
        self.blocks_cache.add_block(block, false).await;
        self.blocks_cache
            .change_block_processing_status(block_hash, is_processing)
            .await;
    }
}

fn check_block_status(
    block_status_provider: &BlockStatusProvider,
    block_hash: BlockHash,
    block_height: u64,
) -> Result<(), BlockPoolError> {
    let block_status = block_status_provider.block_status(block_height, &block_hash);

    match block_status {
        BlockStatus::NotProcessed => Ok(()),
        BlockStatus::InTreePendingValidation => {
            debug!(
                "Block pool: Block {:?} (height {}) is already in tree pending validation",
                block_hash, block_height,
            );
            crate::metrics::record_block_pool_rejection("already_processed");
            Err(BlockPoolError::Advisory(
                AdvisoryBlockPoolError::AlreadyProcessed(block_hash),
            ))
        }
        BlockStatus::ProcessedButCanBeReorganized => {
            debug!(
                "Block pool: Block {:?} (height {}) is already processed",
                block_hash, block_height,
            );
            crate::metrics::record_block_pool_rejection("already_processed");
            Err(BlockPoolError::Advisory(
                AdvisoryBlockPoolError::AlreadyProcessed(block_hash),
            ))
        }
        BlockStatus::Finalized => {
            debug!(
                "Block pool: Block at height {} is finalized and cannot be reorganized (Tried to process block {:?})",
                block_height, block_hash,
            );
            crate::metrics::record_block_pool_rejection("try_reprocess_finalized");
            Err(CriticalBlockPoolError::TryingToReprocessFinalizedBlock(block_hash).into())
        }
        BlockStatus::PartOfAPrunedFork => {
            debug!(
                "Block pool: Block {:?} (height {}) is part of a pruned fork",
                block_hash, block_height,
            );
            crate::metrics::record_block_pool_rejection("part_of_pruned_fork");
            Err(CriticalBlockPoolError::ForkedBlock(block_hash).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::{DataTransactionHeader, IrysBlockHeaderV1, SystemLedger};
    use std::sync::Arc;

    /// Helper to create a test data transaction with proper signature
    fn make_test_data_tx() -> DataTransactionHeader {
        use irys_types::{DataTransactionHeader, IrysTransactionCommon as _, NodeConfig};

        let config = NodeConfig::testing();
        let signer = config.signer();
        let consensus = config.consensus_config();

        // Create transaction and sign it properly
        let tx = DataTransactionHeader::new(&consensus);
        tx.sign(&signer).expect("Failed to sign test transaction")
    }

    fn make_sealed_block(
        parent_hash: BlockHash,
        height: u64,
        mut body: BlockBody,
    ) -> Arc<SealedBlock> {
        use irys_types::{DataTransactionLedger, H256List, SystemTransactionLedger};

        // Build data_ledgers based on body content
        let mut data_ledgers = vec![];
        if !body.data_transactions.is_empty() {
            // For simplicity, put all data transactions in Submit ledger
            let tx_ids: H256List =
                H256List(body.data_transactions.iter().map(|tx| tx.id).collect());
            data_ledgers.push(DataTransactionLedger {
                ledger_id: DataLedger::Submit as u32,
                tx_root: H256::zero(),
                tx_ids,
                total_chunks: body.data_transactions.len() as u64,
                expires: None,
                proofs: None,
                required_proof_count: None,
            });
        }

        // Build system_ledgers based on body content
        let mut system_ledgers = vec![];
        if !body.commitment_transactions.is_empty() {
            let tx_ids: H256List = H256List(
                body.commitment_transactions
                    .iter()
                    .map(irys_types::CommitmentTransaction::id)
                    .collect(),
            );
            system_ledgers.push(SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids,
            });
        }

        let mut header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height,
            previous_block_hash: parent_hash,
            data_ledgers,
            system_ledgers,
            ..IrysBlockHeaderV1::default()
        });
        // Sign the header to get a valid signature and block_hash
        header.test_sign();
        // Ensure body.block_hash matches header.block_hash for consistency
        body.block_hash = header.block_hash();
        Arc::new(SealedBlock::new(header, body).expect("Failed to create SealedBlock"))
    }

    #[test]
    fn add_block_unless_processing_refuses_a_block_already_processing() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xAB);
        let block = make_sealed_block(parent, 10, Default::default());
        let block_hash = block.header().block_hash;

        assert!(
            cache
                .add_block_unless_processing(Arc::clone(&block), false)
                .is_some(),
            "the first arrival inserts the block"
        );
        assert!(
            cache
                .add_block_unless_processing(Arc::clone(&block), false)
                .is_none(),
            "a concurrent arrival must not start a second processing run"
        );

        // A parked block is not processing, so a later arrival may retry it.
        cache.change_block_processing_status(block_hash, false);
        assert!(
            cache
                .add_block_unless_processing(Arc::clone(&block), false)
                .is_some()
        );
    }

    #[test]
    fn add_single_block() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xAA);
        let child1 = make_sealed_block(parent, 10, Default::default());

        cache.add_block(child1.clone(), false);

        // parent -> set contains child1
        let set = cache
            .orphaned_blocks_by_parent
            .get(&parent)
            .expect("parent entry should exist");
        assert!(set.contains(&child1.header().block_hash));

        // child1 present in blocks cache with correct flags
        let cached = cache
            .blocks
            .get(&child1.header().block_hash)
            .expect("child1 should be stored in blocks cache");
        assert!(cached.is_processing);
        assert!(!cached.is_fast_tracking);
    }

    /// `add_block` must preserve `last_reprocess_at` across re-inserts
    /// of the same block hash. The recovery flow for a SoftInternal
    /// parked block is: gossip-driven retry → `dedup_status_for_gossip`
    /// observes `ParkedReadyForRetry` and stamps `last_reprocess_at =
    /// now` → `AttemptReprocessingBlock` fires → `process_block` calls
    /// `add_block` again on the same hash. If `add_block` resets the
    /// stamp to `None`, the 10s `REPROCESSING_COOLDOWN` no longer
    /// survives across the retry: a concurrent gossip arrival during
    /// reprocess would observe `ParkedReadyForRetry` again (because the
    /// stamp is gone) and emit a SECOND reprocess message, reopening the
    /// gossip-storm amplification path the per-block cooldown closed.
    ///
    /// This test pins the carry-forward behaviour. If a future
    /// refactor of `add_block` regresses to `last_reprocess_at: None`,
    /// the assertion fires.
    #[test]
    fn add_block_preserves_last_reprocess_at_across_reinsert() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xDA);
        let block = make_sealed_block(parent, 5, Default::default());
        let block_hash = block.header().block_hash;

        // First insert: production path mints `last_reprocess_at = None`.
        cache.add_block(Arc::clone(&block), false);
        assert!(
            cache.blocks.peek(&block_hash).is_some(),
            "block must be in cache after add_block"
        );
        assert!(
            cache
                .blocks
                .peek(&block_hash)
                .expect("just-inserted")
                .last_reprocess_at
                .is_none(),
            "fresh insert must have no reprocess stamp"
        );

        // Park the entry (is_processing = false) so `cache_dedup_status`
        // takes the parked-block branch and stamps `last_reprocess_at`.
        cache.change_block_processing_status(block_hash, false);

        let stamp_time = Instant::now();
        let status = cache.cache_dedup_status(&block_hash, stamp_time);
        assert!(
            matches!(status, Some(BlockDedupStatus::ParkedReadyForRetry)),
            "parked entry with no prior stamp must classify ReadyForRetry, got {status:?}"
        );
        assert_eq!(
            cache
                .blocks
                .peek(&block_hash)
                .expect("entry must still be present")
                .last_reprocess_at,
            Some(stamp_time),
            "cache_dedup_status must atomically stamp `last_reprocess_at` when returning ReadyForRetry"
        );

        // Re-insert the same block (mirrors `process_block` re-entering
        // `add_block` after `AttemptReprocessingBlock` fires). The new
        // entry must carry the prior stamp forward, NOT reset to None.
        cache.add_block(Arc::clone(&block), false);

        let after_reinsert = cache
            .blocks
            .peek(&block_hash)
            .expect("re-insert must keep entry present");
        assert_eq!(
            after_reinsert.last_reprocess_at,
            Some(stamp_time),
            "add_block re-insert must preserve `last_reprocess_at` so the \
             reprocess cooldown survives across retries — resetting to None would \
             reopen the gossip-storm amplification path"
        );
        assert!(
            after_reinsert.is_processing,
            "re-insert flips is_processing back to true (production semantics)"
        );
    }

    #[test]
    fn add_multiple_sibling_blocks_only_first_cached() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xBB);
        let child1 = make_sealed_block(parent, 11, Default::default());
        let child2 = make_sealed_block(parent, 12, Default::default());

        cache.add_block(child1.clone(), true); // fast track first
        cache.add_block(child2.clone(), false); // second sibling

        let set = cache
            .orphaned_blocks_by_parent
            .get(&parent)
            .expect("parent entry should exist");
        assert!(set.contains(&child1.header().block_hash));
        assert!(set.contains(&child2.header().block_hash));

        // Both sibling blocks should be stored in blocks cache
        assert!(cache.blocks.get(&child1.header().block_hash).is_some());
        assert!(cache.blocks.get(&child2.header().block_hash).is_some());

        // Verify the fast tracking flag for first
        assert!(
            cache
                .blocks
                .get(&child1.header().block_hash)
                .expect("exists")
                .is_fast_tracking
        );
    }

    #[test]
    fn remove_blocks_updates_mappings() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xCC);
        let child1 = make_sealed_block(parent, 20, Default::default());
        let child2 = make_sealed_block(parent, 21, Default::default());
        cache.add_block(child1.clone(), false);
        cache.add_block(child2.clone(), false);

        // Remove first child
        cache.remove_block(
            &child1.header().block_hash,
            &BlockRemovalReason::SuccessfullyProcessed,
        );
        // parent entry still exists because child2 remains
        let set = cache
            .orphaned_blocks_by_parent
            .get(&parent)
            .expect("parent entry should remain");
        assert!(!set.contains(&child1.header().block_hash));
        assert!(set.contains(&child2.header().block_hash));

        // Remove the second child
        cache.remove_block(
            &child2.header().block_hash,
            &BlockRemovalReason::SuccessfullyProcessed,
        );
        // parent entry should now be gone
        assert!(cache.orphaned_blocks_by_parent.get(&parent).is_none());
    }

    #[test]
    fn change_processing_status() {
        let mut cache = BlockCacheInner::new();
        let block = make_sealed_block(BlockHash::repeat_byte(0xDD), 30, Default::default());
        cache.add_block(block.clone(), false);

        assert!(
            cache
                .blocks
                .get(&block.header().block_hash)
                .expect("cached")
                .is_processing
        );

        cache.change_block_processing_status(block.header().block_hash, false);
        assert!(
            !cache
                .blocks
                .get(&block.header().block_hash)
                .expect("cached")
                .is_processing
        );
    }

    #[test]
    fn remove_nonexistent_block_is_noop() {
        let mut cache = BlockCacheInner::new();
        // Attempt to remove block that was never added
        let bogus = BlockHash::repeat_byte(0xEE);
        cache.remove_block(&bogus, &BlockRemovalReason::SuccessfullyProcessed);
        // Ensure internal maps remain empty
        assert!(cache.orphaned_blocks_by_parent.iter().next().is_none());
        assert!(cache.blocks.iter().next().is_none());
    }

    #[test]
    fn remove_single_orphan_removes_parent_entry() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xAB);
        let child = make_sealed_block(parent, 42, Default::default());
        cache.add_block(child.clone(), false);
        // Sanity: parent entry exists
        assert!(cache.orphaned_blocks_by_parent.get(&parent).is_some());
        // Remove only child
        cache.remove_block(
            &child.header().block_hash,
            &BlockRemovalReason::SuccessfullyProcessed,
        );
        // Parent entry should be removed entirely
        assert!(cache.orphaned_blocks_by_parent.get(&parent).is_none());
    }

    #[test]
    fn block_body_storage_and_retrieval() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xFA);

        // Create a non-empty BlockBody with a valid test transaction
        let block_body = BlockBody {
            data_transactions: vec![make_test_data_tx()],
            commitment_transactions: vec![],
            ..Default::default()
        };

        let child1 = make_sealed_block(parent, 100, block_body);
        let block_hash = child1.header().block_hash;

        // Add block with the BlockBody
        cache.add_block(child1, false);

        // Retrieve the cached block
        let cached = cache
            .blocks
            .get(&block_hash)
            .expect("child1 should be stored in blocks cache");

        // Verify block data matches what was inserted
        assert_eq!(cached.block.header().block_hash, block_hash);
        assert_eq!(cached.block.transactions().all_data_txs().count(), 1);
        assert_eq!(
            cached
                .block
                .transactions()
                .get_ledger_system_txs(SystemLedger::Commitment)
                .len(),
            0
        );
    }

    #[test]
    fn block_body_storage_with_default() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xFB);
        let child1 = make_sealed_block(parent, 101, Default::default());

        // Add block with Default::default() BlockBody (as used in existing call sites)
        cache.add_block(child1.clone(), false);

        // Retrieve the cached block
        let cached = cache
            .blocks
            .get(&child1.header().block_hash)
            .expect("child1 should be stored in blocks cache");

        // Verify block data (block_hash will be set to header's block_hash by make_sealed_block)
        assert_eq!(cached.block.header().block_hash, child1.header().block_hash);
        assert_eq!(cached.block.transactions().all_data_txs().count(), 0);
        assert_eq!(
            cached
                .block
                .transactions()
                .get_ledger_system_txs(SystemLedger::Commitment)
                .len(),
            0
        );
    }

    #[test]
    fn order_transactions_matching_header_body() {
        use irys_types::{
            CommitmentTransaction, DataTransactionHeader, IrysTransactionCommon as _, NodeConfig,
            SystemTransactionLedger,
        };

        // Create properly signed transactions
        let config = NodeConfig::testing();
        let signer = config.signer();
        let consensus = config.consensus_config();

        // Create 3 data transactions (2 for submit, 1 for publish) and sign them
        // Make them unique by setting different data_roots
        let mut submit_tx1 = DataTransactionHeader::new(&consensus);
        submit_tx1.data_root = H256::repeat_byte(0x01);
        submit_tx1 = submit_tx1.sign(&signer).expect("Failed to sign");
        let submit_tx_id1 = submit_tx1.id();

        let mut submit_tx2 = DataTransactionHeader::new(&consensus);
        submit_tx2.data_root = H256::repeat_byte(0x02);
        submit_tx2 = submit_tx2.sign(&signer).expect("Failed to sign");
        let submit_tx_id2 = submit_tx2.id();

        // For publish, we'll use submit_tx1 (same transaction can be in multiple ledgers)
        let publish_tx_id1 = submit_tx_id1;

        // Create 1 commitment transaction
        let mut commitment_tx = CommitmentTransaction::new_stake(&consensus, H256::zero());
        commitment_tx = commitment_tx.sign(&signer).expect("Failed to sign");
        let commitment_tx_id1 = commitment_tx.id();

        // Create block header with specific transaction ordering
        let mut header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 50,
            data_ledgers: vec![
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Publish as u32, // Index 0
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![publish_tx_id1]),
                    total_chunks: 1,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Submit as u32, // Index 1
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![submit_tx_id2, submit_tx_id1]), // Note: reversed order
                    total_chunks: 2,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            system_ledgers: vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: irys_types::H256List(vec![commitment_tx_id1]),
            }],
            ..Default::default()
        });
        header.test_sign();

        // Create matching transactions (deliberately in different order than header)
        // Note: submit_tx1 appears in both submit and publish ledgers
        let data_txs = vec![
            submit_tx1.clone(),
            submit_tx2.clone(),
            // publish_tx1 is the same as submit_tx1, so we don't need to add it separately
        ];

        let commitment_txs = vec![commitment_tx];

        // Create BlockBody
        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: data_txs,
            commitment_transactions: commitment_txs,
        };

        // Execute ordering function
        let sealed_block =
            SealedBlock::new(header, body).expect("Should succeed with matching header/body");
        let result = sealed_block.transactions();

        // Verify transaction ordering matches header's ledger ID order
        let submit_txs = result.data_txs.get(&DataLedger::Submit).unwrap();
        assert_eq!(submit_txs.len(), 2);
        assert_eq!(submit_txs[0].id, submit_tx_id2); // First in header order
        assert_eq!(submit_txs[1].id, submit_tx_id1); // Second in header order

        let publish_txs = result.data_txs.get(&DataLedger::Publish).unwrap();
        assert_eq!(publish_txs.len(), 1);
        assert_eq!(publish_txs[0].id, publish_tx_id1);

        let commitment_txs = result.get_ledger_system_txs(SystemLedger::Commitment);
        assert_eq!(commitment_txs.len(), 1);
        assert_eq!(commitment_txs[0].id(), commitment_tx_id1);
    }

    #[test]
    fn order_transactions_header_body_mismatch_missing_tx() {
        use irys_types::{DataTransactionHeader, IrysTransactionCommon as _, NodeConfig};

        // Create properly signed transactions
        let config = NodeConfig::testing();
        let signer = config.signer();
        let consensus = config.consensus_config();

        let mut submit_tx1 = DataTransactionHeader::new(&consensus);
        submit_tx1.data_root = H256::repeat_byte(0x11);
        submit_tx1 = submit_tx1.sign(&signer).expect("Failed to sign");
        let submit_tx_id1 = submit_tx1.id();

        let mut submit_tx2 = DataTransactionHeader::new(&consensus);
        submit_tx2.data_root = H256::repeat_byte(0x12);
        submit_tx2 = submit_tx2.sign(&signer).expect("Failed to sign");
        let submit_tx_id2 = submit_tx2.id();

        // Create block header expecting two submit transactions
        let mut header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 51,
            // Only include Submit ledger at correct index (1)
            // Need to have Publish at index 0 (even if empty) since Submit is at index 1
            data_ledgers: vec![
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Publish as u32,
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![]),
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Submit as u32,
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![submit_tx_id1, submit_tx_id2]),
                    total_chunks: 2,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            system_ledgers: vec![],
            ..Default::default()
        });
        header.test_sign();

        // Create body with only ONE transaction (mismatch - header expects 2)
        let data_txs = vec![submit_tx1];

        let commitment_txs = vec![];

        // Create BlockBody
        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: data_txs,
            commitment_transactions: commitment_txs,
        };

        // Execute ordering function - it should return an error
        let result = SealedBlock::new(header, body);

        // Verify the function returns an error for the mismatch
        assert!(
            result.is_err(),
            "Should return error for header/body mismatch"
        );

        let err = result.unwrap_err();
        let err_msg = err.to_string();

        assert!(err_msg.contains("missing tx"));
    }

    #[test]
    fn order_transactions_header_body_mismatch_wrong_ledger() {
        use irys_types::{DataTransactionHeader, IrysTransactionCommon as _, NodeConfig};

        // Create properly signed transactions
        let config = NodeConfig::testing();
        let signer = config.signer();
        let consensus = config.consensus_config();

        // Create a transaction that we'll claim should be in Submit ledger
        let mut expected_tx = DataTransactionHeader::new(&consensus);
        expected_tx.data_root = H256::repeat_byte(0x13);
        expected_tx = expected_tx.sign(&signer).expect("Failed to sign");
        let expected_tx_id = expected_tx.id();

        // Create a different transaction that we'll actually put in the body
        let mut actual_tx = DataTransactionHeader::new(&consensus);
        actual_tx.data_root = H256::repeat_byte(0x99);
        actual_tx = actual_tx.sign(&signer).expect("Failed to sign");

        // Create block header expecting expected_tx_id in Submit ledger
        let mut header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 52,
            // Need Publish at index 0 (empty) and Submit at index 1
            data_ledgers: vec![
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Publish as u32,
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![]),
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Submit as u32,
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![expected_tx_id]),
                    total_chunks: 1,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            system_ledgers: vec![],
            ..Default::default()
        });
        header.test_sign();

        // Create body with actual_tx that has a different ID than expected
        // (simulating the transaction being missing from expected ledger)
        let data_txs = vec![actual_tx];

        let commitment_txs = vec![];

        // Execute ordering function - since we're providing tx with wrong ID,
        // it gets ignored. We get error for missing tx in Submit.

        // Create BlockBody
        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: data_txs,
            commitment_transactions: commitment_txs,
        };

        let result = SealedBlock::new(header, body);

        // This should return an error because tx_id1 is expected in Submit but not provided
        assert!(
            result.is_err(),
            "Should return error when expected transaction is missing"
        );

        let err = result.unwrap_err();
        let err_msg = err.to_string();

        assert!(err_msg.contains("missing tx"));
    }

    #[test]
    fn order_transactions_commitment_mismatch() {
        use irys_types::{
            CommitmentTransaction, IrysTransactionCommon as _, NodeConfig, SystemTransactionLedger,
        };

        // Create properly signed transactions
        let config = NodeConfig::testing();
        let signer = config.signer();
        let consensus = config.consensus_config();

        // Create two commitment transactions
        let commitment_tx1 = CommitmentTransaction::new_stake(&consensus, H256::repeat_byte(0x41));
        let commitment_tx1 = commitment_tx1.sign(&signer).expect("Failed to sign");
        let commitment_tx_id1 = commitment_tx1.id();

        let commitment_tx2 = CommitmentTransaction::new_stake(&consensus, H256::repeat_byte(0x42));
        let commitment_tx2 = commitment_tx2.sign(&signer).expect("Failed to sign");
        let commitment_tx_id2 = commitment_tx2.id();

        // Create block header expecting two commitment transactions
        let mut header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 53,
            data_ledgers: vec![],
            system_ledgers: vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: irys_types::H256List(vec![commitment_tx_id1, commitment_tx_id2]),
            }],
            ..Default::default()
        });
        header.test_sign();

        // Create body with only ONE commitment transaction (mismatch)
        let data_txs = vec![];
        let commitment_txs = vec![commitment_tx1];

        // Create BlockBody
        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: data_txs,
            commitment_transactions: commitment_txs,
        };

        // Execute ordering function - should return error
        let result = SealedBlock::new(header, body);

        // Verify the function returns an error for the mismatch
        assert!(
            result.is_err(),
            "Should return error for commitment mismatch"
        );

        let err = result.unwrap_err();
        let err_msg = err.to_string();

        assert!(err_msg.contains("missing tx"));
    }

    #[test]
    fn order_transactions_tx_in_both_ledgers() {
        use irys_types::{DataTransactionHeader, IrysTransactionCommon as _, NodeConfig};

        // Create properly signed transaction
        let config = NodeConfig::testing();
        let signer = config.signer();
        let consensus = config.consensus_config();

        let mut dual_tx = DataTransactionHeader::new(&consensus);
        dual_tx.data_root = H256::repeat_byte(0x77);
        dual_tx = dual_tx.sign(&signer).expect("Failed to sign");
        let dual_tx_id = dual_tx.id();

        // Create block header with transaction in BOTH ledgers (Publish at index 0, Submit at index 1)
        let mut header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 54,
            data_ledgers: vec![
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Publish as u32,
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![dual_tx_id]),
                    total_chunks: 1,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
                irys_types::DataTransactionLedger {
                    ledger_id: DataLedger::Submit as u32,
                    tx_root: H256::zero(),
                    tx_ids: irys_types::H256List(vec![dual_tx_id]),
                    total_chunks: 1,
                    expires: None,
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            system_ledgers: vec![],
            ..Default::default()
        });
        header.test_sign();

        // Provide the transaction once in the body
        let data_txs = vec![dual_tx];

        let commitment_txs = vec![];

        // Create BlockBody
        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: data_txs,
            commitment_transactions: commitment_txs,
        };

        // Execute ordering function
        let sealed_block = SealedBlock::new(header, body)
            .expect("Should succeed with transaction in both ledgers");
        let result = sealed_block.transactions();

        let submit_txs = result.data_txs.get(&DataLedger::Submit).unwrap();
        assert_eq!(submit_txs.len(), 1);
        assert_eq!(submit_txs[0].id, dual_tx_id);

        let publish_txs = result.data_txs.get(&DataLedger::Publish).unwrap();
        assert_eq!(publish_txs.len(), 1);
        assert_eq!(publish_txs[0].id, dual_tx_id);

        // This tests the code path that handles transactions in both ledgers
    }

    #[test]
    fn successfully_processed_block_enters_recently_processed_cache() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xA1);
        let block = make_sealed_block(parent, 50, Default::default());
        let block_hash = block.header().block_hash;

        cache.add_block(block, false);
        assert!(cache.blocks.get(&block_hash).is_some());

        // Remove with SuccessfullyProcessed reason
        cache.remove_block(&block_hash, &BlockRemovalReason::SuccessfullyProcessed);

        // Block should be gone from the in-flight cache
        assert!(cache.blocks.get(&block_hash).is_none());

        // But present in recently_processed
        let cached = cache
            .recently_processed
            .get(&block_hash)
            .expect("block should be in recently_processed cache");
        assert_eq!(cached.header().block_hash, block_hash);
    }

    #[test]
    fn failed_block_does_not_enter_recently_processed_cache() {
        let mut cache = BlockCacheInner::new();
        let parent = BlockHash::repeat_byte(0xA2);
        let block = make_sealed_block(parent, 51, Default::default());
        let block_hash = block.header().block_hash;

        cache.add_block(block, false);

        // Remove with a failure reason
        cache.remove_block(
            &block_hash,
            &BlockRemovalReason::FailedToProcess(FailureReason::BlockPrevalidationFailed),
        );

        // Block should be gone from the in-flight cache
        assert!(cache.blocks.get(&block_hash).is_none());

        // And NOT present in recently_processed
        assert!(cache.recently_processed.get(&block_hash).is_none());
    }
}
