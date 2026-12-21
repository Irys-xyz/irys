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
macro_rules! define_one_shot_hook {
    ($slot:ident, $set:ident, $clear:ident, $guard:ident, $invoke_vis:vis fn $invoke:ident) => {
        thread_local! {
            static $slot: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
                const { std::cell::RefCell::new(None) };
        }

        pub(crate) fn $set(hook: impl FnOnce() + 'static) {
            $slot.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(hook));
            });
        }

        pub(crate) fn $clear() {
            $slot.with(|slot| {
                slot.borrow_mut().take();
            });
        }

        #[must_use = "the guard clears the installed one-shot test hook"]
        pub(crate) struct $guard;

        impl Drop for $guard {
            fn drop(&mut self) {
                $clear();
            }
        }

        $invoke_vis fn $invoke() {
            let hook = $slot.with(|slot| slot.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
    };
}

#[cfg(test)]
define_one_shot_hook!(
    POST_STORE_SIGNING_FLOOR_HOOK,
    set_post_store_signing_floor_hook,
    clear_post_store_signing_floor_hook,
    PostStoreSigningFloorHookGuard,
    fn invoke_post_store_signing_floor_hook
);

#[cfg(test)]
define_one_shot_hook!(
    STORE_TIP_SAMPLE_HOOK,
    set_store_tip_sample_hook,
    clear_store_tip_sample_hook,
    StoreTipSampleHookGuard,
    pub(crate) fn invoke_store_tip_sample_hook
);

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
        find_reusable_ingress_root(
            generation_state,
            self.db,
            self.config.irys_signer().address(),
            target,
        )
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
mod tests {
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
        BlockBody, CommitmentStatus, IrysBlockHeader, IrysSignature, NodeConfig, SealedBlock, U256,
        gossip::v2::{GossipBroadcastDataV2, GossipDataV2},
        ingress::{IngressProofV2, generate_ingress_proof_from_root},
        partition::PartitionAssignment,
    };
    use lru::LruCache;
    use reth::tasks::TaskExecutor;
    use std::num::NonZeroUsize;
    use std::sync::RwLock as StdRwLock;
    use tokio::sync::RwLock;

    struct IngestHarness {
        _tmp: irys_testing_utils::tempfile::TempDir,
        inner: ChunkIngressServiceInner,
        receivers: crate::services::ServiceReceivers,
        signer: IrysSigner,
        genesis: IrysBlockHeader,
        side_chain_block: IrysBlockHeader,
        tip: IrysBlockHeader,
    }

    impl IngestHarness {
        fn new(submit_assigned: bool) -> Self {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-proof-test")
                .build();
            let mut node_config = NodeConfig::testing();
            node_config.base_directory = tmp.path().to_path_buf();
            {
                let consensus = node_config.consensus.get_mut();
                consensus.chunk_size = 32;
                consensus.mempool.ingress_proof_anchor_expiry_depth = 4;
            }
            let config = Config::new_with_random_peer_id(node_config);
            let signer = IrysSigner::random_signer(&config.consensus);

            let make_hdr = |height: u64, prev: Option<H256>, diff: u64| {
                let mut h = new_mock_signed_header();
                h.height = height;
                if let Some(prev) = prev {
                    h.previous_block_hash = prev;
                }
                h.cumulative_diff = diff.into();
                h.test_sign();
                h
            };
            let seal = |h: &IrysBlockHeader| {
                Arc::new(
                    SealedBlock::new(
                        h.clone(),
                        BlockBody {
                            block_hash: h.block_hash,
                            ..Default::default()
                        },
                        irys_types::ConsensusConfig::testing().chain_id,
                    )
                    .expect("seal block"),
                )
            };

            let genesis = make_hdr(0, None, 0);
            let tip = make_hdr(1, Some(genesis.block_hash), 1);
            let side_chain_block = make_hdr(1, Some(genesis.block_hash), 1);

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

            let mut block_tree = BlockTree::new(&genesis, config.consensus.clone());
            block_tree
                .add_common(
                    tip.block_hash,
                    &seal(&tip),
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::new(epoch_snapshot),
                    dummy_ema_snapshot(),
                    ChainState::Onchain,
                )
                .expect("add tip");
            block_tree
                .add_common(
                    side_chain_block.block_hash,
                    &seal(&side_chain_block),
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::new(EpochSnapshot::default()),
                    dummy_ema_snapshot(),
                    ChainState::Validated(BlockState::ValidBlock),
                )
                .expect("add side-chain block");
            block_tree.mark_tip(&tip.block_hash).expect("mark tip");

            let irys_db =
                DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))
                    .expect("open test db");
            let (service_senders, receivers) = crate::test_helpers::build_test_service_senders();
            let ingress_address = config.irys_signer().address();
            let max_pending = config.mempool.max_pending_ingress_proofs;
            let inner = ChunkIngressServiceInner {
                block_tree_read_guard: BlockTreeReadGuard::new(Arc::new(StdRwLock::new(
                    block_tree,
                ))),
                block_index_guard: BlockIndexReadGuard::new(
                    irys_domain::BlockIndex::new_for_testing(irys_db.clone()),
                ),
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
                pending_chunks: Arc::new(RwLock::new(super::super::PriorityPendingChunks::new(
                    8, 8,
                ))),
                pending_ingress_proofs: std::sync::Mutex::new(
                    super::super::pending_ingress_proofs::PendingIngressProofs::new(max_pending),
                ),
                chunk_data_writer:
                    super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
                ingress_proof_generation_state: IngressProofGenerationState::default(),
                ingress_proof_readiness_scheduler:
                    super::super::chunks::IngressProofReadinessScheduler::closed_for_test(),
                http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
                ingress_address,
            };
            Self {
                _tmp: tmp,
                inner,
                receivers,
                signer,
                genesis,
                side_chain_block,
                tip,
            }
        }

        fn proof_with(
            &self,
            data_root: DataRoot,
            data_size: u64,
            (chunk_start, chunk_end): (u32, u32),
            ingress_root: H256,
            chain_id: u64,
            anchor: H256,
        ) -> IngressProof {
            generate_ingress_proof_from_root(
                &self.signer,
                data_root.0,
                data_root,
                data_size,
                chunk_start,
                chunk_end,
                IngressRoot(ingress_root),
                chain_id,
                anchor,
            )
            .expect("sign ingress proof")
        }

        fn proof(
            &self,
            root: DataRoot,
            size: u64,
            range: (u32, u32),
            anchor: H256,
        ) -> IngressProof {
            self.proof_with(
                root,
                size,
                range,
                H256::random(),
                self.inner.config.consensus.chain_id,
                anchor,
            )
        }

        fn random_proof(&self, size: u64, range: (u32, u32), anchor: H256) -> IngressProof {
            self.proof(DataRoot(H256::random()), size, range, anchor)
        }

        fn ingest(&self, p: IngressProof) -> Result<bool, IngressProofError> {
            self.inner.handle_ingest_ingress_proof(p)
        }

        fn pending_counts(&self) -> (usize, usize) {
            let p = self.inner.pending_ingress_proofs.lock().expect("lock");
            (p.len(), p.signer_count(self.signer.address()))
        }

        fn cache_root(&self, proof: &IngressProof) -> DataCommitment {
            let commitment = proof
                .data_commitment(&self.inner.config.data_tree_geometry())
                .expect("derive data commitment");
            self.inner
                .irys_db
                .update_cache_eyre(|tx| {
                    tx.put::<CachedDataRoots>(
                        commitment,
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
            commitment
        }

        fn stored_proofs(&self, commitment: DataCommitment) -> Vec<IngressProof> {
            let tx_id = self
                .inner
                .irys_db
                .view_cache_eyre(|tx| {
                    Ok(tx
                        .get::<CachedDataRoots>(commitment)?
                        .expect("cached data root")
                        .txid_set[0])
                })
                .expect("read cached tx id");
            self.inner
                .irys_db
                .view_cache_eyre(|tx| {
                    ingress_proofs_by_tx_signer(tx, tx_id, self.signer.address())
                        .map(|proofs| proofs.into_iter().map(|p| p.proof.clone()).collect())
                })
                .expect("read stored proofs")
        }

        fn expect_gossip_proof(&mut self) -> IngressProof {
            let (broadcast, _) = self
                .receivers
                .gossip_broadcast
                .try_recv()
                .expect("expected gossip broadcast")
                .into_parts();
            match broadcast.data {
                GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(proof)) => proof,
                other => panic!("expected ingress proof broadcast, got {other:?}"),
            }
        }

        fn assert_no_gossip(&mut self) {
            assert!(self.receivers.gossip_broadcast.try_recv().is_err());
        }

        fn extend_and_mark_tip(
            &self,
            mut base: IrysBlockHeader,
            count: u64,
            cum_diff_step: u64,
        ) -> IrysBlockHeader {
            let snap = self
                .inner
                .block_tree_read_guard
                .read()
                .canonical_epoch_snapshot();
            let mut tree = self.inner.block_tree_read_guard.write();
            for _ in 0..count {
                let mut next = new_mock_signed_header();
                next.height = base.height + 1;
                next.previous_block_hash = base.block_hash;
                next.cumulative_diff = base.cumulative_diff + U256::from(cum_diff_step);
                next.test_sign();
                let sealed = Arc::new(
                    SealedBlock::new(
                        next.clone(),
                        BlockBody {
                            block_hash: next.block_hash,
                            ..Default::default()
                        },
                        irys_types::ConsensusConfig::testing().chain_id,
                    )
                    .expect("seal extension"),
                );
                tree.add_common(
                    next.block_hash,
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::clone(&snap),
                    dummy_ema_snapshot(),
                    ChainState::Validated(BlockState::ValidBlock),
                )
                .expect("add extension");
                assert!(tree.mark_tip(&next.block_hash).expect("mark tip"));
                base = next;
            }
            base
        }

        fn reorg_to_side_chain(&self) {
            self.extend_and_mark_tip(self.side_chain_block.clone(), 1, 1);
        }
    }

    #[test]
    fn anchor_window_and_signing_floor_invariants() {
        // 1. Next-block anchor inclusion rejects an anchor the current tip still accepts.
        assert!(!next_block_can_include_anchor(10, 7, 3));
        assert!(next_block_can_include_anchor(10, 8, 3));
        assert!(next_block_can_include_anchor(10, 10, 3));

        // 2. Migrated-anchor selection uses live tip + migration depth as signing floor.
        let mut nc = NodeConfig::testing();
        let c = nc.consensus.get_mut();
        c.block_migration_depth = 2;
        c.mempool.ingress_proof_anchor_expiry_depth = 5;
        let cfg = Config::new_with_random_peer_id(nc);
        let anchor = H256::repeat_byte(9);
        assert!(matches!(
            select_migrated_anchor(10, 6, anchor, &cfg).unwrap_err(),
            IngressProofGenerationError::MigratedAnchorTooOld {
                anchor_height: 6,
                min_anchor_height: 7,
            }
        ));
        assert_eq!(select_migrated_anchor(10, 7, anchor, &cfg).unwrap(), anchor);

        // 3. Unknown anchor is distinct from a known valid anchor.
        let h = IngestHarness::new(false);
        let dummy = |anchor| {
            IngressProof::V2(IngressProofV2 {
                signature: IrysSignature::default(),
                tx_id: H256::zero(),
                data_root: DataRoot(H256::zero()),
                data_size: 1,
                chunk_start: 0,
                chunk_end: 1,
                ingress_root: IngressRoot(H256::zero()),
                chain_id: 0,
                anchor,
            })
        };
        let err = ChunkIngressServiceInner::validate_ingress_proof_anchor_static(
            &h.inner.block_tree_read_guard,
            &h.inner.irys_db,
            &h.inner.config,
            &dummy(H256::random()),
        )
        .unwrap_err();
        assert!(
            matches!(err, IngressProofError::UnknownAnchor(_)),
            "{err:?}"
        );
        ChunkIngressServiceInner::validate_ingress_proof_anchor_static(
            &h.inner.block_tree_read_guard,
            &h.inner.irys_db,
            &h.inner.config,
            &dummy(h.genesis.block_hash()),
        )
        .expect("genesis anchor is known and within expiry");
    }

    #[test]
    fn generation_state_leases_and_retries() {
        let (senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let state = IngressProofGenerationState::new(senders.chunk_ingress.clone());
        let (comm, tx_id) = (DataCommitment(H256::random()), H256::random());

        // 1. Root-check lease coalesces arrivals and keeps an arrival after release before drop.
        let mut root_lease = state.try_acquire_root_check(comm).expect("first");
        assert!(state.try_acquire_root_check(comm).is_none());
        assert!(root_lease.take_pending_or_release());
        assert!(!root_lease.take_pending_or_release());
        let next_root = state.try_acquire_root_check(comm).expect("new lease");
        drop(root_lease);
        assert!(state.try_acquire_root_check(comm).is_none());
        drop(next_root);
        assert!(state.try_acquire_root_check(comm).is_some());

        // 2. Generation lease atomicity: overlap rejected, adjacent & other tx allowed, drop frees.
        let lease = state.try_acquire(tx_id, comm, 0, 8).expect("first");
        assert!(state.is_generating(tx_id, 0, 8));
        assert!(state.try_acquire(tx_id, comm, 4, 8).is_none());
        let adj = state.try_acquire(tx_id, comm, 8, 12).expect("adjacent");
        let other = state
            .try_acquire(H256::random(), comm, 4, 8)
            .expect("other tx");
        drop(lease);
        assert!(!state.is_generating(tx_id, 0, 8));
        assert!(state.try_acquire(tx_id, comm, 4, 8).is_some());
        drop((adj, other));

        // 3. Contended upload checks deduplicate per range and send once on release; uncontended sends none.
        let lease = state.try_acquire(tx_id, comm, 0, 8).expect("first");
        for _ in 0..3 {
            assert!(
                state
                    .try_acquire_or_record_pending_check(tx_id, comm, 2, 6)
                    .is_none()
            );
        }
        assert_eq!(state.read().pending_checks[&tx_id].len(), 1);
        drop(lease);
        let (msg, _) = receivers
            .chunk_ingress
            .try_recv()
            .expect("pending check")
            .into_parts();
        assert!(
            matches!(msg, ChunkIngressMessage::TryGenerateProofsForTxs(txs) if txs == vec![(tx_id, comm)])
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());

        drop(
            state
                .try_acquire_or_record_pending_check(tx_id, comm, 0, 8)
                .expect("uncontended"),
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());

        // 4. Retries are bounded (1..=32s), coalesced while in-flight, and reset on clear.
        assert_eq!(state.reserve_retry(tx_id), Some(Duration::from_secs(1)));
        assert_eq!(state.reserve_retry(tx_id), None);
        for secs in [2, 4, 8, 16, 32] {
            state.mark_retry_dispatched(tx_id);
            assert_eq!(state.reserve_retry(tx_id), Some(Duration::from_secs(secs)));
        }
        state.mark_retry_dispatched(tx_id);
        assert_eq!(state.reserve_retry(tx_id), None);
        state.clear_retries(tx_id);
        assert_eq!(state.reserve_retry(tx_id), Some(Duration::from_secs(1)));
    }

    #[test]
    fn ingest_validation_rejections_and_tagged_digest() {
        let mut h = IngestHarness::new(false);
        let chain_id = h.inner.config.consensus.chain_id;

        // 1. Foreign chain_id rejected before cache read & signer recovery, and after caching.
        let mut foreign_bad = h.proof_with(
            DataRoot(H256::repeat_byte(1)),
            32,
            (0, 1),
            H256::random(),
            chain_id + 1,
            h.tip.block_hash,
        );
        foreign_bad.signature = Default::default();
        assert_eq!(
            h.ingest(foreign_bad.clone()),
            Err(IngressProofError::InvalidSignature)
        );
        let foreign_comm = h.cache_root(&foreign_bad);
        assert_eq!(
            h.ingest(foreign_bad),
            Err(IngressProofError::InvalidSignature)
        );
        let foreign_ok_sig = h.proof_with(
            DataRoot(H256::repeat_byte(1)),
            32,
            (0, 1),
            H256::random(),
            chain_id + 1,
            h.genesis.block_hash,
        );
        assert_eq!(
            h.ingest(foreign_ok_sig),
            Err(IngressProofError::InvalidSignature)
        );
        assert!(h.stored_proofs(foreign_comm).is_empty());
        h.assert_no_gossip();

        // 2. Valid same-chain tagged-digest proof is accepted, stored, and gossiped;
        //    old-RLP signature (#1949) is rejected as UnstakedAddress without overwriting/gossip.
        let valid = h.proof(
            DataRoot(H256::repeat_byte(2)),
            32,
            (0, 1),
            h.genesis.block_hash,
        );
        let valid_comm = h.cache_root(&valid);
        assert_eq!(h.ingest(valid.clone()), Ok(true));
        assert_eq!(h.stored_proofs(valid_comm), vec![valid.clone()]);
        assert_eq!(h.expect_gossip_proof(), valid);

        let mut old_rlp = valid.clone();
        crate::test_helpers::replace_ingress_signature_with_old_rlp(&h.signer, &mut old_rlp);
        assert_eq!(h.ingest(old_rlp), Err(IngressProofError::UnstakedAddress));
        assert_eq!(h.stored_proofs(valid_comm), vec![valid]);
        h.assert_no_gossip();

        // 3. Range past chunk count (64B = 2 chunks, range [0, 3)) -> InvalidSignature.
        let past_range = h.random_proof(64, (0, 3), h.tip.block_hash);
        let range_comm = h.cache_root(&past_range);
        assert_eq!(
            h.ingest(past_range),
            Err(IngressProofError::InvalidSignature)
        );
        assert!(h.stored_proofs(range_comm).is_empty());
        h.assert_no_gossip();

        // 4. Invalid signature is rejected before parking for an uncached data_root.
        let mut uncached_bad = h.random_proof(32, (0, 1), h.tip.block_hash);
        uncached_bad.signature = Default::default();
        assert_eq!(
            h.ingest(uncached_bad),
            Err(IngressProofError::InvalidSignature)
        );
        assert_eq!(h.pending_counts().0, 0);
        h.assert_no_gossip();

        // 5. Missing CachedDataRoots row during local generation is retryable (non-benign).
        let mut nc = h.inner.config.node_config.clone();
        nc.mining_key = h.signer.signer;
        let staked_cfg = Config::new_with_random_peer_id(nc);
        let (tx_id, missing_comm) = (H256::random(), DataCommitment(H256::random()));
        let lease = h
            .inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, missing_comm, 0, 1)
            .unwrap();
        let err = generate_and_store_ingress_proof_from_chunk_roots(
            ProofContext {
                block_tree: &h.inner.block_tree_read_guard,
                block_index: &h.inner.block_index_guard,
                db: &h.inner.irys_db,
                config: &staked_cfg,
            },
            tx_id,
            missing_comm,
            0,
            1,
            None,
            vec![H256::random()],
            &h.inner.service_senders.gossip_broadcast,
            lease,
            || {},
            || Ok((0, ())),
            |_, ()| Ok(()),
        )
        .expect_err("missing cache row must fail");
        assert!(
            matches!(err, IngressProofGenerationError::GenerationFailed(_)) && !err.is_benign(),
            "{err:?}"
        );
    }

    #[test]
    fn ingest_replacement_early_reanchor_wider_range_and_limit() {
        let mut h = IngestHarness::new(false);
        let chain_id = h.inner.config.consensus.chain_id;

        // 1. Early reanchor is a benign drop (Ok(true)) and does not gossip or overwrite.
        let r1 = DataRoot(H256::random());
        let first = h.proof(r1, 64, (0, 2), h.genesis.block_hash);
        let c1 = h.cache_root(&first);
        assert_eq!(h.ingest(first.clone()), Ok(true));
        assert_eq!(h.expect_gossip_proof(), first);
        let early = h.proof_with(
            r1,
            64,
            (0, 2),
            first.ingress_root.0,
            chain_id,
            h.tip.block_hash,
        );
        assert_eq!(h.ingest(early), Ok(true));
        h.assert_no_gossip();
        assert_eq!(h.stored_proofs(c1), vec![first]);

        // 2. Wider range replaces narrow range and gossips the wider proof.
        let r2 = DataRoot(H256::random());
        let narrow = h.proof(r2, 64, (0, 1), h.genesis.block_hash);
        let c2 = h.cache_root(&narrow);
        assert_eq!(h.ingest(narrow), Ok(true));
        h.expect_gossip_proof();
        let wider = h.proof(r2, 64, (0, 2), h.tip.block_hash);
        assert_eq!(h.ingest(wider.clone()), Ok(true));
        assert_eq!(h.expect_gossip_proof(), wider);
        assert_eq!(h.stored_proofs(c2), vec![wider]);

        // 3. Over-limit per signer is benign (Ok(false)), not stored, and not gossiped.
        let max_proofs = irys_types::MAX_STORED_INGRESS_PROOFS_PER_SIGNER;
        let r3 = DataRoot(H256::random());
        let data_size = u64::from(max_proofs + 1) * h.inner.config.consensus.chunk_size;
        let mut c3 = None;
        for s in 0..max_proofs {
            let p = h.proof(
                r3,
                data_size,
                (u32::from(s), u32::from(s) + 1),
                h.tip.block_hash,
            );
            c3.get_or_insert_with(|| h.cache_root(&p));
            assert_eq!(h.ingest(p), Ok(true));
            h.expect_gossip_proof();
        }
        let over = h.proof(
            r3,
            data_size,
            (u32::from(max_proofs), u32::from(max_proofs) + 1),
            h.tip.block_hash,
        );
        assert_eq!(h.ingest(over), Ok(false));
        h.assert_no_gossip();
        assert_eq!(h.stored_proofs(c3.unwrap()).len(), usize::from(max_proofs));
    }

    #[test]
    fn ingest_side_chain_parking_reorg_and_canonical_race() {
        // 1. Side-chain parking, prevalidation drain refusal, concurrent canonical storage,
        //    and reorg draining (including later-reorg reanchor replacement).
        {
            let mut h = IngestHarness::new(false);
            let side_hash = h.side_chain_block.block_hash;
            let chain_id = h.inner.config.consensus.chain_id;

            let side_proof = h.random_proof(64, (0, 2), side_hash);
            let side_id = side_proof.id(&h.inner.config.data_tree_geometry());
            let side_comm = h.cache_root(&side_proof);
            assert_eq!(h.ingest(side_proof.clone()), Ok(false));
            assert!(h.stored_proofs(side_comm).is_empty());
            h.assert_no_gossip();
            assert_eq!(h.pending_counts().0, 1);
            assert!(
                h.inner
                    .drain_pending_ingress_proofs(PendingProofKey::Anchor(side_hash), Some(side_id))
                    .is_none()
            );
            assert_eq!(h.pending_counts().0, 1);
            assert!(h.stored_proofs(side_comm).is_empty());

            // Same-root canonical proof is stored & gossiped while a side-chain proof waits.
            let r_dual = DataRoot(H256::random());
            let waiting = h.proof(r_dual, 64, (0, 2), side_hash);
            let dual_comm = h.cache_root(&waiting);
            assert_eq!(h.ingest(waiting), Ok(false));
            h.assert_no_gossip();
            let canonical = h.proof(r_dual, 64, (0, 2), h.tip.block_hash);
            assert_eq!(h.ingest(canonical.clone()), Ok(true));
            assert_eq!(h.expect_gossip_proof(), canonical);
            assert_eq!(h.stored_proofs(dual_comm), vec![canonical]);

            // Canonical proof stored, then reanchored on side-chain -> replaces after reorg.
            let r_reorg = DataRoot(H256::random());
            let old = h.proof(r_reorg, 64, (0, 2), h.tip.block_hash);
            let reorg_comm = h.cache_root(&old);
            assert_eq!(h.ingest(old.clone()), Ok(true));
            assert_eq!(h.expect_gossip_proof(), old);
            let reanchored =
                h.proof_with(r_reorg, 64, (0, 2), old.ingress_root.0, chain_id, side_hash);
            assert_eq!(h.ingest(reanchored.clone()), Ok(false));
            assert_eq!(h.stored_proofs(reorg_comm), vec![old]);
            h.assert_no_gossip();

            h.reorg_to_side_chain();
            h.inner.process_pending_ingress_proofs(side_hash);
            assert_eq!(h.stored_proofs(side_comm), vec![side_proof.clone()]);
            assert_eq!(h.stored_proofs(reorg_comm), vec![reanchored.clone()]);
            let mut gossiped = Vec::new();
            while let Ok(msg) = h.receivers.gossip_broadcast.try_recv() {
                if let GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(p)) =
                    msg.into_parts().0.data
                {
                    gossiped.push(p);
                }
            }
            assert!(gossiped.contains(&side_proof) && gossiped.contains(&reanchored));
        }

        // 2. Canonical transition between lookup and park drains immediately without manual drain.
        {
            let mut h = IngestHarness::new(false);
            let p = h.random_proof(32, (0, 1), h.side_chain_block.block_hash);
            let comm = h.cache_root(&p);
            assert_eq!(
                h.inner
                    .handle_ingest_ingress_proof_with_before_park(p.clone(), None, || h
                        .reorg_to_side_chain()),
                Ok(true)
            );
            assert_eq!(h.stored_proofs(comm), vec![p.clone()]);
            assert_eq!(h.pending_counts().0, 0);
            assert_eq!(h.expect_gossip_proof(), p);
        }
    }

    #[test]
    fn ingest_pending_signer_caps_and_expiry() {
        // 1. Submit-assigned signer parks beyond the staked-only per-signer cap.
        {
            let h = IngestHarness::new(true);
            let staked_cap = h.inner.config.mempool.max_pending_ingress_proofs_per_signer;
            assert_eq!(staked_cap, 8);
            assert_eq!(
                h.inner
                    .config
                    .mempool
                    .max_pending_ingress_proofs_per_submit_assigned_signer,
                64
            );
            for _ in 0..=staked_cap {
                let p = h.random_proof(32, (0, 1), h.side_chain_block.block_hash);
                h.cache_root(&p);
                assert_eq!(h.ingest(p), Ok(false));
            }
            assert_eq!(h.pending_counts(), (staked_cap + 1, staked_cap + 1));
        }

        // 2. Parked side-chain proofs expire once canonical tip advances past expiry_depth.
        {
            let h = IngestHarness::new(false);
            let cap = h.inner.config.mempool.max_pending_ingress_proofs_per_signer;
            for _ in 0..cap {
                let p = h.random_proof(32, (0, 1), h.side_chain_block.block_hash);
                h.cache_root(&p);
                assert_eq!(h.ingest(p), Ok(false));
            }
            assert_eq!(h.pending_counts(), (cap, cap));
            let expiry = u64::from(
                h.inner
                    .config
                    .consensus
                    .mempool
                    .ingress_proof_anchor_expiry_depth,
            );
            let new_tip = h.extend_and_mark_tip(h.tip.clone(), expiry + 1, 1);
            h.inner.process_pending_ingress_proofs(new_tip.block_hash);
            assert_eq!(h.pending_counts(), (0, 0));

            let fresh = h.random_proof(32, (0, 1), H256::random());
            h.cache_root(&fresh);
            assert_eq!(h.ingest(fresh), Ok(false));
            assert_eq!(h.pending_counts(), (1, 1));
        }
    }
}
