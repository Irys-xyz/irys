use super::{ChunkIngressMessage, ChunkIngressServiceInner};
use irys_database::DatabaseProvider;
use irys_database::StoreOutcome;
#[cfg(test)]
use irys_database::complete_ingress_chunk_roots_in_range;
use irys_database::db::DatabaseProviderCacheExt as _;
#[cfg(test)]
use irys_database::db_cache::data_size_to_chunk_count;
use irys_database::tables::{CachedDataRoots, IngressProofSubKey, IngressProofs};
use irys_database::{cached_data_root_by_commitment, ingress_proofs_by_tx_signer};
use irys_domain::{
    BlockIndexReadGuard, BlockTreeReadGuard, StorageModule, StorageModulesReadGuard,
};
use irys_types::irys::IrysSigner;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    BlockHash, Config, DataCommitment, DataLedger, DataRoot, H256, IngressProof, IngressRoot,
    IrysAddress, SendTraced as _, Traced,
};
use reth_db::cursor::DbDupCursorRO as _;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Target transaction range for local ingress-proof generation and lookup.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProofTarget {
    pub(crate) tx_id: H256,
    pub(crate) data_commitment: DataCommitment,
    pub(crate) data_root: DataRoot,
    pub(crate) data_size: u64,
    pub(crate) chunk_start: u32,
    pub(crate) chunk_end: u32,
}

/// Shared read-only handles needed to validate, sign, store, and gossip local ingress proofs.
#[derive(Clone, Copy)]
pub(crate) struct ProofContext<'a> {
    pub(crate) block_tree: &'a BlockTreeReadGuard,
    pub(crate) block_index: &'a BlockIndexReadGuard,
    pub(crate) db: &'a DatabaseProvider,
    pub(crate) config: &'a Config,
}

/// Shared, process-local exclusion so one task generates a transaction range's proof.
///
/// Cache eviction does not take this lock.
#[derive(Clone, Debug, Default)]
pub struct IngressProofGenerationState {
    inner: Arc<RwLock<IngressProofGenerationStateInner>>,
}

/// Finished folds kept for a retry after index lag. A dropped entry costs one
/// more fold, not a wrong proof.
const MAX_FINISHED_INGRESS_ROOTS: usize = 1024;

#[derive(Clone, Copy, Debug)]
struct FinishedIngressRoot {
    data_commitment: DataCommitment,
    data_root: irys_types::DataRoot,
    data_size: u64,
    ingress_root: irys_types::IngressRoot,
}

#[derive(Debug, Default)]
struct IngressProofGenerationStateInner {
    active: BTreeMap<H256, Vec<(u32, u32)>>,
    pending_checks: BTreeMap<H256, BTreeSet<(u32, u32)>>,
    active_root_checks: BTreeSet<DataCommitment>,
    pending_root_checks: BTreeSet<DataCommitment>,
    chunk_ingress_sender: Option<tokio::sync::mpsc::UnboundedSender<Traced<ChunkIngressMessage>>>,
    /// A finished fold for one transaction range. The next attempt signs it.
    finished_roots: BTreeMap<(H256, u32, u32), FinishedIngressRoot>,
    retry_attempts: BTreeMap<H256, u8>,
    retry_scheduled: BTreeSet<H256>,
    #[cfg(test)]
    whole_range_checks: usize,
    #[cfg(test)]
    assigned_range_checks: usize,
}

impl IngressProofGenerationState {
    pub fn new(
        chunk_ingress_sender: tokio::sync::mpsc::UnboundedSender<Traced<ChunkIngressMessage>>,
    ) -> Self {
        Self {
            inner: Arc::new(RwLock::new(IngressProofGenerationStateInner {
                chunk_ingress_sender: Some(chunk_ingress_sender),
                ..Default::default()
            })),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, IngressProofGenerationStateInner> {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
    }

    fn write(&self) -> RwLockWriteGuard<'_, IngressProofGenerationStateInner> {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
    }

    pub(crate) fn remember_finished_ingress_root(
        &self,
        target: ProofTarget,
        ingress_root: IngressRoot,
    ) {
        let mut inner = self.write();
        // An entry leaves only when its store succeeds. Cap the map, so a tx
        // that is pruned during index lag cannot keep its entry forever.
        let key = (target.tx_id, target.chunk_start, target.chunk_end);
        if inner.finished_roots.len() >= MAX_FINISHED_INGRESS_ROOTS
            && !inner.finished_roots.contains_key(&key)
        {
            inner.finished_roots.pop_first();
        }
        inner.finished_roots.insert(
            key,
            FinishedIngressRoot {
                data_commitment: target.data_commitment,
                data_root: target.data_root,
                data_size: target.data_size,
                ingress_root,
            },
        );
    }

    pub(crate) fn finished_ingress_root(&self, target: ProofTarget) -> Option<IngressRoot> {
        let inner = self.read();
        let finished =
            inner
                .finished_roots
                .get(&(target.tx_id, target.chunk_start, target.chunk_end))?;
        (finished.data_commitment == target.data_commitment
            && finished.data_root == target.data_root
            && finished.data_size == target.data_size)
            .then_some(finished.ingress_root)
    }

    pub(crate) fn forget_finished_ingress_root(
        &self,
        tx_id: H256,
        chunk_start: u32,
        chunk_end: u32,
    ) {
        self.write()
            .finished_roots
            .remove(&(tx_id, chunk_start, chunk_end));
    }

    fn try_acquire_inner(
        &self,
        tx_id: H256,
        data_commitment: DataCommitment,
        chunk_start: u32,
        chunk_end: u32,
        record_pending: bool,
    ) -> Option<IngressProofGenerationLease> {
        if chunk_start >= chunk_end {
            return None;
        }
        let mut inner = self.write();
        let active = inner.active.entry(tx_id).or_default();
        if active
            .iter()
            .any(|&(start, end)| chunk_start < end && start < chunk_end)
        {
            if record_pending {
                inner
                    .pending_checks
                    .entry(tx_id)
                    .or_default()
                    .insert((chunk_start, chunk_end));
            }
            return None;
        }
        active.push((chunk_start, chunk_end));
        Some(IngressProofGenerationLease {
            state: self.clone(),
            tx_id,
            data_commitment,
            chunk_start,
            chunk_end,
        })
    }

    pub fn try_acquire(
        &self,
        tx_id: H256,
        data_commitment: DataCommitment,
        chunk_start: u32,
        chunk_end: u32,
    ) -> Option<IngressProofGenerationLease> {
        self.try_acquire_inner(tx_id, data_commitment, chunk_start, chunk_end, false)
    }

    /// Acquires an upload-path lease or atomically records a recheck for the
    /// lease holder. The record and active lease share one lock, so release
    /// cannot pass between the failed acquisition and the recheck record.
    pub(crate) fn try_acquire_or_record_pending_check(
        &self,
        tx_id: H256,
        data_commitment: DataCommitment,
        chunk_start: u32,
        chunk_end: u32,
    ) -> Option<IngressProofGenerationLease> {
        self.try_acquire_inner(tx_id, data_commitment, chunk_start, chunk_end, true)
    }

    pub(crate) fn try_acquire_root_check(
        &self,
        data_commitment: DataCommitment,
    ) -> Option<IngressProofRootCheckLease> {
        let mut inner = self.write();
        if !inner.active_root_checks.insert(data_commitment) {
            inner.pending_root_checks.insert(data_commitment);
            return None;
        }
        Some(IngressProofRootCheckLease {
            state: self.clone(),
            data_commitment,
            released: false,
        })
    }

    /// Coalesces an arrival into the active root check without acquiring a
    /// second lease. The readiness queue uses this before applying backpressure.
    pub(crate) fn record_pending_root_check_if_active(
        &self,
        data_commitment: DataCommitment,
    ) -> bool {
        let mut inner = self.write();
        if !inner.active_root_checks.contains(&data_commitment) {
            return false;
        }
        inner.pending_root_checks.insert(data_commitment);
        true
    }

    #[cfg(test)]
    pub(crate) fn whole_range_check_count(&self) -> usize {
        self.read().whole_range_checks
    }

    #[cfg(test)]
    pub(crate) fn record_whole_range_check(&self) {
        self.write().whole_range_checks += 1;
    }

    #[cfg(test)]
    pub(crate) fn assigned_range_check_count(&self) -> usize {
        self.read().assigned_range_checks
    }

    #[cfg(test)]
    pub(crate) fn record_assigned_range_check(&self) {
        self.write().assigned_range_checks += 1;
    }

    #[cfg(test)]
    pub(crate) fn is_generating(&self, tx_id: H256, chunk_start: u32, chunk_end: u32) -> bool {
        self.read().active.get(&tx_id).is_some_and(|ranges| {
            ranges
                .iter()
                .any(|&(start, end)| chunk_start < end && start < chunk_end)
        })
    }

    #[cfg(test)]
    pub(crate) fn has_pending_check(&self, tx_id: H256, chunk_start: u32, chunk_end: u32) -> bool {
        self.read()
            .pending_checks
            .get(&tx_id)
            .is_some_and(|ranges| ranges.contains(&(chunk_start, chunk_end)))
    }

    /// Reserves one bounded, monotonic retry for a failed generation attempt.
    /// Concurrent failures coalesce, and persistent failures stop after the
    /// capped sequence instead of creating an unbounded retry loop.
    pub(crate) fn reserve_retry(&self, tx_id: H256) -> Option<Duration> {
        const MAX_RETRIES: u8 = 6;
        let mut inner = self.write();
        if inner.retry_scheduled.contains(&tx_id) {
            return None;
        }
        let attempt = *inner.retry_attempts.get(&tx_id).unwrap_or(&0);
        if attempt >= MAX_RETRIES {
            return None;
        }
        inner.retry_attempts.insert(tx_id, attempt + 1);
        inner.retry_scheduled.insert(tx_id);
        Some(Duration::from_secs(1_u64 << attempt))
    }

    pub(crate) fn mark_retry_dispatched(&self, tx_id: H256) {
        self.write().retry_scheduled.remove(&tx_id);
    }

    pub(crate) fn clear_retries(&self, tx_id: H256) {
        let mut inner = self.write();
        inner.retry_attempts.remove(&tx_id);
        inner.retry_scheduled.remove(&tx_id);
    }
}

pub(crate) struct IngressProofRootCheckLease {
    state: IngressProofGenerationState,
    data_commitment: DataCommitment,
    released: bool,
}

impl IngressProofRootCheckLease {
    /// Returns `true` when a chunk arrived during the last check, so the caller
    /// must check again. Otherwise releases the lease under the same lock, so a
    /// later arrival takes a new lease and its check is not lost.
    pub(crate) fn take_pending_or_release(&mut self) -> bool {
        let mut inner = self.state.write();
        if inner.pending_root_checks.remove(&self.data_commitment) {
            return true;
        }
        inner.active_root_checks.remove(&self.data_commitment);
        self.released = true;
        false
    }
}

impl Drop for IngressProofRootCheckLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut inner = self.state.write();
        inner.active_root_checks.remove(&self.data_commitment);
        inner.pending_root_checks.remove(&self.data_commitment);
    }
}

pub struct IngressProofGenerationLease {
    state: IngressProofGenerationState,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
}

impl IngressProofGenerationLease {
    pub(crate) fn generation_state(&self) -> &IngressProofGenerationState {
        &self.state
    }
}

impl Drop for IngressProofGenerationLease {
    fn drop(&mut self) {
        let (pending_check, sender) = {
            let mut inner = self.state.write();
            if let Some(active) = inner.active.get_mut(&self.tx_id) {
                active.retain(|range| *range != (self.chunk_start, self.chunk_end));
                if active.is_empty() {
                    inner.active.remove(&self.tx_id);
                }
            }
            let (pending_check, remove_empty) = if let Some(ranges) =
                inner.pending_checks.get_mut(&self.tx_id)
            {
                let before = ranges.len();
                ranges.retain(|&(start, end)| !(start < self.chunk_end && self.chunk_start < end));
                (before != ranges.len(), ranges.is_empty())
            } else {
                (false, false)
            };
            if remove_empty {
                inner.pending_checks.remove(&self.tx_id);
            }
            (pending_check, inner.chunk_ingress_sender.clone())
        };
        if !pending_check {
            return;
        }
        let Some(sender) = sender else {
            warn!(
                proof.data_commitment = ?self.data_commitment,
                "Cannot schedule ingress-proof check without a chunk-ingress sender"
            );
            return;
        };
        if let Err(error) =
            sender.send_traced(ChunkIngressMessage::TryGenerateProofsForTxs(vec![(
                self.tx_id,
                self.data_commitment,
            )]))
        {
            warn!(
                proof.data_commitment = ?self.data_commitment,
                ?error,
                "Failed to schedule ingress-proof check after generation contention"
            );
        }
    }
}

/// Errors that can occur when ingesting an external ingress proof.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IngressProofError {
    /// The proofs signature is invalid
    #[error("Ingress proof signature is invalid")]
    InvalidSignature,
    /// There was a database error storing the proof
    #[error("Database error: {0}")]
    DatabaseError(String),
    /// The proof does not come from a staked address
    #[error("Unstaked address")]
    UnstakedAddress,
    /// The ingress proof is anchored to an expired (too old) block
    #[error("Invalid anchor: {0}")]
    InvalidAnchor(BlockHash),
    /// The ingress proof is anchored to a block this node has not imported yet.
    /// Distinct from [`Self::InvalidAnchor`]: the sender is not at fault, we are
    /// behind. Callers should park the proof and retry once the block is known.
    #[error("Unknown anchor: {0}")]
    UnknownAnchor(BlockHash),
    /// The service is at capacity and rejected the proof. Distinct from a
    /// network failure: the peer is fine, the receiver is just saturated.
    /// Callers should retry later.
    #[error("Ingress proof service overloaded")]
    Overloaded,
    /// Catch-all variant for other errors.
    #[error("Ingress proof error: {0}")]
    Other(String),
}

/// Errors that can occur when generating an ingress proof locally.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IngressProofGenerationError {
    /// Node is not staked in the current epoch - this is expected behavior for unstaked nodes.
    #[error("Node is not staked in current epoch")]
    NodeNotStaked,
    /// Proof generation is already in progress for this commitment.
    #[error("Proof generation already in progress")]
    AlreadyGenerating,
    /// Invalid data size for the transaction.
    #[error("Invalid data size: {0}")]
    InvalidDataSize(String),
    /// The cached commitment was removed before proof generation could begin.
    #[error("Cached data root is no longer available")]
    DataRootUnavailable,
    /// Validated compact leaves have not arrived for every expected position.
    #[error("Compact ingress leaves are incomplete")]
    IncompleteLeaves,
    /// Failed to generate the proof.
    #[error("Proof generation failed: {0}")]
    GenerationFailed(String),
    /// The latest migrated block is below the signing floor for the live tip.
    /// Signing now would expire the proof before its transaction can migrate.
    #[error(
        "migrated anchor height {anchor_height} is below the signing floor {min_anchor_height}"
    )]
    MigratedAnchorTooOld {
        anchor_height: u64,
        min_anchor_height: u64,
    },
}

impl IngressProofGenerationError {
    /// Returns true if this error is benign (e.g., node not staked) and should be logged at debug level.
    pub fn is_benign(&self) -> bool {
        matches!(
            self,
            Self::NodeNotStaked
                | Self::AlreadyGenerating
                | Self::DataRootUnavailable
                | Self::IncompleteLeaves
                | Self::MigratedAnchorTooOld { .. }
        )
    }
}

impl ChunkIngressServiceInner {
    #[tracing::instrument(level = "trace", skip_all, fields(data_root = %ingress_proof.data_root, data_size = ingress_proof.data_size))]
    pub(crate) fn handle_ingest_ingress_proof(
        &self,
        ingress_proof: IngressProof,
    ) -> Result<bool, IngressProofError> {
        self.handle_ingest_ingress_proof_with_before_park(ingress_proof, None, || {})
    }

    fn handle_ingest_ingress_proof_with_before_park(
        &self,
        ingress_proof: IngressProof,
        original_parked_at_height: Option<u64>,
        before_park: impl FnOnce(),
    ) -> Result<bool, IngressProofError> {
        // A foreign signed payload is invalid independently of whether its
        // signature recovers, so no cache read or signer recovery happens first.
        if ingress_proof.chain_id != self.config.consensus.chain_id {
            return Err(IngressProofError::InvalidSignature);
        }
        let geometry = self.config.data_tree_geometry();
        let data_commitment = ingress_proof
            .data_commitment(&geometry)
            .map_err(|_| IngressProofError::InvalidSignature)?;
        let chunk_count = geometry
            .chunk_count(ingress_proof.data_size)
            .map_err(|_| IngressProofError::InvalidSignature)?;
        if ingress_proof.chunk_start >= ingress_proof.chunk_end
            || ingress_proof.chunk_end > chunk_count
        {
            return Err(IngressProofError::InvalidSignature);
        }
        let address = ingress_proof
            .recover_signer(&geometry)
            .map_err(|_| IngressProofError::InvalidSignature)?;

        // Reject proofs from addresses not staked or pending stake (spam protection)
        let block_tree = self.block_tree_read_guard.read();
        let epoch_snapshot = block_tree.canonical_epoch_snapshot();
        let commitment_snapshot = block_tree.canonical_commitment_snapshot();
        drop(block_tree);

        if !epoch_snapshot.is_staked(address) && !commitment_snapshot.is_staked(address) {
            return Err(IngressProofError::UnstakedAddress);
        }
        let signer_cap = if epoch_snapshot
            .get_partition_assignments(address)
            .iter()
            .any(|assignment| assignment.ledger_id == Some(DataLedger::Submit.into()))
        {
            self.config
                .mempool
                .max_pending_ingress_proofs_per_submit_assigned_signer
        } else {
            self.config.mempool.max_pending_ingress_proofs_per_signer
        };

        // First reject expired anchors using any known branch. Unknown and
        // live non-canonical anchors both wait for this node's chain choice.
        let anchor_height = match Self::validate_ingress_proof_anchor_static(
            &self.block_tree_read_guard,
            &self.irys_db,
            &self.config,
            &ingress_proof,
        ) {
            Ok(height) => Some(height),
            Err(IngressProofError::UnknownAnchor(_)) => None,
            Err(error) => return Err(error),
        };
        let parked_at_height = match original_parked_at_height {
            Some(height) => height,
            None => self
                .block_tree_read_guard
                .latest_canonical_block_height()
                .ok_or_else(|| {
                    IngressProofError::Other(
                        "unable to get canonical chain from block tree".to_owned(),
                    )
                })?,
        };

        let cached_data_root = self
            .irys_db
            .view_cache_eyre(|tx| cached_data_root_by_commitment(tx, data_commitment))
            .map_err(|error| IngressProofError::DatabaseError(error.to_string()))?;
        if cached_data_root.as_ref().is_some_and(|cached| {
            cached.data_root != ingress_proof.data_root
                || cached.data_size != ingress_proof.data_size
        }) {
            return Err(IngressProofError::InvalidSignature);
        }
        if cached_data_root
            .as_ref()
            .is_none_or(|cached| !cached.txid_set.contains(&ingress_proof.tx_id))
        {
            let (tx_id, root, size) = (
                ingress_proof.tx_id,
                ingress_proof.data_root,
                ingress_proof.data_size,
            );
            return self.park_and_maybe_drain(
                ingress_proof,
                address,
                signer_cap,
                anchor_height,
                parked_at_height,
                PendingProofKey::Tx(tx_id),
                before_park,
                || {
                    self.irys_db
                        .view_cache_eyre(|tx| {
                            Ok(
                                cached_data_root_by_commitment(tx, data_commitment)?.is_some_and(
                                    |cached| {
                                        cached.txid_set.contains(&tx_id)
                                            && cached.data_root == root
                                            && cached.data_size == size
                                    },
                                ),
                            )
                        })
                        .map_err(|error| IngressProofError::DatabaseError(error.to_string()))
                },
            );
        }

        let canonical_anchor_height = crate::anchor_validation::get_anchor_height(
            &self.block_tree_read_guard,
            &self.irys_db,
            ingress_proof.anchor,
            true,
        )
        .map_err(|error| IngressProofError::DatabaseError(error.to_string()))?;
        let Some(new_anchor_height) = canonical_anchor_height else {
            let anchor = ingress_proof.anchor;
            debug!(
                ingress_proof.data_root = ?ingress_proof.data_root,
                ingress_proof.anchor = ?anchor,
                ?anchor_height,
                "parking ingress proof until its anchor becomes canonical"
            );
            return self.park_and_maybe_drain(
                ingress_proof,
                address,
                signer_cap,
                anchor_height,
                parked_at_height,
                PendingProofKey::Anchor(anchor),
                before_park,
                || {
                    // The pool mutex is released before the tree lookup. Every path
                    // follows this order so canonical advancement cannot deadlock a
                    // concurrent pending-proof drain.
                    crate::anchor_validation::get_anchor_height(
                        &self.block_tree_read_guard,
                        &self.irys_db,
                        anchor,
                        true,
                    )
                    .map(|height| height.is_some())
                    .map_err(|error| IngressProofError::DatabaseError(error.to_string()))
                },
            );
        };

        let latest_height = self
            .block_tree_read_guard
            .latest_canonical_block_height()
            .ok_or_else(|| {
                IngressProofError::Other("unable to get canonical chain from block tree".to_owned())
            })?;
        let anchor_expiry_depth = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let minimum_valid_anchor_height = latest_height.saturating_sub(anchor_expiry_depth);
        let store_outcome = store_ingress_proof_with_retry(
            &self.irys_db,
            ingress_proof.tx_id,
            address,
            ingress_proof.anchor,
            Some(new_anchor_height),
            |anchor| {
                crate::anchor_validation::get_anchor_height(
                    &self.block_tree_read_guard,
                    &self.irys_db,
                    anchor,
                    true,
                )
            },
            |rw_tx, anchor_heights| {
                irys_database::store_external_ingress_proof_checked(
                    rw_tx,
                    &ingress_proof,
                    address,
                    &geometry,
                    Some(new_anchor_height),
                    minimum_valid_anchor_height,
                    anchor_expiry_depth / 2,
                    |anchor| Ok(anchor_heights.get(&anchor).copied().flatten()),
                )
            },
        )
        .map_err(|e| {
            tracing::error!(
                ingress_proof.data_commitment = ?data_commitment,
                "Failed to store ingress proof data commitment: {:?}",
                e
            );
            IngressProofError::DatabaseError(e.to_string())
        })?;

        if store_outcome == StoreOutcome::DroppedAsDuplicate {
            return Ok(true);
        }
        if store_outcome == StoreOutcome::RejectedOverLimit {
            return Ok(false);
        }

        let gossip_sender = &self.service_senders.gossip_broadcast;
        let gossip_broadcast_message =
            GossipBroadcastMessageV2::ingress_proof(ingress_proof, &geometry);

        if let Err(error) = gossip_sender.send_traced(gossip_broadcast_message) {
            tracing::error!(
                "Failed to send gossip data for ingress proof data_commitment {:?}: {:?}",
                data_commitment,
                error
            );
        }

        Ok(true)
    }

    #[expect(clippy::too_many_arguments)]
    fn park_and_maybe_drain(
        &self,
        proof: IngressProof,
        signer: IrysAddress,
        signer_cap: usize,
        anchor_height: Option<u64>,
        parked_at_height: u64,
        key: PendingProofKey,
        before_park: impl FnOnce(),
        ready_after_park: impl FnOnce() -> Result<bool, IngressProofError>,
    ) -> Result<bool, IngressProofError> {
        let geometry = self.config.data_tree_geometry();
        let proof_id = proof.id(&geometry);
        before_park();
        let parked = self
            .pending_ingress_proofs
            .lock()
            .expect("pending ingress proofs lock poisoned")
            .put(
                proof,
                signer,
                signer_cap,
                anchor_height,
                parked_at_height,
                &geometry,
            );
        if !parked {
            if let PendingProofKey::Anchor(anchor) = key {
                debug!(ingress_proof.anchor = ?anchor, "pending ingress proof rejected at capacity");
            }
            return Ok(false);
        }
        if ready_after_park()? {
            self.drain_pending_ingress_proofs(key, Some(proof_id))
                .unwrap_or(Ok(false))
        } else {
            Ok(false)
        }
    }

    fn drain_pending_ingress_proofs(
        &self,
        key: PendingProofKey,
        result_for: Option<H256>,
    ) -> Option<Result<bool, IngressProofError>> {
        // Resolve canonical state before taking the pool mutex. Ingress never
        // holds the pool mutex while acquiring the block-tree lock.
        let Some(latest_height) = self.block_tree_read_guard.latest_canonical_block_height() else {
            if matches!(key, PendingProofKey::Anchor(_)) {
                warn!("Unable to prune pending ingress proofs without a canonical tip");
            }
            return None;
        };
        let expiry = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        if let PendingProofKey::Anchor(anchor) = key {
            match crate::anchor_validation::get_anchor_height(
                &self.block_tree_read_guard,
                &self.irys_db,
                anchor,
                true,
            ) {
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(error) => {
                    warn!(
                        ?anchor,
                        ?error,
                        "Unable to resolve pending ingress proof anchor"
                    );
                    return None;
                }
            }
        }
        let pending = {
            let mut pool = self
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock poisoned");
            match key {
                PendingProofKey::Anchor(anchor) => {
                    pool.take_for_anchor(anchor, latest_height, expiry)
                }
                PendingProofKey::Tx(tx_id) => pool.take_for_tx(tx_id, latest_height, expiry),
            }
        };
        let geometry = self.config.data_tree_geometry();
        let mut requested_result = None;
        for entry in pending {
            let proof_id_matches =
                result_for.is_some_and(|wanted| entry.proof.id(&geometry) == wanted);
            let proof_anchor = entry.proof.anchor;
            let result = self.handle_ingest_ingress_proof_with_before_park(
                entry.proof,
                Some(entry.parked_at_height),
                || {},
            );
            if proof_id_matches {
                requested_result = Some(result);
            } else if let Err(error) = result {
                match key {
                    PendingProofKey::Anchor(_) => warn!(
                        proof.anchor = ?proof_anchor,
                        "Failed to ingest parked ingress proof after its anchor became known: {error:?}"
                    ),
                    PendingProofKey::Tx(tx_id) => warn!(
                        ?tx_id,
                        ?error,
                        "Failed to ingest parked ingress proof after tx arrival"
                    ),
                }
            }
        }
        requested_result
    }

    /// Re-ingest proofs parked for `anchor` after its chain status changes.
    pub(crate) fn process_pending_ingress_proofs(&self, anchor: BlockHash) {
        let _ = self.drain_pending_ingress_proofs(PendingProofKey::Anchor(anchor), None);
    }

    pub(crate) fn process_pending_ingress_proofs_for_tx(&self, tx_id: H256) {
        let _ = self.drain_pending_ingress_proofs(PendingProofKey::Tx(tx_id), None);
    }

    pub(crate) fn validate_ingress_proof_anchor_static(
        block_tree_read_guard: &BlockTreeReadGuard,
        irys_db: &DatabaseProvider,
        config: &Config,
        ingress_proof: &IngressProof,
    ) -> Result<u64, IngressProofError> {
        let latest_height = block_tree_read_guard
            .latest_canonical_block_height()
            .ok_or_else(|| {
                IngressProofError::Other("unable to get canonical chain from block tree".to_owned())
            })?;

        // TODO: add an ingress proof invalid LRU, like we have for txs
        let anchor_height = crate::anchor_validation::get_anchor_height(
            block_tree_read_guard,
            irys_db,
            ingress_proof.anchor,
            false, /* does not need to be canonical */
        )
        .map_err(|db_err| IngressProofError::DatabaseError(db_err.to_string()))?
        .ok_or(IngressProofError::UnknownAnchor(ingress_proof.anchor))?;

        let min_anchor_height = latest_height
            .saturating_sub(config.consensus.mempool.ingress_proof_anchor_expiry_depth as u64);

        if anchor_height < min_anchor_height {
            warn!(
                "Ingress proof anchor {} has height {}, which is too old (min: {})",
                ingress_proof.anchor, anchor_height, min_anchor_height
            );
            Err(IngressProofError::InvalidAnchor(ingress_proof.anchor))
        } else {
            Ok(anchor_height)
        }
    }

    pub(crate) fn is_ingress_proof_expired_static(
        block_tree_read_guard: &BlockTreeReadGuard,
        irys_db: &DatabaseProvider,
        config: &Config,
        ingress_proof: &IngressProof,
    ) -> ProofCheckResult {
        let expired_or_invalid = match Self::validate_ingress_proof_anchor_static(
            block_tree_read_guard,
            irys_db,
            config,
            ingress_proof,
        ) {
            Ok(_) => {
                debug!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    "Ingress proof anchor is valid"
                );
                false
            }
            Err(
                ref err @ (IngressProofError::InvalidAnchor(_)
                | IngressProofError::UnknownAnchor(_)
                | IngressProofError::InvalidSignature
                | IngressProofError::UnstakedAddress),
            ) => {
                warn!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    ingress_proof.anchor = ?ingress_proof.anchor,
                    %err,
                    "Ingress proof is expired or invalid and is going to be pruned"
                );
                true
            }
            Err(IngressProofError::Overloaded) => {
                warn!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    "Ingress proof service overloaded during expiration validation"
                );
                false
            }
            Err(IngressProofError::DatabaseError(message) | IngressProofError::Other(message)) => {
                // Don't do anything, we don't know the proof status
                error!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    "Error during ingress proof expiration validation: {message}"
                );
                false
            }
        };
        ProofCheckResult { expired_or_invalid }
    }
}

#[derive(Clone, Copy)]
enum PendingProofKey {
    Anchor(BlockHash),
    Tx(H256),
}

#[derive(Copy, Clone, Debug)]
pub struct ProofCheckResult {
    /// Whether the proof is expired/invalid and should be pruned
    pub expired_or_invalid: bool,
}

impl ProofCheckResult {
    pub fn is_expired(&self) -> bool {
        self.expired_or_invalid
    }
}

/// The latest migrated block, as the anchor of a new or reanchored proof.
///
/// Reads the block index first, then the canonical tip, so a tip move between
/// the two reads raises the signing floor.
///
/// # Errors
///
/// Returns [`IngressProofGenerationError::MigratedAnchorTooOld`] when that
/// block is below [`min_signing_anchor_height`].
pub(crate) fn latest_migrated_anchor(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    config: &Config,
) -> Result<(u64, H256), IngressProofGenerationError> {
    let (anchor_height, anchor) = block_index_guard
        .read()
        .try_latest_item()
        .map_err(|error| {
            IngressProofGenerationError::GenerationFailed(format!(
                "cannot read the block index to select an ingress proof anchor: {error}"
            ))
        })?
        .map(|(height, item)| (height, item.block_hash))
        .ok_or_else(|| {
            IngressProofGenerationError::GenerationFailed(
                "block index is empty; cannot select a migrated ingress proof anchor".to_string(),
            )
        })?;
    let tip_height = live_tip_height(block_tree_guard)?;
    let anchor = select_migrated_anchor(tip_height, anchor_height, anchor, config)?;
    Ok((anchor_height, anchor))
}

/// Accepts `anchor` when its height meets the signing floor for `tip_height`.
pub(crate) fn select_migrated_anchor(
    tip_height: u64,
    anchor_height: u64,
    anchor: H256,
    config: &Config,
) -> Result<H256, IngressProofGenerationError> {
    let min_anchor_height = min_signing_anchor_height(tip_height, config);
    if anchor_height < min_anchor_height {
        return Err(IngressProofGenerationError::MigratedAnchorTooOld {
            anchor_height,
            min_anchor_height,
        });
    }
    Ok(anchor)
}

/// Lowest anchor height for a proof signed while the canonical tip is at
/// `tip_height`.
///
/// A transaction confirmed at the tip migrates `block_migration_depth` blocks
/// later. The proof must stay inside the anchor window until then.
pub(crate) fn min_signing_anchor_height(tip_height: u64, config: &Config) -> u64 {
    crate::tx_selector::helpers::min_ingress_proof_anchor_height(
        tip_height.saturating_add(u64::from(config.consensus.block_migration_depth)),
        config,
    )
}

#[cfg(test)]
thread_local! {
    static POST_STORE_SIGNING_FLOOR_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs a one-shot hook. The next post-store signing-floor read runs it, then clears it.
#[cfg(test)]
pub(crate) fn set_post_store_signing_floor_hook(hook: impl FnOnce() + 'static) {
    POST_STORE_SIGNING_FLOOR_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

/// Clears a hook that the post-store read did not run.
#[cfg(test)]
pub(crate) fn clear_post_store_signing_floor_hook() {
    POST_STORE_SIGNING_FLOOR_HOOK.with(|slot| {
        slot.borrow_mut().take();
    });
}

/// Drops a leftover post-store hook at the end of a test.
#[cfg(test)]
#[must_use = "the guard clears the post-store signing-floor hook"]
pub(crate) struct PostStoreSigningFloorHookGuard;

#[cfg(test)]
impl Drop for PostStoreSigningFloorHookGuard {
    fn drop(&mut self) {
        clear_post_store_signing_floor_hook();
    }
}

/// Runs once after a local proof store commits, before the signing-floor read.
#[cfg(test)]
fn invoke_post_store_signing_floor_hook() {
    let hook = POST_STORE_SIGNING_FLOOR_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
thread_local! {
    static STORE_TIP_SAMPLE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs a one-shot hook. The next store-tip sample runs it, then clears it.
#[cfg(test)]
pub(crate) fn set_store_tip_sample_hook(hook: impl FnOnce() + 'static) {
    STORE_TIP_SAMPLE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

/// Clears a hook that the store-tip sample did not run.
#[cfg(test)]
pub(crate) fn clear_store_tip_sample_hook() {
    STORE_TIP_SAMPLE_HOOK.with(|slot| {
        slot.borrow_mut().take();
    });
}

/// Drops a leftover store-tip sample hook at the end of a test.
#[cfg(test)]
#[must_use = "the guard clears the store-tip sample hook"]
pub(crate) struct StoreTipSampleHookGuard;

#[cfg(test)]
impl Drop for StoreTipSampleHookGuard {
    fn drop(&mut self) {
        clear_store_tip_sample_hook();
    }
}

/// Runs once at the start of a store-tip sample, before that sample reads the tip.
#[cfg(test)]
pub(crate) fn invoke_store_tip_sample_hook() {
    let hook = STORE_TIP_SAMPLE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub fn generate_and_store_ingress_proof(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_state: &IngressProofGenerationState,
) -> Result<(IngressProof, StoreOutcome), IngressProofGenerationError> {
    // Resolve readiness before taking the exclusion lease. A caller holding
    // the lease with an incomplete snapshot could otherwise race the final
    // leaf writer, causing that writer to drop its only generation wake-up.
    let leaves = load_complete_ingress_chunk_roots(
        db,
        data_commitment,
        config.irys_signer().address(),
        chunk_start,
        chunk_end,
        config.consensus.chunk_size,
    )?;
    let generation_lease = generation_state
        .try_acquire(tx_id, data_commitment, chunk_start, chunk_end)
        .ok_or(IngressProofGenerationError::AlreadyGenerating)?;
    generate_and_store_ingress_proof_from_chunk_roots(
        ProofContext {
            block_tree: block_tree_guard,
            block_index: block_index_guard,
            db,
            config,
        },
        tx_id,
        data_commitment,
        chunk_start,
        chunk_end,
        None,
        leaves,
        gossip_sender,
        generation_lease,
        || {},
        || {
            // Placements are not resolved on this path. This tip tightens the
            // store floor. The sign step reads the index again.
            Ok((live_tip_height(block_tree_guard)?, ()))
        },
        |_, ()| Ok(()),
    )
}

pub(crate) fn live_tip_height(
    block_tree_guard: &BlockTreeReadGuard,
) -> Result<u64, IngressProofGenerationError> {
    block_tree_guard
        .latest_canonical_block_height()
        .ok_or_else(|| {
            IngressProofGenerationError::GenerationFailed(
                "block tree has no canonical tip; cannot check the ingress proof anchor"
                    .to_string(),
            )
        })
}

const INGRESS_PROOF_STORE_RETRIES: usize = 3;

pub(crate) fn store_ingress_proof_with_retry<T>(
    db: &DatabaseProvider,
    tx_id: H256,
    address: IrysAddress,
    incoming_anchor: H256,
    incoming_anchor_height: Option<u64>,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    store: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &BTreeMap<H256, Option<u64>>,
    ) -> eyre::Result<T>,
) -> eyre::Result<T> {
    store_ingress_proof_with_pre_write(
        db,
        tx_id,
        address,
        incoming_anchor,
        incoming_anchor_height,
        anchor_height,
        || Ok(()),
        store,
    )
}

/// Same retry as [`store_ingress_proof_with_retry`]. `before_write` runs after
/// the anchor snapshot and before each cache write opens.
///
/// A signing caller samples the canonical tip there. The write then checks the
/// signing floor against that height and does not take the block-tree lock.
#[expect(
    clippy::too_many_arguments,
    reason = "the pre-write step samples state that the open cache write must not lock"
)]
pub(crate) fn store_ingress_proof_with_pre_write<T>(
    db: &DatabaseProvider,
    tx_id: H256,
    address: IrysAddress,
    incoming_anchor: H256,
    incoming_anchor_height: Option<u64>,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    mut before_write: impl FnMut() -> eyre::Result<()>,
    mut store: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &BTreeMap<H256, Option<u64>>,
    ) -> eyre::Result<T>,
) -> eyre::Result<T> {
    for _ in 0..=INGRESS_PROOF_STORE_RETRIES {
        // The cache view is intentionally separate from the later write transaction.
        let stored_anchors = db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(tx, tx_id, address)?
                .into_iter()
                .map(|compact| compact.proof.anchor)
                .collect::<BTreeSet<_>>())
        })?;
        let mut anchor_heights = BTreeMap::from([(incoming_anchor, incoming_anchor_height)]);
        for &anchor in &stored_anchors {
            if let std::collections::btree_map::Entry::Vacant(entry) = anchor_heights.entry(anchor)
            {
                entry.insert(anchor_height(anchor)?);
            }
        }
        before_write()?;
        let outcome = db.update_cache_eyre(|tx| {
            // MDBX serializes writers, so a missing anchor was committed after the snapshot.
            let mut cursor = tx.cursor_dup_read::<IngressProofs>()?;
            for entry in cursor.walk_dup(
                Some(tx_id),
                Some(IngressProofSubKey {
                    address,
                    chunk_start: 0,
                }),
            )? {
                let (_, compact) = entry?;
                if compact.address != address {
                    break;
                }
                if !stored_anchors.contains(&compact.proof.anchor) {
                    return Ok(None);
                }
            }
            store(tx, &anchor_heights).map(Some)
        })?;
        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
    }
    eyre::bail!("ingress proof store raced with concurrent writes after 3 retries")
}

#[derive(Default)]
pub(crate) struct OwnProofs {
    pub(crate) fresh: Vec<IngressProof>,
    pub(crate) live_stale: Vec<IngressProof>,
    pub(crate) dead: Vec<IngressProof>,
}

/// Height a same-range re-anchor would sign.
/// The canonical tip when the block index is empty or unreadable.
pub(crate) fn reanchor_signing_height(block_index: &BlockIndexReadGuard, tip_height: u64) -> u64 {
    match block_index.read().try_latest_item() {
        Ok(Some((height, _item))) => height,
        Ok(None) | Err(_) => tip_height,
    }
}

impl<'a> ProofContext<'a> {
    pub(crate) fn latest_migrated_anchor(self) -> Result<(u64, H256), IngressProofGenerationError> {
        latest_migrated_anchor(self.block_tree, self.block_index, self.config)
    }

    fn classify_own_proofs_inner(
        self,
        tx_id: H256,
        minimum: u64,
        tip_height: u64,
        margin: u64,
        skip_unreadable_anchors: bool,
    ) -> eyre::Result<OwnProofs> {
        let local_address = self.config.irys_signer().address();
        let proofs = self
            .db
            .view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, local_address))?;
        // `minimum` is the canonical expiry floor. Freshness uses the signing height.
        let signing_height = reanchor_signing_height(self.block_index, tip_height);
        let mut classified = OwnProofs::default();
        for compact in proofs {
            let anchor_height = match crate::anchor_validation::get_anchor_height(
                self.block_tree,
                self.db,
                compact.proof.anchor,
                true,
            ) {
                Ok(height) => height,
                Err(error) if skip_unreadable_anchors => {
                    warn!(%tx_id, ?error, "Skipped unreadable stored ingress proof");
                    continue;
                }
                Err(error) => return Err(error),
            };
            match anchor_height {
                Some(height)
                    if height >= minimum && signing_height <= height.saturating_add(margin) =>
                {
                    classified.fresh.push(compact.proof.clone());
                }
                Some(height) if height >= minimum => {
                    classified.live_stale.push(compact.proof.clone());
                }
                Some(_) | None => classified.dead.push(compact.proof.clone()),
            }
        }
        Ok(classified)
    }

    pub(crate) fn classify_own_proofs(
        self,
        tx_id: H256,
        minimum: u64,
        tip_height: u64,
        margin: u64,
    ) -> eyre::Result<OwnProofs> {
        self.classify_own_proofs_inner(tx_id, minimum, tip_height, margin, false)
    }

    /// Loads locally stored proofs for `tx_id` whose canonical anchor meets
    /// `minimum`, skipping individual proofs whose anchor cannot be read so
    /// one unreadable anchor does not abort upload proof generation for the tx.
    pub(crate) fn usable_local_proofs_lenient(
        self,
        tx_id: H256,
        minimum: u64,
        tip_height: u64,
    ) -> eyre::Result<Vec<IngressProof>> {
        Ok(self
            .classify_own_proofs_inner(tx_id, minimum, tip_height, u64::MAX, true)?
            .fresh)
    }

    /// Finds a finished or sibling-tx exact-range ingress root for this node's
    /// signer so the caller can sign without re-reading leaves or chunk bodies.
    pub(crate) fn find_reusable_root(
        self,
        generation_state: &IngressProofGenerationState,
        target: ProofTarget,
    ) -> eyre::Result<Option<IngressRoot>> {
        if let Some(root) = generation_state.finished_ingress_root(target) {
            return Ok(Some(root));
        }
        let signer = self.config.irys_signer().address();
        self.db.view_cache_eyre(|tx| {
            let Some(cached) = tx.get::<CachedDataRoots>(target.data_commitment)? else {
                return Ok(None);
            };
            if !cached.txid_set.contains(&target.tx_id)
                || cached.data_root != target.data_root
                || cached.data_size != target.data_size
            {
                return Ok(None);
            }
            let mut tx_ids = cached.txid_set;
            tx_ids.sort_unstable();
            tx_ids.dedup();
            for source_tx_id in tx_ids {
                if source_tx_id == target.tx_id {
                    continue;
                }
                for compact in ingress_proofs_by_tx_signer(tx, source_tx_id, signer)? {
                    let source = &compact.proof;
                    if source.data_root == target.data_root
                        && source.data_size == target.data_size
                        && source.chunk_start == target.chunk_start
                        && source.chunk_end == target.chunk_end
                    {
                        return Ok(Some(source.ingress_root));
                    }
                }
            }
            Ok(None)
        })
    }

    /// True when this node already has a stored proof covering
    /// `[chunk_start, chunk_end)` whose canonical anchor height is at least
    /// `minimum` and, if `fresh_against` is `Some((signing_height, margin))`,
    /// within `margin` of `signing_height`.
    pub(crate) fn has_covering_local_proof(
        self,
        tx_id: H256,
        chunk_start: u32,
        chunk_end: u32,
        minimum: u64,
        fresh_against: Option<(u64, u64)>,
    ) -> eyre::Result<bool> {
        let local_address = self.config.irys_signer().address();
        let own = self
            .db
            .view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, local_address))?;
        for compact in own {
            if compact.proof.chunk_start <= chunk_start && compact.proof.chunk_end >= chunk_end {
                let height = crate::anchor_validation::get_anchor_height(
                    self.block_tree,
                    self.db,
                    compact.proof.anchor,
                    true,
                )?;
                if height.is_some_and(|height| {
                    height >= minimum
                        && fresh_against.is_none_or(|(signing_height, margin)| {
                            signing_height <= height.saturating_add(margin)
                        })
                }) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Re-checks that the cached data root, local stake, live Submit placement,
    /// and held chunk coverage for `target` still stand before signing.
    pub(crate) fn revalidate_held_range(
        self,
        storage_modules: &StorageModulesReadGuard,
        target: ProofTarget,
        cached_placements: Option<(H256, u64, &[(u64, u32)])>,
        shutdown: Option<&AtomicBool>,
    ) -> Result<RevalidatedRange, RevalidationFailure> {
        let cached = self
            .db
            .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(target.data_commitment)?))?
            .ok_or(RevalidationFailure::DataRootRemoved)?;
        if !cached.txid_set.contains(&target.tx_id)
            || cached.data_root != target.data_root
            || cached.data_size != target.data_size
        {
            return Err(RevalidationFailure::DataRootMismatch);
        }
        let (latest_hash, latest_height, snapshot) = {
            let tree = self.block_tree.read();
            let latest = tree.get_latest_canonical_entry();
            (
                latest.block_hash(),
                latest.height(),
                tree.canonical_epoch_snapshot(),
            )
        };
        if !snapshot.is_staked(self.config.irys_signer().address()) {
            return Err(RevalidationFailure::NotStaked);
        }
        let placements = match cached_placements {
            Some((tip_hash, tip_height, existing))
                if (latest_hash, latest_height) == (tip_hash, tip_height) =>
            {
                existing.to_vec()
            }
            _ => crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
                &[target.tx_id],
                target.data_size,
                latest_hash,
                latest_height,
                self.config,
                self.block_tree,
                self.db,
                &snapshot,
            )?,
        };
        if placements.is_empty() {
            return Err(RevalidationFailure::NoLivePlacement);
        }
        let modules =
            crate::ingress_proof_coverage::live_submit_modules(storage_modules, &snapshot);
        let intervals = crate::ingress_proof_coverage::held_upload_intervals(
            self.db,
            &modules,
            target.data_commitment,
            &placements,
            target.chunk_start,
            target.chunk_end,
            shutdown,
        )?;
        if !crate::ingress_proof_coverage::range_is_held(
            &intervals,
            target.chunk_start,
            target.chunk_end,
        ) {
            return Err(RevalidationFailure::RangeNoLongerHeld);
        }
        Ok(RevalidatedRange {
            modules,
            placements,
            tip_height: latest_height,
        })
    }

    /// Stores a locally signed ingress proof under the live signing-floor
    /// invariant, runs `on_stored` once committed, checks the post-store live
    /// signing floor, and gossips on `Stored | Replaced`.
    #[expect(clippy::too_many_arguments)]
    fn store_and_gossip_signed_local_proof(
        self,
        signer: &IrysSigner,
        proof: &IngressProof,
        anchor_height: u64,
        minimum_tip: u64,
        gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
        mut store_check: impl FnMut(
            &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        ) -> eyre::Result<()>,
        on_stored: impl FnOnce(),
    ) -> Result<StoreOutcome, IngressProofGenerationError> {
        let geometry = self.config.data_tree_geometry();
        let expiry = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let store_tip_height = std::cell::Cell::new(None);
        let outcome = store_ingress_proof_with_pre_write(
            self.db,
            proof.tx_id,
            signer.address(),
            proof.anchor,
            Some(anchor_height),
            |stored_anchor| {
                crate::anchor_validation::get_anchor_height(
                    self.block_tree,
                    self.db,
                    stored_anchor,
                    true,
                )
            },
            || {
                // Sample the tip before the cache write. The check below is arithmetic.
                #[cfg(test)]
                invoke_store_tip_sample_hook();
                store_tip_height.set(Some(
                    live_tip_height(self.block_tree).map_err(eyre::Report::new)?,
                ));
                Ok(())
            },
            |rw_tx, anchor_heights| {
                store_check(rw_tx)?;
                let sampled_tip = store_tip_height
                    .get()
                    .expect("signing tip is sampled before the cache write");
                select_migrated_anchor(sampled_tip, anchor_height, proof.anchor, self.config)
                    .map_err(eyre::Report::new)?;
                let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
                    sampled_tip.max(minimum_tip).saturating_add(1),
                    self.config,
                );
                irys_database::store_ingress_proof_checked(
                    rw_tx,
                    proof,
                    signer,
                    &geometry,
                    Some(anchor_height),
                    minimum,
                    expiry / 2,
                    |stored_anchor| Ok(anchor_heights.get(&stored_anchor).copied().flatten()),
                )
            },
        )
        .map_err(|error| {
            error
                .downcast::<IngressProofGenerationError>()
                .unwrap_or_else(|error| {
                    IngressProofGenerationError::GenerationFailed(error.to_string())
                })
        })?;
        on_stored();
        if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
            // The store committed this proof. A later tip can put the anchor
            // below the signing floor; keep the proof (the sweep re-anchors it
            // or signs a fresh replacement) but report the floor miss before gossip.
            #[cfg(test)]
            invoke_post_store_signing_floor_hook();
            // Takes the block-tree read lock; call outside a cache write.
            let tip_height = live_tip_height(self.block_tree)?;
            select_migrated_anchor(tip_height, anchor_height, proof.anchor, self.config)?;
            gossip_ingress_proof(gossip_sender, proof, self.block_tree, self.db, self.config);
        }
        Ok(outcome)
    }

    /// Signs `ingress_root` against the latest migrated anchor, persists it
    /// with signing-floor enforcement (caching the finished root on anchor
    /// lag), checks the post-store signing floor, and gossips on `Stored | Replaced`.
    pub(crate) fn sign_store_and_gossip(
        self,
        generation_state: &IngressProofGenerationState,
        target: ProofTarget,
        ingress_root: IngressRoot,
        minimum_tip: u64,
        gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
        store_check: impl FnMut(
            &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        ) -> eyre::Result<()>,
    ) -> Result<(IngressProof, StoreOutcome), IngressProofGenerationError> {
        let signer = self.config.irys_signer();
        // The ingress root does not include the anchor. Sign with the index anchor from this read.
        let (anchor_height, anchor) = match self.latest_migrated_anchor() {
            Ok(anchor) => anchor,
            Err(error @ IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
                generation_state.remember_finished_ingress_root(target, ingress_root);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let proof = irys_types::ingress::generate_ingress_proof_from_root(
            &signer,
            target.tx_id,
            target.data_root,
            target.data_size,
            target.chunk_start,
            target.chunk_end,
            ingress_root,
            self.config.consensus.chain_id,
            anchor,
        )
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
        let mut stored = false;
        let outcome = match self.store_and_gossip_signed_local_proof(
            &signer,
            &proof,
            anchor_height,
            minimum_tip,
            gossip_sender,
            store_check,
            || {
                stored = true;
                generation_state.forget_finished_ingress_root(
                    target.tx_id,
                    target.chunk_start,
                    target.chunk_end,
                );
            },
        ) {
            Ok(outcome) => outcome,
            Err(error @ IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
                if !stored {
                    generation_state.remember_finished_ingress_root(target, ingress_root);
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        Ok((proof, outcome))
    }
}

/// Finds a finished or sibling-tx exact-range ingress root for `signer` so the
/// caller can sign without re-reading leaves or chunk bodies.
#[cfg(test)]
pub(crate) fn find_reusable_ingress_root(
    generation_state: &IngressProofGenerationState,
    db: &DatabaseProvider,
    signer: IrysAddress,
    target: ProofTarget,
) -> eyre::Result<Option<IngressRoot>> {
    if let Some(root) = generation_state.finished_ingress_root(target) {
        return Ok(Some(root));
    }
    db.view_cache_eyre(|tx| {
        let Some(cached) = tx.get::<CachedDataRoots>(target.data_commitment)? else {
            return Ok(None);
        };
        if !cached.txid_set.contains(&target.tx_id)
            || cached.data_root != target.data_root
            || cached.data_size != target.data_size
        {
            return Ok(None);
        }
        let mut tx_ids = cached.txid_set;
        tx_ids.sort_unstable();
        tx_ids.dedup();
        for source_tx_id in tx_ids {
            if source_tx_id == target.tx_id {
                continue;
            }
            for compact in ingress_proofs_by_tx_signer(tx, source_tx_id, signer)? {
                let source = &compact.proof;
                if source.data_root == target.data_root
                    && source.data_size == target.data_size
                    && source.chunk_start == target.chunk_start
                    && source.chunk_end == target.chunk_end
                {
                    return Ok(Some(source.ingress_root));
                }
            }
        }
        Ok(None)
    })
}

pub(crate) struct RevalidatedRange {
    pub(crate) modules: Vec<Arc<StorageModule>>,
    pub(crate) placements: Vec<(u64, u32)>,
    pub(crate) tip_height: u64,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RevalidationFailure {
    #[error("cached data root was removed")]
    DataRootRemoved,
    #[error("cached data root no longer matches the transaction")]
    DataRootMismatch,
    #[error("local signer is no longer staked")]
    NotStaked,
    #[error("transaction has no live Submit placement")]
    NoLivePlacement,
    #[error("ingress proof range is no longer held")]
    RangeNoLongerHeld,
    #[error(transparent)]
    Other(#[from] eyre::Report),
}

impl From<RevalidationFailure> for IngressProofGenerationError {
    fn from(failure: RevalidationFailure) -> Self {
        match failure {
            RevalidationFailure::DataRootRemoved
            | RevalidationFailure::DataRootMismatch
            | RevalidationFailure::NoLivePlacement => Self::DataRootUnavailable,
            RevalidationFailure::NotStaked => Self::NodeNotStaked,
            RevalidationFailure::RangeNoLongerHeld => Self::IncompleteLeaves,
            RevalidationFailure::Other(error) => Self::GenerationFailed(error.to_string()),
        }
    }
}

/// Generates a proof from a leaf sequence already verified by the readiness
/// check while holding the range's generation lease. This keeps the hot ingress
/// path to one ordered leaf walk.
#[expect(clippy::too_many_arguments)]
pub(crate) fn generate_and_store_ingress_proof_from_chunk_roots<S>(
    ctx: ProofContext<'_>,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
    copied_root: Option<IngressRoot>,
    chunk_roots: Vec<H256>,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_lease: IngressProofGenerationLease,
    after_fold: impl FnOnce(),
    signing_snapshot: impl FnOnce() -> Result<(u64, S), IngressProofGenerationError>,
    mut store_check: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &S,
    ) -> eyre::Result<()>,
) -> Result<(IngressProof, StoreOutcome), IngressProofGenerationError> {
    let generation_state = generation_lease.generation_state().clone();
    let _generation_lease = generation_lease;
    let signer = ctx.config.irys_signer();
    let gen_err =
        |e: &dyn std::fmt::Display| IngressProofGenerationError::GenerationFailed(e.to_string());

    // Only staked nodes should generate ingress proofs
    if !ctx
        .block_tree
        .read()
        .canonical_epoch_snapshot()
        .is_staked(signer.address())
    {
        return Err(IngressProofGenerationError::NodeNotStaked);
    }

    let cached_data_root = ctx
        .db
        .view_cache_eyre(|read_tx| cached_data_root_by_commitment(read_tx, data_commitment))
        .map_err(|e| gen_err(&e))?
        .ok_or_else(|| {
            IngressProofGenerationError::GenerationFailed(format!(
                "Data root {data_commitment} is not cached"
            ))
        })?;
    let geometry = signer.data_tree_geometry;
    let chunk_count = geometry
        .chunk_count(cached_data_root.data_size)
        .map_err(|e| gen_err(&e))?;
    if chunk_start >= chunk_end || chunk_end > chunk_count {
        return Err(IngressProofGenerationError::GenerationFailed(format!(
            "invalid ingress proof range [{chunk_start}, {chunk_end})"
        )));
    }
    // Index lag before the fold reads no leaves. The sign step reads the index again.
    ctx.latest_migrated_anchor()?;

    let ingress_root = if let Some(root) = copied_root {
        root
    } else {
        let expected_len = usize::try_from(chunk_end - chunk_start).map_err(|e| gen_err(&e))?;
        if chunk_roots.len() != expected_len {
            return Err(IngressProofGenerationError::GenerationFailed(
                "ingress proof range has an incomplete chunk-root sequence".to_string(),
            ));
        }
        let mut builder = irys_data_tree::IngressTreeBuilder::new(
            geometry,
            data_commitment.into(),
            cached_data_root.data_size,
            signer.address().0.0,
            chunk_start,
            chunk_end,
        )
        .map_err(|e| gen_err(&e))?;
        for (offset, root) in (chunk_start..chunk_end).zip(chunk_roots) {
            let chunk_len = geometry
                .chunk_len(cached_data_root.data_size, offset)
                .map_err(|e| gen_err(&e))?;
            builder
                .push_signer_chunk_root(root.0.into(), chunk_len)
                .map_err(|e| gen_err(&e))?;
        }
        builder.finish().map_err(|e| gen_err(&e))?.into()
    };
    after_fold();
    let (tip_height, snapshot) = signing_snapshot()?;
    // A later tip sample inside the write can raise this floor again.
    let minimum_tip = ctx
        .block_tree
        .latest_canonical_block_height()
        .unwrap_or(tip_height)
        .max(tip_height);
    let target = ProofTarget {
        tx_id,
        data_commitment,
        data_root: cached_data_root.data_root,
        data_size: cached_data_root.data_size,
        chunk_start,
        chunk_end,
    };
    let (proof, outcome) = ctx.sign_store_and_gossip(
        &generation_state,
        target,
        ingress_root,
        minimum_tip,
        gossip_sender,
        |rw_tx| store_check(rw_tx, &snapshot),
    )?;
    info!(
        "generated ingress proof {} for data commitment {}",
        &proof.ingress_root, &data_commitment
    );
    Ok((proof, outcome))
}

pub(crate) fn reanchor_and_store_held_ingress_proof(
    ctx: ProofContext<'_>,
    storage_modules: &StorageModulesReadGuard,
    proof: &IngressProof,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_state: &IngressProofGenerationState,
) -> Result<Option<(IngressProof, StoreOutcome)>, IngressProofGenerationError> {
    let signer = ctx.config.irys_signer();
    let geometry = ctx.config.data_tree_geometry();
    let data_commitment = proof
        .data_commitment(&geometry)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    let target = ProofTarget {
        tx_id: proof.tx_id,
        data_commitment,
        data_root: proof.data_root,
        data_size: proof.data_size,
        chunk_start: proof.chunk_start,
        chunk_end: proof.chunk_end,
    };
    let _lease = generation_state
        .try_acquire(
            target.tx_id,
            target.data_commitment,
            target.chunk_start,
            target.chunk_end,
        )
        .ok_or(IngressProofGenerationError::AlreadyGenerating)?;
    let revalidated = ctx.revalidate_held_range(storage_modules, target, None, None)?;
    let (anchor_height, anchor) = ctx.latest_migrated_anchor()?;
    let expiry = u64::from(
        ctx.config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
    );
    let tip_height = revalidated.tip_height.max(
        ctx.block_tree
            .latest_canonical_block_height()
            .unwrap_or(revalidated.tip_height),
    );
    let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
        tip_height.saturating_add(1),
        ctx.config,
    );
    if ctx
        .has_covering_local_proof(
            target.tx_id,
            target.chunk_start,
            target.chunk_end,
            minimum,
            Some((anchor_height, expiry / 2)),
        )
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?
    {
        return Ok(None);
    }

    let mut refreshed = proof.clone();
    refreshed.anchor = anchor;
    signer
        .sign_ingress_proof(&mut refreshed)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    let outcome = ctx.store_and_gossip_signed_local_proof(
        &signer,
        &refreshed,
        anchor_height,
        tip_height,
        gossip_sender,
        |_| Ok(()),
        || {},
    )?;
    Ok(Some((refreshed, outcome)))
}

pub fn gossip_ingress_proof(
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    ingress_proof: &IngressProof,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &Config,
) {
    // Validate anchor freshness prior to broadcast. The store check accepts an
    // anchor the current tip can see. The next block's minimum is one higher,
    // so a proof at that floor must not leave this node.
    match ChunkIngressServiceInner::validate_ingress_proof_anchor_static(
        block_tree_guard,
        db,
        config,
        ingress_proof,
    ) {
        Ok(anchor_height) => {
            let live_tip = block_tree_guard.latest_canonical_block_height();
            let expiry = u64::from(config.consensus.mempool.ingress_proof_anchor_expiry_depth);
            let includable = live_tip.is_some_and(|live_tip| {
                next_block_can_include_anchor(live_tip, anchor_height, expiry)
            });
            if !includable {
                warn!(
                    proof.anchor_height = anchor_height,
                    proof.live_tip = ?live_tip,
                    "Ingress proof anchor is not includable by the next block (not gossiped)"
                );
                return;
            }
            let msg = GossipBroadcastMessageV2::ingress_proof(
                ingress_proof.clone(),
                &config.data_tree_geometry(),
            );
            if let Err(e) = gossip_sender.send_traced(msg) {
                tracing::error!(proof.data_root = ?ingress_proof.data_root, "Failed to gossip regenerated ingress proof: {e}");
            }
        }
        Err(e) => {
            // Skip gossip; proof stored for potential later use/regeneration.
            warn!(proof.data_root = ?ingress_proof.data_root, "Generated ingress proof anchor invalid (not gossiped): {e}");
        }
    }
}

/// The block after `live_tip` includes `anchor_height` when
/// `live_tip + 1 <= anchor_height + expiry_depth`.
pub(crate) fn next_block_can_include_anchor(
    live_tip: u64,
    anchor_height: u64,
    expiry_depth: u64,
) -> bool {
    live_tip.saturating_add(1) <= anchor_height.saturating_add(expiry_depth)
}

/// Loads the exact gap-free compact leaf sequence for a confirmed commitment.
/// This is the sole database scan used by proof generation.
#[cfg(test)]
pub fn load_complete_ingress_chunk_roots(
    db: &DatabaseProvider,
    data_commitment: DataCommitment,
    address: IrysAddress,
    chunk_start: u32,
    chunk_end: u32,
    chunk_size: u64,
) -> Result<Vec<H256>, IngressProofGenerationError> {
    let data_size = cached_data_size(db, data_commitment, chunk_size)?;
    db.view_cache_eyre(|tx| {
        complete_ingress_chunk_roots_in_range(
            tx.inner(),
            data_commitment,
            address,
            chunk_start,
            chunk_end,
            data_size,
            chunk_size,
        )
    })
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?
    .ok_or(IngressProofGenerationError::IncompleteLeaves)
    .map(|roots| {
        roots
            .into_iter()
            .map(|root| root.signer_chunk_root)
            .collect()
    })
}

/// The cached commitment's `data_size`, checked for a valid chunk count.
#[cfg(test)]
fn cached_data_size(
    db: &DatabaseProvider,
    data_commitment: DataCommitment,
    chunk_size: u64,
) -> Result<u64, IngressProofGenerationError> {
    let cdr = db
        .view_cache_eyre(|tx| cached_data_root_by_commitment(tx, data_commitment))
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?
        .ok_or(IngressProofGenerationError::DataRootUnavailable)?;
    data_size_to_chunk_count(cdr.data_size, chunk_size)
        .map_err(|error| IngressProofGenerationError::InvalidDataSize(error.to_string()))?;
    Ok(cdr.data_size)
}

#[cfg(test)]
mod generation_state_tests {
    use super::*;

    #[test]
    fn next_block_rejects_an_anchor_the_current_tip_still_accepts() {
        assert!(!next_block_can_include_anchor(10, 7, 3));
        assert!(next_block_can_include_anchor(10, 8, 3));
        assert!(next_block_can_include_anchor(10, 10, 3));
    }

    #[test]
    fn root_check_lease_keeps_an_arrival_after_the_last_pending_check() {
        let state = IngressProofGenerationState::default();
        let data_commitment = DataCommitment(H256::random());

        let mut lease = state
            .try_acquire_root_check(data_commitment)
            .expect("first check takes the lease");
        assert!(state.try_acquire_root_check(data_commitment).is_none());
        assert!(
            lease.take_pending_or_release(),
            "the arrival needs a recheck"
        );

        assert!(!lease.take_pending_or_release(), "no arrival: release");
        // An arrival after the release, before the lease is dropped, must
        // take a new lease and run its own check.
        let next = state
            .try_acquire_root_check(data_commitment)
            .expect("an arrival after the release takes a new lease");
        drop(lease);
        assert!(
            state.try_acquire_root_check(data_commitment).is_none(),
            "dropping the released lease must not free the new one"
        );
        drop(next);
        assert!(state.try_acquire_root_check(data_commitment).is_some());
    }

    #[test]
    fn generation_lease_is_atomic_and_released_on_drop() {
        let state = IngressProofGenerationState::default();
        let data_commitment = H256::random();
        let tx_id = H256::random();

        let lease = state
            .try_acquire(tx_id, DataCommitment(data_commitment), 0, 8)
            .expect("first acquisition");
        assert!(state.is_generating(tx_id, 0, 8));
        assert!(
            state
                .try_acquire(tx_id, DataCommitment(data_commitment), 4, 8)
                .is_none()
        );
        let second_range = state
            .try_acquire(tx_id, DataCommitment(data_commitment), 8, 12)
            .expect("an adjacent range has a distinct lease");
        let other_tx = state
            .try_acquire(H256::random(), DataCommitment(data_commitment), 4, 8)
            .expect("another transaction has an independent lease");

        drop(lease);
        assert!(!state.is_generating(tx_id, 0, 8));
        assert!(
            state
                .try_acquire(tx_id, DataCommitment(data_commitment), 4, 8)
                .is_some()
        );
        drop(second_range);
        drop(other_tx);
    }

    #[test]
    fn contended_upload_check_is_sent_when_the_lease_is_released() {
        let (senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let state = IngressProofGenerationState::new(senders.chunk_ingress.clone());
        let data_commitment = DataCommitment(H256::random());
        let tx_id = H256::random();

        let lease = state
            .try_acquire(tx_id, data_commitment, 0, 8)
            .expect("first acquisition");
        assert!(
            state
                .try_acquire_or_record_pending_check(tx_id, data_commitment, 4, 8)
                .is_none()
        );
        drop(lease);

        let (message, _) = receivers
            .chunk_ingress
            .try_recv()
            .expect("lease release sends the pending check")
            .into_parts();
        assert!(matches!(
            message,
            ChunkIngressMessage::TryGenerateProofsForTxs(transactions)
                if transactions == vec![(tx_id, data_commitment)]
        ));
        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "one release sends one check"
        );
    }

    #[test]
    fn contended_upload_checks_are_deduplicated_per_range() {
        let (senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let state = IngressProofGenerationState::new(senders.chunk_ingress.clone());
        let data_commitment = DataCommitment(H256::random());
        let tx_id = H256::random();
        let lease = state
            .try_acquire(tx_id, data_commitment, 0, 8)
            .expect("first acquisition");
        for _ in 0..3 {
            assert!(
                state
                    .try_acquire_or_record_pending_check(tx_id, data_commitment, 2, 6)
                    .is_none()
            );
        }
        assert_eq!(
            state.inner.read().expect("state lock").pending_checks[&tx_id].len(),
            1
        );
        drop(lease);
        receivers
            .chunk_ingress
            .try_recv()
            .expect("one pending check is sent");
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    #[test]
    fn uncontended_lease_release_does_not_send_a_check() {
        let (senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let state = IngressProofGenerationState::new(senders.chunk_ingress.clone());
        let data_commitment = DataCommitment(H256::random());
        let tx_id = H256::random();

        drop(
            state
                .try_acquire_or_record_pending_check(tx_id, data_commitment, 0, 8)
                .expect("uncontended acquisition"),
        );

        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    #[test]
    fn generation_retries_are_bounded_and_coalesced() {
        let state = IngressProofGenerationState::default();
        let tx_id = H256::random();

        assert_eq!(state.reserve_retry(tx_id), Some(Duration::from_secs(1)));
        assert_eq!(state.reserve_retry(tx_id), None, "one retry at a time");

        for expected_secs in [2, 4, 8, 16, 32] {
            state.mark_retry_dispatched(tx_id);
            assert_eq!(
                state.reserve_retry(tx_id),
                Some(Duration::from_secs(expected_secs))
            );
        }
        state.mark_retry_dispatched(tx_id);
        assert_eq!(state.reserve_retry(tx_id), None, "retry cap");

        state.clear_retries(tx_id);
        assert_eq!(state.reserve_retry(tx_id), Some(Duration::from_secs(1)));
    }
}

#[cfg(test)]
mod unknown_anchor_tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::BlockTree;
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::{
        CommitmentStatus, ConsensusConfig, DataRoot, DataTransactionHeader, IrysBlockHeader,
        IrysSignature, NodeConfig, U256, ingress::IngressProofV2, irys::IrysSigner,
    };
    use reth::tasks::TaskExecutor;
    use std::num::NonZeroUsize;
    use std::sync::RwLock as StdRwLock;

    fn signed_genesis() -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 0;
        header.poa.chunk = Some(Default::default());
        header.test_sign();
        header
    }

    fn dummy_proof(anchor: H256) -> IngressProof {
        IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::default(),
            tx_id: H256::zero(),
            data_root: irys_types::DataRoot(H256::zero()),
            data_size: 1,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: irys_types::IngressRoot(H256::zero()),
            chain_id: 0,
            anchor,
        })
    }

    #[test]
    fn unknown_anchor_is_distinct_from_a_known_valid_anchor() {
        let genesis = signed_genesis();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let block_tree = BlockTreeReadGuard::new(Arc::new(StdRwLock::new(tree)));
        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache")).unwrap();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());

        let err = ChunkIngressServiceInner::validate_ingress_proof_anchor_static(
            &block_tree,
            &db,
            &config,
            &dummy_proof(H256::random()),
        )
        .unwrap_err();
        assert!(
            matches!(err, IngressProofError::UnknownAnchor(_)),
            "expected UnknownAnchor, got {err:?}"
        );

        ChunkIngressServiceInner::validate_ingress_proof_anchor_static(
            &block_tree,
            &db,
            &config,
            &dummy_proof(genesis.block_hash()),
        )
        .expect("genesis anchor is known and within expiry");
    }

    fn signed_proof(
        signer: &IrysSigner,
        data_root: DataRoot,
        data_size: u64,
        anchor: H256,
        chain_id: u64,
    ) -> IngressProof {
        let mut proof = IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::default(),
            tx_id: data_root.0,
            data_root,
            data_size,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: irys_types::IngressRoot(H256::random()),
            chain_id,
            anchor,
        });
        signer.sign_ingress_proof(&mut proof).unwrap();
        proof
    }

    #[test]
    fn ingest_rejects_foreign_chain_ingress_proof_without_storage_or_gossip() {
        use irys_database::{cache_data_root, ingress_proofs_by_tx};
        use irys_domain::{BlockTreeReadGuard, StorageModulesReadGuard};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let signer = IrysSigner::random_signer(&config.consensus);
        let genesis = signed_genesis();
        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        let genesis_entry = tree.blocks.get_mut(&genesis.block_hash()).unwrap();
        let epoch_snapshot = Arc::make_mut(&mut genesis_entry.epoch_snapshot);
        epoch_snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );
        let block_tree_read_guard = BlockTreeReadGuard::new(Arc::new(StdRwLock::new(tree)));
        let db =
            DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))
                .unwrap();
        let geometry = config.data_tree_geometry();
        let foreign_root = H256::repeat_byte(1);
        let same_chain_root = H256::repeat_byte(2);
        // The cache row and the proof share the commitment of (tree root, size).
        // A raw tree-root hash is not that key.
        db.update_cache_eyre(|tx| {
            for data_root in [foreign_root, same_chain_root] {
                let mut header = DataTransactionHeader::new(&config.consensus);
                header.id = data_root;
                header.data_root = DataRoot(data_root);
                header.data_size = 1;
                cache_data_root(tx, &header, None, &geometry)?;
            }
            Ok(())
        })
        .unwrap();
        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let inner = ChunkIngressServiceInner {
            block_tree_read_guard,
            block_index_guard: BlockIndexReadGuard::new(irys_domain::BlockIndex::new_for_testing(
                db.clone(),
            )),
            config: config.clone(),
            exec: TaskExecutor::test(),
            irys_db: db.clone(),
            message_handler_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(StdRwLock::new(vec![]))),
            recent_valid_chunks: tokio::sync::RwLock::new(lru::LruCache::new(
                NonZeroUsize::new(8).unwrap(),
            )),
            recent_placed_chunks: tokio::sync::RwLock::new(lru::LruCache::new(
                NonZeroUsize::new(8).unwrap(),
            )),
            pending_chunks: Arc::new(tokio::sync::RwLock::new(
                super::super::PriorityPendingChunks::new(8, 8),
            )),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(
                    config.mempool.max_pending_ingress_proofs,
                ),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            ingress_proof_readiness_scheduler:
                super::super::chunks::IngressProofReadinessScheduler::closed_for_test(),
            http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
            ingress_address: config.irys_signer().address(),
        };

        let foreign = signed_proof(
            &signer,
            DataRoot(foreign_root),
            1,
            genesis.block_hash(),
            config.consensus.chain_id + 1,
        );
        assert_eq!(
            inner.handle_ingest_ingress_proof(foreign),
            Err(IngressProofError::InvalidSignature)
        );
        let stored_foreign = db
            .view_cache_eyre(|tx| ingress_proofs_by_tx(tx, foreign_root))
            .unwrap();
        assert!(stored_foreign.is_empty());
        assert!(receivers.gossip_broadcast.try_recv().is_err());

        let same_chain = signed_proof(
            &signer,
            DataRoot(same_chain_root),
            1,
            genesis.block_hash(),
            config.consensus.chain_id,
        );
        inner
            .handle_ingest_ingress_proof(same_chain.clone())
            .expect("same-chain proof keeps the existing ingest behavior");
        let stored_same_chain = db
            .view_cache_eyre(|tx| ingress_proofs_by_tx(tx, same_chain_root))
            .unwrap();
        assert_eq!(stored_same_chain.len(), 1);
        assert_eq!(stored_same_chain[0].1.proof, same_chain);
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("same-chain proof is gossiped");
    }

    #[test]
    fn ingest_rejects_old_rlp_signature_before_storage_or_gossip() {
        use irys_database::{cache_data_root, ingress_proofs_by_tx};
        use irys_domain::{BlockTreeReadGuard, StorageModulesReadGuard};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let signer = IrysSigner::random_signer(&config.consensus);
        let genesis = signed_genesis();
        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        let genesis_entry = tree.blocks.get_mut(&genesis.block_hash()).unwrap();
        let epoch_snapshot = Arc::make_mut(&mut genesis_entry.epoch_snapshot);
        epoch_snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );
        let block_tree_read_guard = BlockTreeReadGuard::new(Arc::new(StdRwLock::new(tree)));
        let db =
            DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))
                .unwrap();
        let geometry = config.data_tree_geometry();
        let root = H256::repeat_byte(3);
        db.update_cache_eyre(|tx| {
            let mut header = DataTransactionHeader::new(&config.consensus);
            header.id = root;
            header.data_root = DataRoot(root);
            header.data_size = 1;
            cache_data_root(tx, &header, None, &geometry)?;
            Ok(())
        })
        .unwrap();
        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let inner = ChunkIngressServiceInner {
            block_tree_read_guard,
            block_index_guard: BlockIndexReadGuard::new(irys_domain::BlockIndex::new_for_testing(
                db.clone(),
            )),
            config: config.clone(),
            exec: TaskExecutor::test(),
            irys_db: db.clone(),
            message_handler_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(StdRwLock::new(vec![]))),
            recent_valid_chunks: tokio::sync::RwLock::new(lru::LruCache::new(
                NonZeroUsize::new(8).unwrap(),
            )),
            recent_placed_chunks: tokio::sync::RwLock::new(lru::LruCache::new(
                NonZeroUsize::new(8).unwrap(),
            )),
            pending_chunks: Arc::new(tokio::sync::RwLock::new(
                super::super::PriorityPendingChunks::new(8, 8),
            )),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(
                    config.mempool.max_pending_ingress_proofs,
                ),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            ingress_proof_readiness_scheduler:
                super::super::chunks::IngressProofReadinessScheduler::closed_for_test(),
            http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
            ingress_address: config.irys_signer().address(),
        };

        let valid = signed_proof(
            &signer,
            DataRoot(root),
            1,
            genesis.block_hash(),
            config.consensus.chain_id,
        );
        inner
            .handle_ingest_ingress_proof(valid.clone())
            .expect("staked same-chain proof is accepted");
        let stored = db
            .view_cache_eyre(|tx| ingress_proofs_by_tx(tx, root))
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].1.proof, valid);
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("accepted proof is gossiped");

        let mut old = valid.clone();
        crate::test_helpers::replace_ingress_signature_with_old_rlp(&signer, &mut old);
        assert_eq!(
            inner.handle_ingest_ingress_proof(old),
            Err(IngressProofError::UnstakedAddress)
        );
        let stored_after = db
            .view_cache_eyre(|tx| ingress_proofs_by_tx(tx, root))
            .unwrap();
        assert_eq!(stored_after.len(), 1);
        assert_eq!(stored_after[0].1.proof, valid);
        assert!(receivers.gossip_broadcast.try_recv().is_err());
    }
}

#[cfg(test)]
mod ingest_tests {
    use super::*;
    use irys_database::{
        DatabaseProviderTestExt as _, db_cache::CachedDataRoot, tables::CachedDataRoots,
    };
    use irys_domain::{
        BlockState, BlockTree, ChainState, CommitmentSnapshot, EpochSnapshot, StakeEntry,
        StorageModulesReadGuard, dummy_ema_snapshot,
    };
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
    use irys_types::{
        BlockBody, CommitmentStatus, IrysBlockHeader, NodeConfig, SealedBlock, U256,
        gossip::v2::{GossipBroadcastDataV2, GossipDataV2},
        ingress::generate_ingress_proof_from_root,
        partition::PartitionAssignment,
    };
    use lru::LruCache;
    use reth::tasks::TaskExecutor;
    use std::num::NonZeroUsize;
    use std::sync::RwLock as StdRwLock;
    use tokio::sync::RwLock;

    fn ingest_test_context(
        temp_dir: &std::path::Path,
    ) -> (
        ChunkIngressServiceInner,
        crate::services::ServiceReceivers,
        IrysSigner,
        IrysBlockHeader,
        IrysBlockHeader,
        IrysBlockHeader,
    ) {
        ingest_test_context_with_submit_assignment(temp_dir, false)
    }

    fn ingest_test_context_with_submit_assignment(
        temp_dir: &std::path::Path,
        submit_assigned: bool,
    ) -> (
        ChunkIngressServiceInner,
        crate::services::ServiceReceivers,
        IrysSigner,
        IrysBlockHeader,
        IrysBlockHeader,
        IrysBlockHeader,
    ) {
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = temp_dir.to_path_buf();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.chunk_size = 32;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 4;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let signer = IrysSigner::random_signer(&config.consensus);

        let mut genesis = new_mock_signed_header();
        genesis.height = 0;
        genesis.cumulative_diff = 0_u64.into();
        genesis.test_sign();
        let mut tip = new_mock_signed_header();
        tip.height = 1;
        tip.previous_block_hash = genesis.block_hash;
        tip.cumulative_diff = 1_u64.into();
        tip.test_sign();
        let mut side_chain_block = new_mock_signed_header();
        side_chain_block.height = 1;
        side_chain_block.previous_block_hash = genesis.block_hash;
        side_chain_block.cumulative_diff = 1_u64.into();
        side_chain_block.test_sign();

        let mut epoch_snapshot = EpochSnapshot::default();
        epoch_snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );
        if submit_assigned {
            let partition_hash = H256::random();
            epoch_snapshot.partition_assignments.data_partitions.insert(
                partition_hash,
                PartitionAssignment {
                    partition_hash,
                    miner_address: signer.address(),
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(0),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &irys_types::ConsensusConfig::testing(),
                    ),
                },
            );
        }
        let sealed_tip = Arc::new(
            SealedBlock::new(
                tip.clone(),
                BlockBody {
                    block_hash: tip.block_hash,
                    ..Default::default()
                },
            )
            .expect("seal test tip"),
        );
        let mut block_tree = BlockTree::new(&genesis, config.consensus.clone());
        block_tree
            .add_common(
                tip.block_hash,
                &sealed_tip,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(epoch_snapshot),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add test tip");
        let sealed_side_chain_block = Arc::new(
            SealedBlock::new(
                side_chain_block.clone(),
                BlockBody {
                    block_hash: side_chain_block.block_hash,
                    ..Default::default()
                },
            )
            .expect("seal side-chain block"),
        );
        block_tree
            .add_common(
                side_chain_block.block_hash,
                &sealed_side_chain_block,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Validated(BlockState::ValidBlock),
            )
            .expect("add side-chain block");
        block_tree.mark_tip(&tip.block_hash).expect("mark test tip");

        let irys_db =
            DatabaseProvider::for_testing(&temp_dir.join("db"), &temp_dir.join("db/cache"))
                .expect("open test database");
        let (service_senders, receivers) = crate::test_helpers::build_test_service_senders();
        let ingress_address = config.irys_signer().address();
        let max_pending_ingress_proofs = config.mempool.max_pending_ingress_proofs;
        let inner = ChunkIngressServiceInner {
            block_tree_read_guard: BlockTreeReadGuard::new(Arc::new(StdRwLock::new(block_tree))),
            block_index_guard: BlockIndexReadGuard::new(irys_domain::BlockIndex::new_for_testing(
                irys_db.clone(),
            )),
            config,
            exec: TaskExecutor::test(),
            irys_db,
            message_handler_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(StdRwLock::new(
                Vec::new(),
            ))),
            recent_valid_chunks: RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap())),
            recent_placed_chunks: RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap())),
            pending_chunks: Arc::new(RwLock::new(super::super::PriorityPendingChunks::new(8, 8))),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(
                    max_pending_ingress_proofs,
                ),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            ingress_proof_readiness_scheduler:
                super::super::chunks::IngressProofReadinessScheduler::closed_for_test(),
            http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
            ingress_address,
        };
        (inner, receivers, signer, genesis, side_chain_block, tip)
    }

    fn signed_proof(
        signer: &IrysSigner,
        data_root: irys_types::DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
        ingress_root: H256,
        chain_id: u64,
        anchor: H256,
    ) -> IngressProof {
        generate_ingress_proof_from_root(
            signer,
            data_root.0,
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            irys_types::IngressRoot(ingress_root),
            chain_id,
            anchor,
        )
        .expect("sign ingress proof")
    }

    fn cache_data_root(inner: &ChunkIngressServiceInner, proof: &IngressProof) -> DataCommitment {
        let data_commitment = proof
            .data_commitment(&inner.config.data_tree_geometry())
            .expect("derive data commitment");
        inner
            .irys_db
            .update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(
                    data_commitment,
                    CachedDataRoot {
                        data_size: proof.data_size,
                        data_root: proof.data_root,
                        txid_set: vec![proof.tx_id],
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .expect("cache data root");
        data_commitment
    }

    fn stored_proofs(
        inner: &ChunkIngressServiceInner,
        data_commitment: DataCommitment,
        signer: &IrysSigner,
    ) -> Vec<IngressProof> {
        let tx_id = inner
            .irys_db
            .view_cache_eyre(|tx| {
                Ok(tx
                    .get::<CachedDataRoots>(data_commitment)?
                    .expect("cached data root")
                    .txid_set[0])
            })
            .expect("read cached tx id");
        inner
            .irys_db
            .view_cache_eyre(|tx| {
                irys_database::ingress_proofs_by_tx_signer(tx, tx_id, signer.address()).map(
                    |proofs| {
                        proofs
                            .into_iter()
                            .map(|proof| proof.proof.clone())
                            .collect()
                    },
                )
            })
            .expect("read stored ingress proofs")
    }

    fn reorg_to_side_chain(inner: &ChunkIngressServiceInner, side_chain_block: &IrysBlockHeader) {
        let mut side_tip = new_mock_signed_header();
        side_tip.height = side_chain_block.height + 1;
        side_tip.previous_block_hash = side_chain_block.block_hash;
        side_tip.cumulative_diff = 2_u64.into();
        side_tip.test_sign();
        let sealed_side_tip = Arc::new(
            SealedBlock::new(
                side_tip.clone(),
                BlockBody {
                    block_hash: side_tip.block_hash,
                    ..Default::default()
                },
            )
            .expect("seal side-chain tip"),
        );
        let epoch_snapshot = inner
            .block_tree_read_guard
            .read()
            .canonical_epoch_snapshot();
        let mut block_tree = inner.block_tree_read_guard.write();
        block_tree
            .add_common(
                side_tip.block_hash,
                &sealed_side_tip,
                Arc::new(CommitmentSnapshot::default()),
                epoch_snapshot,
                dummy_ema_snapshot(),
                ChainState::Validated(BlockState::ValidBlock),
            )
            .expect("add side-chain tip");
        assert!(
            block_tree
                .mark_tip(&side_tip.block_hash)
                .expect("mark side-chain tip")
        );
    }

    fn advance_canonical_tip(
        inner: &ChunkIngressServiceInner,
        mut tip: IrysBlockHeader,
        block_count: u64,
    ) -> IrysBlockHeader {
        let epoch_snapshot = inner
            .block_tree_read_guard
            .read()
            .canonical_epoch_snapshot();
        let mut block_tree = inner.block_tree_read_guard.write();
        for _ in 0..block_count {
            let mut next = new_mock_signed_header();
            next.height = tip.height + 1;
            next.previous_block_hash = tip.block_hash;
            next.cumulative_diff = tip.cumulative_diff + U256::from(1);
            next.test_sign();
            let sealed = Arc::new(
                SealedBlock::new(
                    next.clone(),
                    BlockBody {
                        block_hash: next.block_hash,
                        ..Default::default()
                    },
                )
                .expect("seal canonical extension"),
            );
            block_tree
                .add_common(
                    next.block_hash,
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::clone(&epoch_snapshot),
                    dummy_ema_snapshot(),
                    ChainState::Validated(BlockState::ValidBlock),
                )
                .expect("add canonical extension");
            assert!(
                block_tree
                    .mark_tip(&next.block_hash)
                    .expect("mark canonical extension")
            );
            tip = next;
        }
        tip
    }

    #[test]
    fn proof_with_side_chain_anchor_is_parked_not_gossiped() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-side-chain-parked")
            .build();
        let (inner, mut receivers, signer, _genesis, side_chain_block, _tip) =
            ingest_test_context(temp_dir.path());
        let proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            side_chain_block.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &proof);

        assert_eq!(inner.handle_ingest_ingress_proof(proof), Ok(false));
        assert!(stored_proofs(&inner, data_commitment, &signer).is_empty());
        assert!(receivers.gossip_broadcast.try_recv().is_err());
        assert_eq!(
            inner
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock")
                .len(),
            1
        );
    }

    #[test]
    fn submit_assigned_signer_parks_beyond_staked_only_cap() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-submit-assigned-parked")
            .build();
        let (inner, _receivers, signer, _genesis, side_chain_block, _tip) =
            ingest_test_context_with_submit_assignment(temp_dir.path(), true);
        let staked_only_cap = inner.config.mempool.max_pending_ingress_proofs_per_signer;
        let submit_cap = inner
            .config
            .mempool
            .max_pending_ingress_proofs_per_submit_assigned_signer;
        assert_eq!(staked_only_cap, 8);
        assert_eq!(submit_cap, 64);

        for _ in 0..=staked_only_cap {
            let proof = signed_proof(
                &signer,
                irys_types::DataRoot(H256::random()),
                32,
                0,
                1,
                H256::random(),
                inner.config.consensus.chain_id,
                side_chain_block.block_hash,
            );
            cache_data_root(&inner, &proof);
            assert_eq!(inner.handle_ingest_ingress_proof(proof), Ok(false));
        }

        let pending = inner
            .pending_ingress_proofs
            .lock()
            .expect("pending ingress proofs lock");
        assert_eq!(pending.len(), staked_only_cap + 1);
        assert_eq!(pending.signer_count(signer.address()), staked_only_cap + 1);
    }

    #[test]
    fn parked_proof_is_accepted_and_gossiped_after_reorg() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-side-chain-reorg")
            .build();
        let (inner, mut receivers, signer, _genesis, side_chain_block, _tip) =
            ingest_test_context(temp_dir.path());
        let proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            side_chain_block.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &proof);

        assert_eq!(inner.handle_ingest_ingress_proof(proof.clone()), Ok(false));
        reorg_to_side_chain(&inner, &side_chain_block);
        inner.process_pending_ingress_proofs(side_chain_block.block_hash);

        assert_eq!(stored_proofs(&inner, data_commitment, &signer), vec![proof]);
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("proof is gossiped after its anchor becomes canonical");
    }

    #[test]
    fn prevalidation_drain_leaves_a_noncanonical_anchor_parked() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-prevalidation-drain")
            .build();
        let (inner, mut receivers, signer, _genesis, side_chain_block, _tip) =
            ingest_test_context(temp_dir.path());
        let proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            side_chain_block.block_hash,
        );
        let proof_id = proof.id(&inner.config.data_tree_geometry());
        let data_commitment = cache_data_root(&inner, &proof);

        assert_eq!(inner.handle_ingest_ingress_proof(proof.clone()), Ok(false));
        assert!(
            inner
                .drain_pending_ingress_proofs(
                    PendingProofKey::Anchor(side_chain_block.block_hash),
                    Some(proof_id),
                )
                .is_none(),
            "a prevalidated but noncanonical anchor must not be drained"
        );
        assert_eq!(
            inner
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock")
                .len(),
            1
        );
        assert!(stored_proofs(&inner, data_commitment, &signer).is_empty());
        assert!(receivers.gossip_broadcast.try_recv().is_err());

        reorg_to_side_chain(&inner, &side_chain_block);
        inner.process_pending_ingress_proofs(side_chain_block.block_hash);
        assert_eq!(stored_proofs(&inner, data_commitment, &signer), vec![proof]);
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("proof is accepted after the anchor becomes canonical");
    }

    #[test]
    fn parked_side_chain_proofs_expire_and_free_the_signer_slots() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-side-chain-expiry")
            .build();
        let (inner, _receivers, signer, _genesis, side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let signer_cap = inner.config.mempool.max_pending_ingress_proofs_per_signer;

        for _ in 0..signer_cap {
            let proof = signed_proof(
                &signer,
                irys_types::DataRoot(H256::random()),
                32,
                0,
                1,
                H256::random(),
                inner.config.consensus.chain_id,
                side_chain_block.block_hash,
            );
            cache_data_root(&inner, &proof);
            assert_eq!(inner.handle_ingest_ingress_proof(proof), Ok(false));
        }
        {
            let pending = inner
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock");
            assert_eq!(pending.len(), signer_cap);
            assert_eq!(pending.signer_count(signer.address()), signer_cap);
        }

        let expiry_depth = u64::from(
            inner
                .config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let new_tip = advance_canonical_tip(&inner, tip, expiry_depth + 1);
        inner.process_pending_ingress_proofs(new_tip.block_hash);

        {
            let pending = inner
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock");
            assert_eq!(pending.len(), 0);
            assert_eq!(pending.signer_count(signer.address()), 0);
        }

        let new_proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            32,
            0,
            1,
            H256::random(),
            inner.config.consensus.chain_id,
            H256::random(),
        );
        cache_data_root(&inner, &new_proof);
        assert_eq!(inner.handle_ingest_ingress_proof(new_proof), Ok(false));
        let pending = inner
            .pending_ingress_proofs
            .lock()
            .expect("pending ingress proofs lock");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.signer_count(signer.address()), 1);
    }

    #[test]
    fn canonical_transition_between_lookup_and_park_is_processed() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-canonical-park-race")
            .build();
        let (inner, mut receivers, signer, _genesis, side_chain_block, _tip) =
            ingest_test_context(temp_dir.path());
        let proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            32,
            0,
            1,
            H256::random(),
            inner.config.consensus.chain_id,
            side_chain_block.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &proof);

        assert_eq!(
            inner.handle_ingest_ingress_proof_with_before_park(proof.clone(), None, || {
                reorg_to_side_chain(&inner, &side_chain_block);
            }),
            Ok(true)
        );

        assert_eq!(stored_proofs(&inner, data_commitment, &signer), vec![proof]);
        assert_eq!(
            inner
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock")
                .len(),
            0
        );
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("proof is gossiped without a later manual drain");
    }

    #[test]
    fn reanchor_after_reorg_replaces_on_a_peer_that_reorgs_later() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-later-reorg")
            .build();
        let (inner, mut receivers, signer, _genesis, side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let data_root = irys_types::DataRoot(H256::random());
        let old_proof = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &old_proof);
        assert_eq!(
            inner.handle_ingest_ingress_proof(old_proof.clone()),
            Ok(true)
        );
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("initial canonical proof is gossiped");

        let reanchored = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            old_proof.ingress_root.0,
            inner.config.consensus.chain_id,
            side_chain_block.block_hash,
        );
        assert_eq!(
            inner.handle_ingest_ingress_proof(reanchored.clone()),
            Ok(false)
        );
        assert_eq!(
            stored_proofs(&inner, data_commitment, &signer),
            vec![old_proof]
        );
        assert!(receivers.gossip_broadcast.try_recv().is_err());

        reorg_to_side_chain(&inner, &side_chain_block);
        inner.process_pending_ingress_proofs(side_chain_block.block_hash);

        assert_eq!(
            stored_proofs(&inner, data_commitment, &signer),
            vec![reanchored.clone()]
        );
        let (broadcast, _) = receivers
            .gossip_broadcast
            .try_recv()
            .expect("reanchored proof is gossiped after the peer reorgs")
            .into_parts();
        assert!(matches!(
            broadcast.data,
            GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(gossiped)) if gossiped == reanchored
        ));
    }

    #[test]
    fn ingest_rejects_a_range_past_chunk_count() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-range")
            .build();
        let (inner, mut receivers, signer, _genesis, _side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            64,
            0,
            3,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &proof);

        assert_eq!(
            inner.handle_ingest_ingress_proof(proof),
            Err(IngressProofError::InvalidSignature)
        );
        assert!(stored_proofs(&inner, data_commitment, &signer).is_empty());
        assert!(receivers.gossip_broadcast.try_recv().is_err());
    }

    #[test]
    fn ingest_drops_an_early_reanchor_and_does_not_gossip() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-reanchor")
            .build();
        let (inner, mut receivers, signer, genesis, _side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let data_root = irys_types::DataRoot(H256::random());
        let first = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            genesis.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &first);
        inner
            .handle_ingest_ingress_proof(first.clone())
            .expect("store first proof");
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("first proof is gossiped");

        let reanchored = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            first.ingress_root.0,
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        inner
            .handle_ingest_ingress_proof(reanchored)
            .expect("early reanchor is a benign drop");

        assert!(receivers.gossip_broadcast.try_recv().is_err());
        assert_eq!(stored_proofs(&inner, data_commitment, &signer), vec![first]);
    }

    #[test]
    fn canonical_proof_is_stored_while_side_chain_proof_waits() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-canonical-reanchor")
            .build();
        let (inner, mut receivers, signer, _genesis, side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let data_root = irys_types::DataRoot(H256::random());
        let side_chain_proof = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            side_chain_block.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &side_chain_proof);
        assert_eq!(
            inner.handle_ingest_ingress_proof(side_chain_proof),
            Ok(false)
        );
        assert!(receivers.gossip_broadcast.try_recv().is_err());

        let canonical_proof = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        inner
            .handle_ingest_ingress_proof(canonical_proof.clone())
            .expect("the canonical proof is stored while the side-chain proof waits");

        let (broadcast, _) = receivers
            .gossip_broadcast
            .try_recv()
            .expect("the replacing canonical proof is gossiped")
            .into_parts();
        match broadcast.data {
            GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(gossiped)) => {
                assert_eq!(gossiped, canonical_proof)
            }
            other => panic!("expected ingress proof broadcast, got {other:?}"),
        }
        assert_eq!(
            stored_proofs(&inner, data_commitment, &signer),
            vec![canonical_proof]
        );
    }

    #[test]
    fn ingest_gossips_a_wider_range() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-wider")
            .build();
        let (inner, mut receivers, signer, genesis, _side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let data_root = irys_types::DataRoot(H256::random());
        let narrow = signed_proof(
            &signer,
            data_root,
            64,
            0,
            1,
            H256::random(),
            inner.config.consensus.chain_id,
            genesis.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &narrow);
        inner
            .handle_ingest_ingress_proof(narrow)
            .expect("store narrow proof");
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("narrow proof is gossiped");

        let wider = signed_proof(
            &signer,
            data_root,
            64,
            0,
            2,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        inner
            .handle_ingest_ingress_proof(wider.clone())
            .expect("wider proof replaces narrow proof");

        let (broadcast, _) = receivers
            .gossip_broadcast
            .try_recv()
            .expect("wider proof is gossiped")
            .into_parts();
        match broadcast.data {
            GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(gossiped)) => {
                assert_eq!(gossiped, wider)
            }
            other => panic!("expected ingress proof broadcast, got {other:?}"),
        }
        assert_eq!(stored_proofs(&inner, data_commitment, &signer), vec![wider]);
    }

    #[test]
    fn ingest_rejects_a_foreign_chain_id() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-chain-id")
            .build();
        let (inner, mut receivers, signer, _genesis, _side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let mut proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            32,
            0,
            1,
            H256::random(),
            inner.config.consensus.chain_id + 1,
            tip.block_hash,
        );
        proof.signature = Default::default();
        // The root is not known here yet: the chain check must come before the
        // cache read (which would report a local database error) and before
        // signer recovery.
        assert_eq!(
            inner.handle_ingest_ingress_proof(proof.clone()),
            Err(IngressProofError::InvalidSignature)
        );
        let data_commitment = cache_data_root(&inner, &proof);

        assert_eq!(
            inner.handle_ingest_ingress_proof(proof),
            Err(IngressProofError::InvalidSignature)
        );
        assert!(stored_proofs(&inner, data_commitment, &signer).is_empty());
        assert!(receivers.gossip_broadcast.try_recv().is_err());
    }

    #[test]
    fn ingest_rejected_over_limit_is_benign_and_not_gossiped() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-over-limit")
            .build();
        let (inner, mut receivers, signer, _genesis, _side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let maximum_proofs = irys_types::MAX_STORED_INGRESS_PROOFS_PER_SIGNER;
        let data_root = irys_types::DataRoot(H256::random());
        let data_size = u64::from(maximum_proofs + 1) * inner.config.consensus.chunk_size;
        let first = signed_proof(
            &signer,
            data_root,
            data_size,
            0,
            1,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        let data_commitment = cache_data_root(&inner, &first);

        for chunk_start in 0..maximum_proofs {
            let proof = if chunk_start == 0 {
                first.clone()
            } else {
                signed_proof(
                    &signer,
                    data_root,
                    data_size,
                    u32::from(chunk_start),
                    u32::from(chunk_start) + 1,
                    H256::random(),
                    inner.config.consensus.chain_id,
                    tip.block_hash,
                )
            };
            inner
                .handle_ingest_ingress_proof(proof)
                .expect("store proof up to the signer limit");
            receivers
                .gossip_broadcast
                .try_recv()
                .expect("each stored proof is gossiped");
        }

        let over_limit = signed_proof(
            &signer,
            data_root,
            data_size,
            u32::from(maximum_proofs),
            u32::from(maximum_proofs) + 1,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        assert_eq!(inner.handle_ingest_ingress_proof(over_limit), Ok(false));
        assert!(receivers.gossip_broadcast.try_recv().is_err());
        assert_eq!(
            stored_proofs(&inner, data_commitment, &signer).len(),
            usize::from(maximum_proofs)
        );
    }

    #[test]
    fn ingest_validates_the_signature_before_parking_for_a_cached_data_root() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-cache-row")
            .build();
        let (inner, mut receivers, signer, _genesis, _side_chain_block, tip) =
            ingest_test_context(temp_dir.path());
        let mut proof = signed_proof(
            &signer,
            irys_types::DataRoot(H256::random()),
            32,
            0,
            1,
            H256::random(),
            inner.config.consensus.chain_id,
            tip.block_hash,
        );
        proof.signature = Default::default();

        assert_eq!(
            inner.handle_ingest_ingress_proof(proof),
            Err(IngressProofError::InvalidSignature)
        );
        assert!(receivers.gossip_broadcast.try_recv().is_err());
    }

    #[test]
    fn missing_cache_row_during_generation_is_retryable_generation_failed() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-proof-missing-cdr")
            .build();
        let (inner, _receivers, signer, _genesis, _side_chain_block, _tip) =
            ingest_test_context(temp_dir.path());
        let mut node_config = inner.config.node_config.clone();
        node_config.mining_key = signer.signer;
        let staked_config = Config::new_with_random_peer_id(node_config);
        let tx_id = H256::random();
        let commitment = DataCommitment(H256::random());
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, commitment, 0, 1)
            .expect("acquire generation lease");
        let err = generate_and_store_ingress_proof_from_chunk_roots(
            ProofContext {
                block_tree: &inner.block_tree_read_guard,
                block_index: &inner.block_index_guard,
                db: &inner.irys_db,
                config: &staked_config,
            },
            tx_id,
            commitment,
            0,
            1,
            None,
            vec![H256::random()],
            &inner.service_senders.gossip_broadcast,
            lease,
            || {},
            || Ok((0, ())),
            |_, ()| Ok(()),
        )
        .expect_err("missing cache row must fail");
        assert!(
            matches!(err, IngressProofGenerationError::GenerationFailed(_)) && !err.is_benign(),
            "expected retryable GenerationFailed, got {err:?}"
        );
    }
}

#[cfg(test)]
mod migrated_anchor_tests {
    use super::*;
    use irys_types::NodeConfig;

    #[test]
    fn select_migrated_anchor_uses_the_live_tip_as_the_signing_floor() {
        let mut node_config = NodeConfig::testing();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 2;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 5;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let anchor = H256::repeat_byte(9);
        let too_old = select_migrated_anchor(10, 6, anchor, &config).unwrap_err();
        assert!(matches!(
            too_old,
            IngressProofGenerationError::MigratedAnchorTooOld {
                anchor_height: 6,
                min_anchor_height: 7,
            }
        ));
        assert_eq!(
            select_migrated_anchor(10, 7, anchor, &config).unwrap(),
            anchor
        );
    }
}
