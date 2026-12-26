pub(crate) mod chunk_data_writer;
pub mod chunks;
pub mod facade;
pub mod http_admission;
pub mod ingress_proofs;
pub(crate) mod metrics;
pub mod pending_chunks;
pub(crate) mod pending_ingress_proofs;

pub use chunks::{AdvisoryChunkIngressError, ChunkIngressError, CriticalChunkIngressError};
pub use http_admission::{HttpChunkEnqueueError, enqueue_http_chunk};
pub use ingress_proofs::{
    IngressProofError, IngressProofGenerationError, IngressProofGenerationState,
};
pub use pending_chunks::PriorityPendingChunks;

use std::collections::{BTreeSet, VecDeque};
use std::num::NonZeroUsize;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irys_database::DatabaseProvider;
use irys_database::{db::DatabaseProviderCacheExt as _, get_cache_size, tables::CachedChunks};
use irys_domain::{BlockIndexReadGuard, BlockTreeReadGuard, StorageModulesReadGuard};
use irys_types::ingress::IngressProof;
use irys_types::{
    BlockHash, ChunkKey, Config, DataCommitment, H256, IrysAddress, SendTraced as _,
    TokioServiceHandle, Traced, TxChunkOffset, chunk::UnpackedChunk,
};
use lru::LruCache;
use pending_ingress_proofs::PendingIngressProofs;
use reth::tasks::TaskExecutor;
use reth::tasks::shutdown::Shutdown;
use tokio::sync::{RwLock, Semaphore, mpsc::UnboundedReceiver, oneshot};
use tracing::{Instrument as _, error, info, warn};

use crate::mempool_service::wait_with_progress;
use crate::services::ServiceSenders;

/// Entries in `recent_placed_chunks`. 4096 chunk keys are 1 GiB of chunks at
/// a 256 KiB chunk size: enough for a large upload that is sent again.
const RECENT_PLACED_CHUNKS_CAPACITY: NonZeroUsize = NonZeroUsize::new(4096).expect("non-zero");

/// Drop-guard holding an HTTP admission permit for a fire-and-forget ingest.
/// Released when the message is dropped after the worker finishes, or if the
/// message is dropped unprocessed (backlog drain / shutdown).
pub struct HttpAdmissionGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl HttpAdmissionGuard {
    #[must_use]
    pub fn new(permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        Self { _permit: permit }
    }
}

impl std::fmt::Debug for HttpAdmissionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpAdmissionGuard")
    }
}

/// Where an ingested chunk came from.
/// The source controls parking when no cache row exists.
/// It also controls the replay shortcut for a placed chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkIngressSource {
    /// A chunk that a client or peer sent to this node.
    /// The placed path stores it and then tries to park it under its commitment.
    /// A later header can drain the parked chunk into the cache.
    /// A replay skips placement work after all placements accept the chunk.
    /// The replay tries to park the chunk again if no identical copy remains.
    Sent,
    /// A chunk this node fetched (data sync, block-validation fetch) or
    /// re-ingests from the pending map (a drain). On the placed path it is
    /// stored from the placement and does not park. A fetched chunk is not
    /// part of a new upload, so parking it would fill the pending map with
    /// commitments that no header will drain. A drained chunk that must wait
    /// again is put back by its drain.
    Fetched,
}

/// Messages handled by the ChunkIngressService
#[derive(Debug)]
pub enum ChunkIngressMessage {
    /// Ingest a chunk, optionally with a response channel for the result.
    ///
    /// The last field says where the chunk came from: see [`ChunkIngressSource`].
    IngestChunk(
        UnpackedChunk,
        Option<oneshot::Sender<Result<(), ChunkIngressError>>>,
        Option<HttpAdmissionGuard>,
        ChunkIngressSource,
    ),
    /// Ingest an ingress proof received from a peer
    /// The response is `true` when the outcome is final and `false` when the
    /// proof can be retried later.
    IngestIngressProof(
        IngressProof,
        oneshot::Sender<Result<bool, IngressProofError>>,
    ),
    /// Process pending chunks for a data commitment after its TX header was ingested.
    /// Sent by the mempool when a data TX is successfully validated.
    ProcessPendingChunks(DataCommitment),
    /// Try to generate ingress proofs for transactions whose data is cached.
    TryGenerateProofsForTxs(Vec<(H256, DataCommitment)>),
    /// Retry ingress proofs parked because their anchor was not canonical.
    /// Sent after prevalidation, confirmation, and canonical reorg events.
    ProcessPendingIngressProofs(BlockHash),
    /// Retry ingress proofs parked before their named transaction was cached.
    ProcessPendingIngressProofsForTx(H256),
}

impl ChunkIngressMessage {
    /// Returns the variant name as a static string for tracing/logging purposes
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::IngestChunk(..) => "IngestChunk",
            Self::IngestIngressProof(_, _) => "IngestIngressProof",
            Self::ProcessPendingChunks(_) => "ProcessPendingChunks",
            Self::TryGenerateProofsForTxs(_) => "TryGenerateProofsForTxs",
            Self::ProcessPendingIngressProofs(_) => "ProcessPendingIngressProofs",
            Self::ProcessPendingIngressProofsForTx(_) => "ProcessPendingIngressProofsForTx",
        }
    }

    /// Returns true when the message carries a oneshot reply channel the caller
    /// is awaiting. Reply-bearing variants fast-fail on saturation so callers
    /// can retry. Fire-and-forget control-plane messages park the recv loop
    /// instead. Their emit sites
    /// (`mempool_service::data_txs::postprocess_data_ingress` for
    /// `ProcessPendingChunks`, `mempool_service::lifecycle::handle_block_confirmed`
    /// for `TryGenerateProofsForTxs` /
    /// `ProcessPendingIngressProofs`, and `block_tree_service::on_block_prevalidated`
    /// for `ProcessPendingIngressProofs`) send each message once, without
    /// retry, so dropping one strands that work. Data sync and gossip send
    /// `IngestChunk` with a reply. Saturation returns `Overloaded`: data sync
    /// requeues the offset, and gossip reports rate limiting to the peer.
    pub fn has_reply_channel(&self) -> bool {
        matches!(
            self,
            Self::IngestChunk(_, Some(_), ..) | Self::IngestIngressProof(_, _)
        )
    }
}

/// Shared read handle for chunk ingress state.
/// Allows querying pending chunks count without going through the message loop.
#[derive(Debug, Clone)]
pub struct ChunkIngressState {
    pending_chunks: Arc<RwLock<PriorityPendingChunks>>,
    /// When `false`, HTTP enqueue must fail so shutdown drain cannot drop a
    /// chunk after `POST /v1/chunk` has already returned 200.
    pub http_ingress_open: Arc<Mutex<bool>>,
    /// HTTP admission's rejection watermark on the chunk cache.
    db: DatabaseProvider,
    chunk_size: u64,
    max_cache_size_bytes: u64,
    geometry: irys_types::data_tree::Geometry,
    storage_modules_guard: StorageModulesReadGuard,
    /// Lets a test hold a generation lease, so no background service replaces
    /// the proof that the test stored.
    #[cfg(any(test, feature = "test-utils"))]
    pub ingress_proof_generation_state: IngressProofGenerationState,
}

impl ChunkIngressState {
    pub async fn pending_chunks_count(&self) -> usize {
        self.pending_chunks.read().await.len()
    }

    pub async fn pending_contains(
        &self,
        data_commitment: DataCommitment,
        tx_offset: TxChunkOffset,
    ) -> bool {
        self.pending_chunks
            .read()
            .await
            .get(&data_commitment)
            .is_some_and(|chunks| chunks.peek(&tx_offset).is_some())
    }

    /// True once `CachedChunks` holds `cache.max_cache_size_bytes` or more,
    /// the cache service's own "at capacity" test. A rejection watermark,
    /// not a cap: bodies admitted before the mark, and gossip, data-sync and
    /// pending-drain writes, still land after it. A failed read answers
    /// `false`, so a transient read error does not close public ingest.
    pub fn cache_watermark_reached(&self) -> bool {
        match self
            .db
            .view_cache_eyre(|tx| get_cache_size::<CachedChunks, _>(tx.inner(), self.chunk_size))
        {
            Ok((_, cached_bytes)) => cached_bytes >= self.max_cache_size_bytes,
            Err(error) => {
                warn!(%error, "Failed to read the chunk cache size for HTTP admission");
                false
            }
        }
    }

    /// `true` when public HTTP admission should reject a chunk due to cache
    /// pressure.
    ///
    /// Unplaced chunks — and chunks whose commitment still has a
    /// `CachedDataRoot` row (which causes `ingest_chunk` to write a new
    /// `CachedChunks` body) — are rejected once `CachedChunks >=
    /// max_cache_size_bytes`. Chunks with no `CachedDataRoot` row that already
    /// have a confirmed local `StorageModule` placement needing data take the
    /// `ingest_without_cache_row` path straight to disk without creating a
    /// cache row, so they bypass the cache watermark whenever at least one
    /// assigned owning `StorageModule` is unpaused and has pending-write
    /// headroom.
    ///
    /// Note: `has_pending_room()` is a point-in-time snapshot; concurrent HTTP
    /// bursts remain bounded by `http_chunk_admission` and each module's
    /// `pending_memory_ceiling_bytes`.
    pub fn should_reject_http_chunk_for_cache_watermark(
        &self,
        data_root: irys_types::DataRoot,
        data_size: u64,
        tx_offset: TxChunkOffset,
    ) -> bool {
        let data_commitment =
            irys_types::data_tree::data_commitment(&self.geometry, data_root, data_size);
        let (watermark_reached, has_cached_data_root) = match self.db.view_cache_eyre(|tx| {
            let (_, cached_bytes) = get_cache_size::<CachedChunks, _>(tx.inner(), self.chunk_size)?;
            let watermark_reached = cached_bytes >= self.max_cache_size_bytes;
            let has_cached_data_root = if watermark_reached {
                irys_database::cached_data_root_by_commitment(tx, data_commitment)?.is_some()
            } else {
                false
            };
            Ok((watermark_reached, has_cached_data_root))
        }) {
            Ok(result) => result,
            Err(error) => {
                warn!(%error, "Failed to read the chunk cache state for HTTP admission");
                return false;
            }
        };
        if !watermark_reached {
            return false;
        }
        // If a `CachedDataRoot` row exists, `ingest_chunk` writes the body to
        // `CachedChunks`; rejecting here prevents unbounded cache growth past
        // `max_cache_size_bytes`.
        if has_cached_data_root {
            return true;
        }
        let modules = self.storage_modules_guard.read().clone();
        for sm in &modules {
            let snapshot = sm.assignment_snapshot();
            let assigned = snapshot
                .assignment
                .is_some_and(|a| a.ledger_id.is_some() && a.slot_index.is_some());
            if !assigned || sm.data_writes_paused() || !sm.has_pending_room() {
                continue;
            }
            if let Ok(Some(offsets)) =
                sm.partition_offsets_for_commitment_chunk(data_commitment, tx_offset)
                && !offsets.is_empty()
                && sm.assignment_unchanged(&snapshot)
                && offsets
                    .iter()
                    .any(|offset| sm.get_chunk_type(offset) != Some(irys_domain::ChunkType::Data))
            {
                return false;
            }
        }
        true
    }
}

pub(crate) struct ChunkIngressServiceInner {
    pub(crate) block_tree_read_guard: BlockTreeReadGuard,
    pub(crate) block_index_guard: BlockIndexReadGuard,
    pub(crate) config: Config,
    pub(crate) exec: TaskExecutor,
    pub(crate) irys_db: DatabaseProvider,
    pub(crate) message_handler_semaphore: Arc<Semaphore>,
    /// Reserved lane for control-plane messages (`IngestIngressProof`,
    /// `ProcessPendingChunks`, `TryGenerateProofsForTxs`,
    /// `ProcessPendingIngressProofs`). Chunk floods saturate
    /// `message_handler_semaphore` but cannot starve the control plane.
    pub(crate) control_plane_semaphore: Arc<Semaphore>,
    pub(crate) max_concurrent_tasks: u32,
    pub(crate) max_control_plane_tasks: u32,
    pub(crate) service_senders: ServiceSenders,
    pub(crate) storage_modules_guard: StorageModulesReadGuard,
    /// Chunks already written, keyed by commitment and chunk index.
    /// A cache prune does not remove these keys.
    /// Therefore, a key can remain from an earlier upload of the same data.
    /// A hit skips the chunk only when its cache row and ingress leaf remain.
    /// The prune deletes the leaves with the row.
    pub(crate) recent_valid_chunks: tokio::sync::RwLock<LruCache<ChunkKey, ()>>,
    /// Sent chunks that every storage placement holds or has accepted.
    /// These chunks have no cache row.
    /// A replay skips the proof check and the module write only while the
    /// current assignments still read the chunk as `Data`. Otherwise the key
    /// is dropped and the scan runs.
    /// It still verifies the body before it replaces a missing parked copy.
    /// The key can outlive the parked chunk.
    /// A header can drain the copy, or the pending map can remove it.
    /// Fetched chunks do not read this cache. They can add a key after a
    /// placement write succeeds.
    /// This cache is separate from `recent_valid_chunks`.
    /// Therefore, a later cache row still sends the chunk through the cached path.
    pub(crate) recent_placed_chunks: tokio::sync::RwLock<LruCache<ChunkKey, ()>>,
    pub(crate) pending_chunks: Arc<RwLock<PriorityPendingChunks>>,
    pub(crate) pending_ingress_proofs: Mutex<PendingIngressProofs>,
    pub(crate) chunk_data_writer: chunk_data_writer::ChunkDataWriter,
    pub(crate) ingress_proof_generation_state: IngressProofGenerationState,
    ingress_proof_readiness_scheduler: chunks::IngressProofReadinessScheduler,
    http_ingress_open: Arc<Mutex<bool>>,
    /// This node's signer address, derived once at start. The derivation is
    /// an EC public-key computation, too costly for each duplicate chunk.
    ingress_address: IrysAddress,
}

impl ChunkIngressServiceInner {
    /// Pick the semaphore that gates the given message variant. Chunk ingress
    /// uses the main semaphore; control-plane messages use the reserved lane.
    fn semaphore_for(&self, msg: &ChunkIngressMessage) -> Arc<Semaphore> {
        if matches!(msg, ChunkIngressMessage::IngestChunk(..)) {
            Arc::clone(&self.message_handler_semaphore)
        } else {
            Arc::clone(&self.control_plane_semaphore)
        }
    }
}

pub struct ChunkIngressService {
    shutdown: Shutdown,
    msg_rx: UnboundedReceiver<Traced<ChunkIngressMessage>>,
    reorg_rx: tokio::sync::broadcast::Receiver<crate::block_tree_service::ReorgEvent>,
    inner: Arc<ChunkIngressServiceInner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoPermitAction {
    Overloaded,
    Park,
    Backlog,
}

impl ChunkIngressServiceInner {
    async fn handle_message(&self, msg: ChunkIngressMessage) {
        match msg {
            ChunkIngressMessage::IngestChunk(chunk, response, admission, source) => {
                let mode = chunks::broadcast_mode_for_admission(admission.is_some());
                let writes = chunks::module_write_policy_for_admission(
                    admission.is_some(),
                    self.config.mempool.http_ingest_waits_for_module_write,
                );
                let result = self
                    .handle_chunk_ingress_message(chunk, source, mode, writes)
                    .await;
                drop(admission);
                if let Err(e) = &result {
                    metrics::record_chunk_error(e.error_type(), e.is_advisory());
                    if response.is_none() {
                        error!("handle_chunk_ingress_message error: {:?}", e);
                    }
                }
                if let Some(response) = response
                    && response.send(result).is_err()
                {
                    warn!("IngestChunk response channel closed (caller dropped)");
                }
            }
            ChunkIngressMessage::IngestIngressProof(proof, response) => {
                let result = self.handle_ingest_ingress_proof(proof);
                if response.send(result).is_err() {
                    warn!("IngestIngressProof response channel closed (caller dropped)");
                }
            }
            ChunkIngressMessage::ProcessPendingChunks(data_commitment) => {
                self.process_pending_chunks_for_root(data_commitment).await;
            }
            ChunkIngressMessage::TryGenerateProofsForTxs(transactions) => {
                let commitments = transactions
                    .into_iter()
                    .map(|(_, data_commitment)| data_commitment)
                    .collect::<BTreeSet<_>>();
                for data_commitment in commitments {
                    self.schedule_ingress_proof_readiness_check(data_commitment)
                        .await;
                }
            }
            ChunkIngressMessage::ProcessPendingIngressProofs(anchor) => {
                self.process_pending_ingress_proofs(anchor);
            }
            ChunkIngressMessage::ProcessPendingIngressProofsForTx(tx_id) => {
                self.process_pending_ingress_proofs_for_tx(tx_id);
            }
        }
    }

    /// Pop and re-ingress any chunks parked for `data_commitment`.
    ///
    /// Invoked by the `ProcessPendingChunks` control-plane message (from TX
    /// postprocess, and from post-park CDR re-check rescue).
    ///
    /// The root is marked draining before the write lock drops. This re-ingest
    /// does not put chunks back; `finish_pending_drain` restores the popped set
    /// and clears the flag under one write lock. An external chunk may park
    /// during the drain when it still fits under the cap. The ticket clears the
    /// flag if this task is cancelled, and schedules one follow-up when that
    /// cancel drops a drain that accepted a new chunk.
    async fn process_pending_chunks_for_root(&self, data_commitment: DataCommitment) {
        let (chunks, _drain_ticket) = {
            let mut pending = self.pending_chunks.write().await;
            let Some(chunks_map) = pending.pop(&data_commitment) else {
                return;
            };
            let chunks: Vec<_> = chunks_map.into_iter().map(|(_, chunk)| chunk).collect();
            let mut drain_ticket = pending.begin_drain(data_commitment, chunks.len());
            let senders = self.service_senders.clone();
            drain_ticket.set_gained_follow_up(move || {
                chunks::schedule_pending_drain_retry(senders, data_commitment);
            });
            (chunks, drain_ticket)
        };
        self.finish_pending_drain(data_commitment, chunks).await;
    }
}

impl ChunkIngressService {
    fn no_permit_action(msg: &ChunkIngressMessage) -> NoPermitAction {
        if msg.has_reply_channel() {
            NoPermitAction::Overloaded
        } else if matches!(msg, ChunkIngressMessage::IngestChunk(_, None, ..)) {
            NoPermitAction::Backlog
        } else {
            NoPermitAction::Park
        }
    }

    /// Spawn a new ChunkIngressService
    pub fn spawn_service(
        irys_db: DatabaseProvider,
        storage_modules_guard: StorageModulesReadGuard,
        block_tree_read_guard: &BlockTreeReadGuard,
        block_index_guard: &BlockIndexReadGuard,
        rx: UnboundedReceiver<Traced<ChunkIngressMessage>>,
        config: &Config,
        service_senders: &ServiceSenders,
        ingress_proof_generation_state: IngressProofGenerationState,
        runtime_handle: tokio::runtime::Handle,
        task_executor: TaskExecutor,
    ) -> (TokioServiceHandle, ChunkIngressState) {
        info!("Spawning chunk ingress service");

        let block_tree_read_guard = block_tree_read_guard.clone();
        let block_index_guard = block_index_guard.clone();
        let config = config.clone();
        let mempool_config = &config.mempool;
        let max_valid_chunks = mempool_config.max_valid_chunks;
        let max_pending_chunk_items = mempool_config.max_pending_chunk_items;
        let max_preheader_chunks_per_item = mempool_config.max_preheader_chunks_per_item;
        // The only runtime clamp kept here is the u32 ceiling: the semaphore
        // permit count is stored as `u32` for `acquire_many_owned`, so values
        // above `u32::MAX` must be capped. `Config::validate()` already
        // enforces the real invariants (>0 and strict inequality with the
        // control-plane lane), so there is no lower clamp — operator intent
        // is honoured instead of silently overridden.
        let max_permits =
            usize::try_from(u32::MAX).expect("u32::MAX fits in usize on supported targets");
        let raw_max_concurrent = mempool_config.max_concurrent_chunk_ingress_tasks;
        let max_concurrent_chunk_ingress_tasks = raw_max_concurrent.min(max_permits);
        if max_concurrent_chunk_ingress_tasks != raw_max_concurrent {
            warn!(
                configured = raw_max_concurrent,
                effective = max_concurrent_chunk_ingress_tasks,
                "Capped max_concurrent_chunk_ingress_tasks at u32::MAX (semaphore permit count ceiling)"
            );
        }
        // Carve the control-plane slice out of the total chunk ingress
        // budget rather than stacking on top. Peak concurrency therefore
        // stays at `max_concurrent_chunk_ingress_tasks`, matching what an
        // operator who tuned that knob to a safe limit would expect. Must
        // leave at least one permit for the chunk lane; clamped to at least
        // 1 for the control plane (mempool config validation also rejects 0).
        let raw_control_plane_tasks = mempool_config.max_control_plane_concurrent_tasks;
        let control_plane_tasks = raw_control_plane_tasks
            .min(max_concurrent_chunk_ingress_tasks.saturating_sub(1))
            .max(1);
        let chunk_lane_tasks = max_concurrent_chunk_ingress_tasks
            .saturating_sub(control_plane_tasks)
            .max(1);
        if control_plane_tasks != raw_control_plane_tasks {
            warn!(
                configured = raw_control_plane_tasks,
                effective = control_plane_tasks,
                total = max_concurrent_chunk_ingress_tasks,
                "Adjusted max_control_plane_concurrent_tasks: carved out of max_concurrent_chunk_ingress_tasks"
            );
        }
        let chunk_writer_buffer_size = mempool_config.chunk_writer_buffer_size;
        let reorg_rx = service_senders.subscribe_reorgs();
        let service_senders = service_senders.clone();

        let pending_chunks = Arc::new(RwLock::new(PriorityPendingChunks::new(
            max_pending_chunk_items,
            max_preheader_chunks_per_item,
        )));
        let http_ingress_open = Arc::new(Mutex::new(true));
        let chunk_ingress_state = ChunkIngressState {
            pending_chunks: pending_chunks.clone(),
            http_ingress_open: Arc::clone(&http_ingress_open),
            db: irys_db.clone(),
            chunk_size: config.consensus.chunk_size,
            max_cache_size_bytes: config.node_config.cache.max_cache_size_bytes,
            geometry: config.data_tree_geometry(),
            storage_modules_guard: storage_modules_guard.clone(),
            #[cfg(any(test, feature = "test-utils"))]
            ingress_proof_generation_state: ingress_proof_generation_state.clone(),
        };

        let handle_for_inner = runtime_handle.clone();
        let handle = crate::services::spawn_service_task(
            "chunk_ingress_service",
            &runtime_handle,
            |shutdown| {
                async move {
                    let recent_valid_chunks = tokio::sync::RwLock::new(LruCache::new(
                        NonZeroUsize::new(max_valid_chunks).unwrap(),
                    ));
                    let ingress_address = config.irys_signer().address();
                    let ingress_geometry = config.data_tree_geometry();
                    let backfill_db = irys_db.clone();
                    let retry_roots = match handle_for_inner
                        .spawn_blocking(move || {
                            irys_database::backfill_cached_ingress_chunk_roots(
                                &backfill_db,
                                ingress_address,
                                &ingress_geometry,
                            )
                        })
                        .await
                    {
                        Ok(Ok(roots)) => roots,
                        Ok(Err(error)) => {
                            warn!(?error, "Failed to backfill cached ingress hashes");
                            Default::default()
                        }
                        Err(error) => {
                            warn!(?error, "Cached ingress-hash backfill task failed");
                            Default::default()
                        }
                    };
                    let chunk_data_writer = chunk_data_writer::ChunkDataWriter::spawn(
                        irys_db.clone(),
                        ingress_address,
                        config.data_tree_geometry(),
                        chunk_writer_buffer_size,
                    )
                    .expect("failed to spawn dedicated chunk-cache-writer thread");
                    let max_pending_ingress_proofs = config.mempool.max_pending_ingress_proofs;

                    let inner = Arc::new(ChunkIngressServiceInner {
                        block_tree_read_guard,
                        block_index_guard,
                        config,
                        exec: task_executor,
                        irys_db,
                        message_handler_semaphore: Arc::new(Semaphore::new(chunk_lane_tasks)),
                        control_plane_semaphore: Arc::new(Semaphore::new(control_plane_tasks)),
                        max_concurrent_tasks: u32::try_from(chunk_lane_tasks)
                            .expect("clamped to u32::MAX above"),
                        max_control_plane_tasks: u32::try_from(control_plane_tasks)
                            .expect("clamped to u32::MAX above"),
                        service_senders,
                        storage_modules_guard,
                        recent_valid_chunks,
                        recent_placed_chunks: tokio::sync::RwLock::new(LruCache::new(
                            RECENT_PLACED_CHUNKS_CAPACITY,
                        )),
                        pending_chunks,
                        pending_ingress_proofs: Mutex::new(PendingIngressProofs::new(
                            max_pending_ingress_proofs,
                        )),
                        chunk_data_writer,
                        ingress_proof_generation_state,
                        ingress_proof_readiness_scheduler:
                            chunks::IngressProofReadinessScheduler::new(),
                        http_ingress_open,
                        ingress_address,
                    });
                    inner.start_ingress_proof_readiness_workers(&handle_for_inner);
                    let service = Self {
                        shutdown,
                        msg_rx: rx,
                        reorg_rx,
                        inner,
                    };
                    let retry_inner = Arc::clone(&service.inner);
                    if let Err(error) = handle_for_inner
                    .spawn_blocking(move || {
                        for data_commitment in retry_roots {
                            if let Err(error) =
                                retry_inner.try_generate_ingress_proof_for_root(data_commitment)
                            {
                                warn!(
                                    %data_commitment,
                                    ?error,
                                    "Failed startup ingress-proof retry after compact-hash backfill"
                                );
                            }
                        }
                    })
                    .await
                {
                    warn!(?error, "Startup ingress-proof retry task failed");
                }
                    service
                        .start(handle_for_inner)
                        .await
                        .expect("ChunkIngressService encountered an irrecoverable error")
                }
                .instrument(tracing::info_span!("chunk_ingress_service"))
            },
        );

        (handle, chunk_ingress_state)
    }

    async fn start(mut self, runtime_handle: tokio::runtime::Handle) -> eyre::Result<()> {
        info!("starting ChunkIngressService");

        let mut shutdown_future = pin!(self.shutdown);
        let mut http_backlog: VecDeque<(ChunkIngressMessage, tracing::Span)> = VecDeque::new();
        let mut reorg_events_open = true;
        'service: loop {
            let drain_http_backlog = !http_backlog.is_empty();
            tokio::select! {
                _ = &mut shutdown_future => {
                    info!("ChunkIngressService received shutdown signal");
                    break 'service;
                }
                event = self.reorg_rx.recv(), if reorg_events_open => {
                    let anchors = match event {
                        Ok(event) => event
                            .new_fork
                            .iter()
                            .map(|block| block.header().block_hash)
                            .collect(),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "Chunk ingress lagged behind reorg events; checking all cached canonical anchors");
                            self.inner
                                .block_tree_read_guard
                                .read()
                                .get_canonical_chain()
                                .0
                                .into_iter()
                                .map(|entry| entry.block_hash())
                                .collect()
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            reorg_events_open = false;
                            Vec::new()
                        }
                    };
                    for anchor in anchors {
                        if let Err(error) = self.inner.service_senders.chunk_ingress.send_traced(
                            ChunkIngressMessage::ProcessPendingIngressProofs(anchor),
                        ) {
                            warn!(?anchor, ?error, "Failed to schedule pending ingress proofs after reorg");
                        }
                    }
                }
                res = Arc::clone(&self.inner.message_handler_semaphore).acquire_owned(), if drain_http_backlog => {
                    match res {
                        Ok(permit) => {
                            let Some((msg, span)) = http_backlog.pop_front() else {
                                continue 'service;
                            };
                            Self::spawn_handler(
                                &runtime_handle,
                                &self.inner,
                                permit,
                                msg,
                                span,
                                "Chunk ingress message handler",
                            );
                        }
                        Err(_) => {
                            error!("Chunk ingress semaphore closed while draining HTTP backlog; terminating service");
                            break 'service;
                        }
                    }
                }
                msg = self.msg_rx.recv() => {
                    match msg {
                        Some(traced) => {
                            let (msg, parent_span) = traced.into_parts();
                            let msg_type = msg.variant_name();
                            let span = tracing::info_span!(parent: &parent_span, "chunk_ingress_handle_message", msg_type = %msg_type);

                            // Pick the right lane: chunk ingress goes through
                            // the main semaphore; control-plane messages get
                            // the reserved lane that chunk floods cannot starve.
                            let semaphore = self.inner.semaphore_for(&msg);
                            let permit = match Arc::clone(&semaphore).try_acquire_owned() {
                                Ok(permit) => permit,
                                Err(tokio::sync::TryAcquireError::Closed) => {
                                    error!(
                                        msg_type = %msg_type,
                                        "Chunk ingress semaphore closed during try_acquire; terminating service"
                                    );
                                    break 'service;
                                }
                                Err(tokio::sync::TryAcquireError::NoPermits) => {
                                    match Self::no_permit_action(&msg) {
                                        NoPermitAction::Overloaded => {
                                            warn!(
                                                msg_type = %msg_type,
                                                "Chunk ingress lane saturated; returning Overloaded to caller"
                                            );
                                            Self::send_overloaded_errors(msg);
                                            continue 'service;
                                        }
                                        NoPermitAction::Backlog => {
                                            warn!(
                                                msg_type = %msg_type,
                                                "Chunk ingress lane saturated; queueing HTTP ingest on in-service backlog"
                                            );
                                            http_backlog.push_back((msg, span));
                                            continue 'service;
                                        }
                                        NoPermitAction::Park => {
                                            // Control-plane fire-and-forget
                                            // (`ProcessPendingChunks`,
                                            // `TryGenerateProofsForTxs`,
                                            // `ProcessPendingIngressProofs`)
                                            // has no upstream re-fire. Park
                                            // rather than drop.
                                            warn!(
                                                msg_type = %msg_type,
                                                "Chunk ingress lane saturated; awaiting permit (recv loop parked) to avoid dropping fire-and-forget message"
                                            );
                                            tokio::select! {
                                                _ = &mut shutdown_future => {
                                                    info!("ChunkIngressService received shutdown signal while awaiting permit");
                                                    break 'service;
                                                }
                                                res = semaphore.acquire_owned() => match res {
                                                    Ok(permit) => permit,
                                                    Err(_) => {
                                                        error!(
                                                            msg_type = %msg_type,
                                                            "Chunk ingress semaphore closed while awaiting permit; terminating service"
                                                        );
                                                        break 'service;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            };
                            Self::spawn_handler(
                                &runtime_handle,
                                &self.inner,
                                permit,
                                msg,
                                span,
                                "Chunk ingress message handler",
                            );
                        }
                        None => {
                            warn!("ChunkIngressService receiver channel closed");
                            break;
                        }
                    }
                }
            }
        }

        *self
            .inner
            .http_ingress_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;

        tracing::debug!(custom.amount_of_messages = ?self.msg_rx.len(), http_backlog = http_backlog.len(), "processing last in-bound messages before shutdown");

        // Phase 1: drain queued messages, spawning concurrently when permits are available
        while let Ok(traced) = self.msg_rx.try_recv() {
            let (msg, parent_span) = traced.into_parts();
            let span = tracing::info_span!(parent: &parent_span, "chunk_ingress_handle_message", msg_type = %msg.variant_name());
            if !Self::drain_message_on_shutdown(
                &runtime_handle,
                &self.inner,
                msg,
                span,
                "shutdown drain",
            )
            .await
            {
                break;
            }
        }

        while let Some((msg, span)) = http_backlog.pop_front() {
            if !Self::drain_message_on_shutdown(
                &runtime_handle,
                &self.inner,
                msg,
                span,
                "shutdown drain (http backlog)",
            )
            .await
            {
                break;
            }
        }

        // Phase 2: drain both lanes. Every ingress writer awaits the exact MDBX
        // batch containing its own chunk, so handler quiescence also guarantees
        // there are no unacknowledged chunk-cache writes. Use
        // `acquire_many_owned` so permits are not lifetime-tied to the semaphore
        // arcs.
        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        Self::drain_semaphore(
            &self.inner.message_handler_semaphore,
            self.inner.max_concurrent_tasks,
            drain_deadline,
            "chunk ingress",
        )
        .await;
        Self::drain_semaphore(
            &self.inner.control_plane_semaphore,
            self.inner.max_control_plane_tasks,
            drain_deadline,
            "control-plane",
        )
        .await;

        // Stop idle workers and discard queued readiness work once all ingress
        // handlers have quiesced; an in-progress blocking check finishes alone.
        self.inner.ingress_proof_readiness_scheduler.shutdown();

        info!("ChunkIngressService shut down");
        Ok(())
    }

    fn spawn_handler(
        runtime_handle: &tokio::runtime::Handle,
        inner: &Arc<ChunkIngressServiceInner>,
        permit: tokio::sync::OwnedSemaphorePermit,
        msg: ChunkIngressMessage,
        span: tracing::Span,
        label: &'static str,
    ) {
        let msg_type = msg.variant_name();
        let inner = Arc::clone(inner);
        runtime_handle.spawn(
            async move {
                let _permit = permit;
                let task_info = format!("{label}: {msg_type}");
                wait_with_progress(inner.handle_message(msg), 20, &task_info).await;
            }
            .instrument(span),
        );
    }

    async fn drain_message_on_shutdown(
        runtime_handle: &tokio::runtime::Handle,
        inner: &Arc<ChunkIngressServiceInner>,
        msg: ChunkIngressMessage,
        span: tracing::Span,
        label: &'static str,
    ) -> bool {
        let msg_type = msg.variant_name();
        match inner.semaphore_for(&msg).try_acquire_owned() {
            Ok(permit) => {
                Self::spawn_handler(runtime_handle, inner, permit, msg, span, label);
                true
            }
            Err(tokio::sync::TryAcquireError::Closed) => {
                error!("Semaphore closed during {label}");
                Self::send_timeout_errors(msg);
                false
            }
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                let task_info = format!("{label} (inline): {msg_type}");
                wait_with_progress(inner.handle_message(msg), 20, &task_info)
                    .instrument(span)
                    .await;
                true
            }
        }
    }

    async fn drain_semaphore(
        semaphore: &Arc<Semaphore>,
        permits: u32,
        deadline: tokio::time::Instant,
        lane: &'static str,
    ) {
        match tokio::time::timeout_at(deadline, Arc::clone(semaphore).acquire_many_owned(permits))
            .await
        {
            Ok(Ok(_permits)) => tracing::debug!("All {lane} handlers completed"),
            Ok(Err(_)) => error!("{lane} semaphore closed during chunk ingress shutdown drain"),
            Err(_) => warn!("Timed out waiting for in-flight {lane} handlers"),
        }
    }

    fn reply_error(
        msg: ChunkIngressMessage,
        chunk_err: impl FnOnce() -> ChunkIngressError,
        proof_err: impl FnOnce() -> IngressProofError,
        record_overloaded_chunk_metric: bool,
    ) {
        match msg {
            ChunkIngressMessage::IngestChunk(_, reply, ..) => {
                if record_overloaded_chunk_metric {
                    // Record the saturation signal even when there is no reply
                    // channel; otherwise dashboards miss fast-failed chunks.
                    metrics::record_chunk_error(
                        AdvisoryChunkIngressError::Overloaded.error_type(),
                        true,
                    );
                }
                if let Some(reply) = reply {
                    let _ = reply.send(Err(chunk_err()));
                }
            }
            ChunkIngressMessage::IngestIngressProof(_, reply) => {
                let _ = reply.send(Err(proof_err()));
            }
            // No response channel — nothing to notify.
            ChunkIngressMessage::ProcessPendingChunks(_)
            | ChunkIngressMessage::TryGenerateProofsForTxs(_)
            | ChunkIngressMessage::ProcessPendingIngressProofs(_)
            | ChunkIngressMessage::ProcessPendingIngressProofsForTx(_) => {}
        }
    }

    /// Send explicit timeout errors through any oneshot channels in a message
    /// before dropping it, so callers get a descriptive error instead of a
    /// generic `RecvError` from a silently dropped sender.
    fn send_timeout_errors(msg: ChunkIngressMessage) {
        const MSG: &str = "service overloaded: timed out waiting for handler permit";
        Self::reply_error(
            msg,
            || CriticalChunkIngressError::Other(MSG.into()).into(),
            || IngressProofError::Other(MSG.into()),
            false,
        );
    }

    /// Send `Overloaded` advisory errors through any oneshot channels in a
    /// message so the caller gets a fast, retryable response instead of waiting
    /// for the service to clear. The advisory variant is score-neutral upstream,
    /// so peers are not penalised for hitting our backpressure.
    fn send_overloaded_errors(msg: ChunkIngressMessage) {
        Self::reply_error(
            msg,
            || AdvisoryChunkIngressError::Overloaded.into(),
            || IngressProofError::Overloaded,
            true,
        );
    }
}

#[cfg(test)]
mod overload_helpers_tests {
    use super::*;
    use irys_types::DataRoot;
    use irys_types::{H256, IrysSignature, ingress::IngressProof};

    fn dummy_chunk() -> UnpackedChunk {
        UnpackedChunk {
            data_root: DataRoot(H256::from([0_u8; 32])),
            data_size: 0,
            tx_offset: 0_u32.into(),
            data_path: Default::default(),
            bytes: Default::default(),
        }
    }

    fn dummy_ingress_proof() -> IngressProof {
        IngressProof::V2(irys_types::ingress::IngressProofV2 {
            signature: IrysSignature::default(),
            tx_id: H256::zero(),
            data_root: DataRoot(H256::zero()),
            data_size: 1,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: irys_types::IngressRoot(H256::zero()),
            chain_id: 0,
            anchor: H256::zero(),
        })
    }

    /// `send_overloaded_errors` must return the advisory `Overloaded` variant
    /// to a chunk caller that supplied a reply channel. The advisory variant
    /// is score-neutral upstream, so peers will retry rather than penalise.
    #[tokio::test]
    async fn ingest_chunk_overloaded_returns_advisory_overloaded() {
        let (reply_tx, reply_rx) = oneshot::channel();
        let msg = ChunkIngressMessage::IngestChunk(
            dummy_chunk(),
            Some(reply_tx),
            None,
            ChunkIngressSource::Sent,
        );

        ChunkIngressService::send_overloaded_errors(msg);

        let result = reply_rx.await.expect("oneshot must be resolved");
        match result {
            Err(ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)) => {}
            other => panic!("expected Advisory(Overloaded), got {:?}", other),
        }
    }

    /// `send_overloaded_errors` must not panic on chunk messages with no reply
    /// channel — there is simply no caller to notify.
    #[tokio::test]
    async fn ingest_chunk_overloaded_no_reply_is_noop() {
        let msg =
            ChunkIngressMessage::IngestChunk(dummy_chunk(), None, None, ChunkIngressSource::Sent);
        ChunkIngressService::send_overloaded_errors(msg);
    }

    /// Control-plane `IngestIngressProof` callers must also receive a fast
    /// failure (not a silent drop) when the control lane is saturated. The
    /// dedicated `Overloaded` variant lets callers distinguish backpressure
    /// from generic errors without string matching.
    #[tokio::test]
    async fn ingest_ingress_proof_overloaded_returns_overloaded() {
        let (reply_tx, reply_rx) = oneshot::channel();
        let msg = ChunkIngressMessage::IngestIngressProof(dummy_ingress_proof(), reply_tx);

        ChunkIngressService::send_overloaded_errors(msg);

        let result = reply_rx.await.expect("oneshot must be resolved");
        assert!(matches!(result, Err(IngressProofError::Overloaded)));
    }

    /// `ProcessPendingChunks` has no response channel, so `send_overloaded_errors`
    /// is a no-op for it — the pending chunks stay queued and will be
    /// processed on a future trigger. Must not panic.
    #[tokio::test]
    async fn process_pending_chunks_overloaded_is_noop() {
        let msg = ChunkIngressMessage::ProcessPendingChunks(DataCommitment(H256::from([1_u8; 32])));
        ChunkIngressService::send_overloaded_errors(msg);
    }

    /// `has_reply_channel` drives the fast-fail branch: any reply-bearing
    /// message returns `Overloaded` to its caller on saturation rather than
    /// parking the recv loop.
    #[test]
    fn has_reply_channel_distinguishes_fire_and_forget_from_reply_bearing() {
        let (reply_tx, _reply_rx) = oneshot::channel();
        assert!(
            ChunkIngressMessage::IngestChunk(
                dummy_chunk(),
                Some(reply_tx),
                None,
                ChunkIngressSource::Sent
            )
            .has_reply_channel()
        );
        assert!(
            !ChunkIngressMessage::IngestChunk(dummy_chunk(), None, None, ChunkIngressSource::Sent)
                .has_reply_channel()
        );

        let (reply_tx, _reply_rx) = oneshot::channel();
        assert!(
            ChunkIngressMessage::IngestIngressProof(dummy_ingress_proof(), reply_tx)
                .has_reply_channel()
        );

        assert!(
            !ChunkIngressMessage::ProcessPendingChunks(DataCommitment(H256::from([1_u8; 32])))
                .has_reply_channel()
        );

        assert!(
            !ChunkIngressMessage::TryGenerateProofsForTxs(vec![(
                H256::from([3_u8; 32]),
                DataCommitment(H256::from([2_u8; 32])),
            )])
            .has_reply_channel()
        );

        assert!(
            !ChunkIngressMessage::ProcessPendingIngressProofs(irys_types::H256::zero())
                .has_reply_channel()
        );
    }

    #[test]
    fn http_admission_guard_is_debug_and_releases_permit_on_drop() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        {
            let permit = sem.clone().try_acquire_owned().expect("permit");
            let guard = HttpAdmissionGuard::new(permit);
            let _ = format!("{guard:?}");
            assert_eq!(sem.available_permits(), 0);
        }
        assert_eq!(sem.available_permits(), 1);
    }

    #[test]
    fn no_permit_action_backlogs_http_and_overloads_gossip() {
        let chunk = dummy_chunk();
        let (reply_tx, _reply_rx) = oneshot::channel();
        assert_eq!(
            ChunkIngressService::no_permit_action(&ChunkIngressMessage::IngestChunk(
                chunk.clone(),
                Some(reply_tx),
                None,
                ChunkIngressSource::Sent
            )),
            NoPermitAction::Overloaded
        );
        assert_eq!(
            ChunkIngressService::no_permit_action(&ChunkIngressMessage::IngestChunk(
                chunk,
                None,
                None,
                ChunkIngressSource::Sent
            )),
            NoPermitAction::Backlog
        );
        assert_eq!(
            ChunkIngressService::no_permit_action(&ChunkIngressMessage::ProcessPendingChunks(
                DataCommitment(H256::from([1_u8; 32]))
            )),
            NoPermitAction::Park
        );
    }

    fn test_state(
        tmp: &impl AsRef<std::path::Path>,
        pending_chunks: Arc<RwLock<PriorityPendingChunks>>,
        chunk_size: u64,
        max_cache_size_bytes: u64,
    ) -> ChunkIngressState {
        use irys_database::DatabaseProviderTestExt as _;
        let db = DatabaseProvider::for_testing(tmp.as_ref(), &tmp.as_ref().join("cache"))
            .expect("open test databases");
        ChunkIngressState {
            pending_chunks,
            http_ingress_open: Arc::new(Mutex::new(true)),
            db,
            chunk_size,
            max_cache_size_bytes,
            geometry: irys_types::data_tree::Geometry::TESTING,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(
                Vec::new(),
            ))),
            ingress_proof_generation_state: IngressProofGenerationState::default(),
        }
    }

    #[test]
    fn cache_watermark_is_reached_at_max_cache_size() {
        use irys_database::db::DatabaseProviderCacheExt as _;
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata,
        };

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cache-watermark")
            .build();
        let state = test_state(
            &tmp,
            Arc::new(RwLock::new(PriorityPendingChunks::new(8, 8))),
            32,
            64,
        );
        let geometry = irys_types::data_tree::Geometry::TESTING;
        let cache_body = |byte: u8| {
            let chunk = UnpackedChunk {
                data_root: DataRoot(H256::from([byte; 32])),
                data_size: 32,
                tx_offset: 0_u32.into(),
                data_path: vec![byte].into(),
                bytes: vec![byte; 32].into(),
            };
            // `cache_chunk_verified` skips a chunk whose data commitment is not cached.
            let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root: chunk.data_root,
                    data_size: chunk.data_size,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            let outcome = state
                .db
                .update_cache_eyre(|tx| {
                    irys_database::cache_data_root(tx, &header, None, &geometry)?;
                    irys_database::cache_chunk_verified(tx, &chunk, &geometry)
                })
                .expect("cache body");
            assert_eq!(outcome, irys_database::CacheChunkOutcome::Written);
        };

        assert!(!state.cache_watermark_reached(), "empty cache");
        cache_body(1);
        assert!(!state.cache_watermark_reached(), "32 of 64 bytes");
        cache_body(2);
        assert!(
            state.cache_watermark_reached(),
            "64 of 64 bytes is at the mark"
        );
    }

    #[test]
    fn placed_chunk_bypasses_cache_watermark_when_sm_has_headroom() {
        use irys_domain::{StorageModule, StorageModuleInfo};
        use irys_types::{
            Config, DataLedger, IrysAddress, LedgerChunkOffset, NodeConfig, PartitionChunkOffset,
            partition::PartitionAssignment, partition_chunk_offset_ii,
            partition_packing::PartitionPacking,
        };
        use nodit::interval::ii;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placed-bypass")
            .build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(0),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([0xAA; 20]),
                        partition_hash: H256::random(),
                        packing: PartitionPacking::legacy(&config.consensus),
                    }),
                    submodules: vec![(partition_chunk_offset_ii!(0, 9), "sub0".into())],
                },
                &config,
            )
            .expect("open test storage module"),
        );
        sm.pack_with_zeros();

        let placed_root = DataRoot(H256::from([0x11; 32]));
        let placed_size = config.consensus.chunk_size;
        let tx_header = irys_types::DataTransactionHeader::V1(
            irys_types::DataTransactionHeaderV1WithMetadata {
                tx: irys_types::DataTransactionHeaderV1 {
                    data_root: placed_root,
                    data_size: placed_size,
                    ..Default::default()
                },
                metadata: irys_types::DataTransactionMetadata::new(),
            },
        );
        let tx_path = vec![0_u8; 32];
        sm.index_transaction_data_in(
            &tx_header,
            &tx_path,
            irys_types::LedgerChunkRange(irys_types::ledger_chunk_offset_ie!(0, 1)),
            1,
            DataLedger::Publish,
            None,
        )
        .expect("index confirmed placement");

        // `max_cache_size_bytes = 0` forces `cache_watermark_reached() == true`.
        let mut state = test_state(
            &tmp,
            Arc::new(RwLock::new(PriorityPendingChunks::new(8, 8))),
            config.consensus.chunk_size,
            0,
        );
        state.geometry = config.data_tree_geometry();
        state.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![Arc::clone(&sm)])));
        assert!(state.cache_watermark_reached());

        // Unplaced chunk is still rejected at the cache watermark.
        let unplaced_root = DataRoot(H256::from([0x22; 32]));
        assert!(state.should_reject_http_chunk_for_cache_watermark(
            unplaced_root,
            placed_size,
            0_u32.into()
        ));

        // Out-of-range tx_offset for the indexed commitment is rejected.
        assert!(state.should_reject_http_chunk_for_cache_watermark(
            placed_root,
            placed_size,
            1_u32.into()
        ));

        // Confirmed local SM placement (with no CachedDataRoot and needing data)
        // bypasses the cache watermark.
        assert!(!state.should_reject_http_chunk_for_cache_watermark(
            placed_root,
            placed_size,
            0_u32.into()
        ));

        // Once a CachedDataRoot exists for the commitment, `ingest_chunk` would
        // write a CachedChunks row, so the cache watermark MUST still reject it.
        let commitment = irys_types::data_tree::data_commitment(
            &config.data_tree_geometry(),
            placed_root,
            placed_size,
        );
        state
            .db
            .update_cache_eyre(|tx| {
                irys_database::cache_data_root(tx, &tx_header, None, &config.data_tree_geometry())?;
                Ok(())
            })
            .expect("insert CachedDataRoot");
        assert!(state.should_reject_http_chunk_for_cache_watermark(
            placed_root,
            placed_size,
            0_u32.into()
        ));
        state
            .db
            .update_cache_eyre(|tx| {
                tx.delete::<irys_database::tables::CachedDataRoots>(commitment, None)?;
                Ok(())
            })
            .expect("delete CachedDataRoot");
        assert!(!state.should_reject_http_chunk_for_cache_watermark(
            placed_root,
            placed_size,
            0_u32.into()
        ));

        // Once the owning SM is paused/busy, HTTP admission rejects again.
        sm.pause_data_writes();
        assert!(state.should_reject_http_chunk_for_cache_watermark(
            placed_root,
            placed_size,
            0_u32.into()
        ));
    }

    #[tokio::test]
    async fn pending_contains_is_false_when_empty_and_true_after_put() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-pending-contains")
            .build();
        let pending =
            std::sync::Arc::new(tokio::sync::RwLock::new(PriorityPendingChunks::new(8, 8)));
        let state = test_state(&tmp, pending.clone(), 32, u64::MAX);
        let chunk = dummy_chunk();
        assert!(
            !state
                .pending_contains(
                    chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    chunk.tx_offset
                )
                .await
        );
        pending.write().await.put(
            chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING),
            chunk.clone(),
        );
        assert!(
            state
                .pending_contains(
                    chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    chunk.tx_offset
                )
                .await
        );
        assert!(
            !state
                .pending_contains(
                    chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    1_u32.into()
                )
                .await
        );
    }
}
