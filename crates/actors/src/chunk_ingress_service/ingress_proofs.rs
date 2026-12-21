use super::{ChunkIngressMessage, ChunkIngressServiceInner};
use irys_database::DatabaseProvider;
use irys_database::StoreOutcome;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::data_size_to_chunk_count;
use irys_database::{cached_data_root_by_commitment, complete_ingress_chunk_roots_in_range};
use irys_domain::{BlockIndexReadGuard, BlockTreeReadGuard, StorageModulesReadGuard};
use irys_types::irys::IrysSigner;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    BlockHash, Config, DataCommitment, DataLedger, H256, IngressProof, SendTraced as _, Traced,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{debug, error, warn};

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

    pub(crate) fn remember_finished_ingress_root(
        &self,
        tx_id: H256,
        data_commitment: DataCommitment,
        data_root: irys_types::DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
        ingress_root: irys_types::IngressRoot,
    ) {
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        // An entry leaves only when its store succeeds. Cap the map, so a tx
        // that is pruned during index lag cannot keep its entry forever.
        if inner.finished_roots.len() >= MAX_FINISHED_INGRESS_ROOTS
            && !inner
                .finished_roots
                .contains_key(&(tx_id, chunk_start, chunk_end))
        {
            inner.finished_roots.pop_first();
        }
        inner.finished_roots.insert(
            (tx_id, chunk_start, chunk_end),
            FinishedIngressRoot {
                data_commitment,
                data_root,
                data_size,
                ingress_root,
            },
        );
    }

    pub(crate) fn finished_ingress_root(
        &self,
        tx_id: H256,
        data_commitment: DataCommitment,
        data_root: irys_types::DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
    ) -> Option<irys_types::IngressRoot> {
        let inner = self
            .inner
            .read()
            .expect("proof generation state lock poisoned");
        let finished = inner.finished_roots.get(&(tx_id, chunk_start, chunk_end))?;
        (finished.data_commitment == data_commitment
            && finished.data_root == data_root
            && finished.data_size == data_size)
            .then_some(finished.ingress_root)
    }

    pub(crate) fn forget_finished_ingress_root(
        &self,
        tx_id: H256,
        chunk_start: u32,
        chunk_end: u32,
    ) {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .finished_roots
            .remove(&(tx_id, chunk_start, chunk_end));
    }

    pub fn try_acquire(
        &self,
        tx_id: H256,
        data_commitment: DataCommitment,
        chunk_start: u32,
        chunk_end: u32,
    ) -> Option<IngressProofGenerationLease> {
        if chunk_start >= chunk_end {
            return None;
        }
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        let active = inner.active.entry(tx_id).or_default();
        if active
            .iter()
            .any(|&(start, end)| chunk_start < end && start < chunk_end)
        {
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
        if chunk_start >= chunk_end {
            return None;
        }
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        let active = inner.active.entry(tx_id).or_default();
        if active
            .iter()
            .any(|&(start, end)| chunk_start < end && start < chunk_end)
        {
            inner
                .pending_checks
                .entry(tx_id)
                .or_default()
                .insert((chunk_start, chunk_end));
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

    pub(crate) fn try_acquire_root_check(
        &self,
        data_commitment: DataCommitment,
    ) -> Option<IngressProofRootCheckLease> {
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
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
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        if !inner.active_root_checks.contains(&data_commitment) {
            return false;
        }
        inner.pending_root_checks.insert(data_commitment);
        true
    }

    #[cfg(test)]
    pub(crate) fn whole_range_check_count(&self) -> usize {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
            .whole_range_checks
    }

    #[cfg(test)]
    pub(crate) fn record_whole_range_check(&self) {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .whole_range_checks += 1;
    }

    #[cfg(test)]
    pub(crate) fn assigned_range_check_count(&self) -> usize {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
            .assigned_range_checks
    }

    #[cfg(test)]
    pub(crate) fn record_assigned_range_check(&self) {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .assigned_range_checks += 1;
    }

    #[cfg(test)]
    pub(crate) fn is_generating(&self, tx_id: H256, chunk_start: u32, chunk_end: u32) -> bool {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
            .active
            .get(&tx_id)
            .is_some_and(|ranges| {
                ranges
                    .iter()
                    .any(|&(start, end)| chunk_start < end && start < chunk_end)
            })
    }

    #[cfg(test)]
    pub(crate) fn has_pending_check(&self, tx_id: H256, chunk_start: u32, chunk_end: u32) -> bool {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
            .pending_checks
            .get(&tx_id)
            .is_some_and(|ranges| ranges.contains(&(chunk_start, chunk_end)))
    }

    /// Reserves one bounded, monotonic retry for a failed generation attempt.
    /// Concurrent failures coalesce, and persistent failures stop after the
    /// capped sequence instead of creating an unbounded retry loop.
    pub(crate) fn reserve_retry(&self, tx_id: H256) -> Option<Duration> {
        const MAX_RETRIES: u8 = 6;
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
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
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .retry_scheduled
            .remove(&tx_id);
    }

    pub(crate) fn clear_retries(&self, tx_id: H256) {
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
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
        let mut inner = self
            .state
            .inner
            .write()
            .expect("proof generation state lock poisoned");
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
        let mut inner = self
            .state
            .inner
            .write()
            .expect("proof generation state lock poisoned");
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
            let mut inner = self
                .state
                .inner
                .write()
                .expect("proof generation state lock poisoned");
            if let Some(active) = inner.active.get_mut(&self.tx_id) {
                active.retain(|range| *range != (self.chunk_start, self.chunk_end));
                if active.is_empty() {
                    inner.active.remove(&self.tx_id);
                }
            }
            let pending_check = inner
                .pending_checks
                .get_mut(&self.tx_id)
                .is_some_and(|ranges| {
                    let before = ranges.len();
                    ranges.retain(|&(start, end)| {
                        !(start < self.chunk_end && self.chunk_start < end)
                    });
                    before != ranges.len()
                });
            if inner
                .pending_checks
                .get(&self.tx_id)
                .is_some_and(BTreeSet::is_empty)
            {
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
        let anchor_height = match self.validate_ingress_proof_anchor(&ingress_proof) {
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
            let tx_id = ingress_proof.tx_id;
            let proof_id = ingress_proof.id(&geometry);
            let proof_data_root = ingress_proof.data_root;
            let proof_data_size = ingress_proof.data_size;
            before_park();
            let queued = self
                .pending_ingress_proofs
                .lock()
                .expect("pending ingress proofs lock poisoned")
                .put(
                    ingress_proof,
                    address,
                    signer_cap,
                    anchor_height,
                    parked_at_height,
                    &geometry,
                );
            if !queued {
                return Ok(false);
            }
            let known_after_park = self
                .irys_db
                .view_cache_eyre(|tx| {
                    Ok(
                        cached_data_root_by_commitment(tx, data_commitment)?.is_some_and(
                            |cached| {
                                cached.txid_set.contains(&tx_id)
                                    && cached.data_root == proof_data_root
                                    && cached.data_size == proof_data_size
                            },
                        ),
                    )
                })
                .map_err(|error| IngressProofError::DatabaseError(error.to_string()))?;
            if known_after_park {
                return self
                    .process_pending_ingress_proofs_for_tx_result(tx_id, Some(proof_id))
                    .unwrap_or(Ok(false));
            }
            return Ok(false);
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
            let proof_id = ingress_proof.id(&geometry);
            debug!(
                ingress_proof.data_root = ?ingress_proof.data_root,
                ingress_proof.anchor = ?anchor,
                ?anchor_height,
                "parking ingress proof until its anchor becomes canonical"
            );
            before_park();
            let queued = {
                self.pending_ingress_proofs
                    .lock()
                    .expect("pending ingress proofs lock poisoned")
                    .put(
                        ingress_proof,
                        address,
                        signer_cap,
                        anchor_height,
                        parked_at_height,
                        &geometry,
                    )
            };
            if !queued {
                debug!(
                    ingress_proof.anchor = ?anchor,
                    "pending ingress proof rejected at capacity"
                );
                return Ok(false);
            }

            // The pool mutex is released before the tree lookup. Every path
            // follows this order so canonical advancement cannot deadlock a
            // concurrent pending-proof drain.
            let canonical_after_park = crate::anchor_validation::get_anchor_height(
                &self.block_tree_read_guard,
                &self.irys_db,
                anchor,
                true,
            )
            .map_err(|error| IngressProofError::DatabaseError(error.to_string()))?;
            if canonical_after_park.is_some() {
                return self
                    .process_pending_ingress_proofs_for(anchor, Some(proof_id))
                    .unwrap_or(Ok(false));
            }
            return Ok(false);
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
        let store_outcome = super::chunks::store_ingress_proof_with_retry(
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

    /// Re-ingest proofs parked for `anchor` after its chain status changes.
    pub(crate) fn process_pending_ingress_proofs(&self, anchor: irys_types::BlockHash) {
        let _ = self.process_pending_ingress_proofs_for(anchor, None);
    }

    fn process_pending_ingress_proofs_for(
        &self,
        anchor: irys_types::BlockHash,
        result_for: Option<H256>,
    ) -> Option<Result<bool, IngressProofError>> {
        // Resolve canonical state before taking the pool mutex. Ingress never
        // holds the pool mutex while acquiring the block-tree lock.
        let latest_height = match self.block_tree_read_guard.latest_canonical_block_height() {
            Some(height) => height,
            None => {
                warn!("Unable to prune pending ingress proofs without a canonical tip");
                return None;
            }
        };
        let anchor_expiry_depth = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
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
        let pending = self
            .pending_ingress_proofs
            .lock()
            .expect("pending ingress proofs lock poisoned")
            .take_for_anchor(anchor, latest_height, anchor_expiry_depth);
        let geometry = self.config.data_tree_geometry();
        let mut requested_result = None;
        for pending in pending {
            let proof_id_matches =
                result_for.is_some_and(|wanted| pending.proof.id(&geometry) == wanted);
            let proof = pending.proof;
            let proof_anchor = proof.anchor;
            let result = self.handle_ingest_ingress_proof_with_before_park(
                proof,
                Some(pending.parked_at_height),
                || {},
            );
            if proof_id_matches {
                requested_result = Some(result);
            } else if let Err(error) = result {
                warn!(
                    proof.anchor = ?proof_anchor,
                    "Failed to ingest parked ingress proof after its anchor became known: {error:?}"
                );
            }
        }
        requested_result
    }

    pub(crate) fn process_pending_ingress_proofs_for_tx(&self, tx_id: H256) {
        let _ = self.process_pending_ingress_proofs_for_tx_result(tx_id, None);
    }

    fn process_pending_ingress_proofs_for_tx_result(
        &self,
        tx_id: H256,
        result_for: Option<H256>,
    ) -> Option<Result<bool, IngressProofError>> {
        let latest_height = self.block_tree_read_guard.latest_canonical_block_height()?;
        let anchor_expiry_depth = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let pending = self
            .pending_ingress_proofs
            .lock()
            .expect("pending ingress proofs lock poisoned")
            .take_for_tx(tx_id, latest_height, anchor_expiry_depth);
        let geometry = self.config.data_tree_geometry();
        let mut requested_result = None;
        for pending in pending {
            let proof_id_matches =
                result_for.is_some_and(|wanted| pending.proof.id(&geometry) == wanted);
            let result = self.handle_ingest_ingress_proof_with_before_park(
                pending.proof,
                Some(pending.parked_at_height),
                || {},
            );
            if proof_id_matches {
                requested_result = Some(result);
            } else if let Err(error) = result {
                warn!(
                    ?tx_id,
                    ?error,
                    "Failed to ingest parked ingress proof after tx arrival"
                );
            }
        }
        requested_result
    }

    pub(crate) fn validate_ingress_proof_anchor(
        &self,
        ingress_proof: &IngressProof,
    ) -> Result<u64, IngressProofError> {
        Self::validate_ingress_proof_anchor_static(
            &self.block_tree_read_guard,
            &self.irys_db,
            &self.config,
            ingress_proof,
        )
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
        let anchor_height = match crate::anchor_validation::get_anchor_height(
            block_tree_read_guard,
            irys_db,
            ingress_proof.anchor,
            false, /* does not need to be canonical */
        )
        .map_err(|db_err| IngressProofError::DatabaseError(db_err.to_string()))?
        {
            Some(height) => height,
            None => {
                return Err(IngressProofError::UnknownAnchor(ingress_proof.anchor));
            }
        };

        // check consensus config

        let min_anchor_height = latest_height
            .saturating_sub(config.consensus.mempool.ingress_proof_anchor_expiry_depth as u64);

        let too_old = anchor_height < min_anchor_height;

        if too_old {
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
        match Self::validate_ingress_proof_anchor_static(
            block_tree_read_guard,
            irys_db,
            config,
            ingress_proof,
        ) {
            // Fully valid
            Ok(_) => {
                debug!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    "Ingress proof anchor is valid"
                );
                ProofCheckResult {
                    expired_or_invalid: false,
                }
            }
            Err(e) => {
                match e {
                    IngressProofError::InvalidAnchor(_block_hash)
                    | IngressProofError::UnknownAnchor(_block_hash) => {
                        warn!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            ingress_proof.anchor = ?ingress_proof.anchor,
                            "Ingress proof anchor has an invalid anchor",
                        );
                        // Prune, regenerate if not at capacity
                        ProofCheckResult {
                            expired_or_invalid: true,
                        }
                    }
                    IngressProofError::InvalidSignature => {
                        warn!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            ingress_proof.anchor = ?ingress_proof.anchor,
                            "Ingress proof anchor has an invalid signature and is going to be pruned",
                        );
                        // Fully regenerate
                        ProofCheckResult {
                            expired_or_invalid: true,
                        }
                    }
                    IngressProofError::UnstakedAddress => {
                        warn!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            ingress_proof.anchor = ?ingress_proof.anchor,
                            "Ingress proof has been created by an unstaked address and is going to be pruned",
                        );
                        // Should not happen; prune, our own address should not be unstaked unexpectedly
                        ProofCheckResult {
                            expired_or_invalid: true,
                        }
                    }
                    IngressProofError::DatabaseError(message) => {
                        // Don't do anything, we don't know the proof status
                        error!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            "Database error during ingress proof expiration validation: {}", message
                        );
                        ProofCheckResult {
                            expired_or_invalid: false,
                        }
                    }
                    IngressProofError::Overloaded => {
                        warn!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            "Ingress proof service overloaded during expiration validation"
                        );
                        ProofCheckResult {
                            expired_or_invalid: false,
                        }
                    }
                    IngressProofError::Other(reason_message) => {
                        error!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            "Unexpected error during ingress proof expiration validation: {}", reason_message
                        );
                        ProofCheckResult {
                            expired_or_invalid: false,
                        }
                    }
                }
            }
        }
    }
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

const MIGRATION_LAG_WARN_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct MigrationLagWarnState {
    last_emitted: std::time::Instant,
    last_observed_stalled: bool,
}

struct MigrationLagWarnLimiter {
    interval: Duration,
    last: std::sync::Mutex<Option<MigrationLagWarnState>>,
}

impl MigrationLagWarnLimiter {
    const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: std::sync::Mutex::new(None),
        }
    }

    /// Emits immediately on the first alert or when escalating from approaching
    /// to stalled, and otherwise at most once per `self.interval`.
    fn should_warn_at(&self, now: std::time::Instant, stalled: bool) -> bool {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let should_emit = match *last {
            None => true,
            Some(prev) => {
                (stalled && !prev.last_observed_stalled)
                    || now.saturating_duration_since(prev.last_emitted) >= self.interval
            }
        };
        let last_emitted = if should_emit {
            now
        } else {
            last.map_or(now, |prev| prev.last_emitted)
        };
        *last = Some(MigrationLagWarnState {
            last_emitted,
            last_observed_stalled: stalled,
        });
        should_emit
    }
}

static MIGRATION_LAG_WARN_LIMITER: MigrationLagWarnLimiter =
    MigrationLagWarnLimiter::new(MIGRATION_LAG_WARN_INTERVAL);

/// The latest migrated block, as the anchor of a new or reanchored proof.
///
/// Reads the block index first, then the canonical tip, so a tip move between
/// the two reads raises the signing floor. Records the observed migration lag
/// metric and emits a rate-limited `warn!` once lag crosses the early-warning
/// threshold.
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
    latest_migrated_anchor_with_limiter(
        block_tree_guard,
        block_index_guard,
        config,
        &MIGRATION_LAG_WARN_LIMITER,
        std::time::Instant::now(),
    )
}

fn latest_migrated_anchor_with_limiter(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    config: &Config,
    limiter: &MigrationLagWarnLimiter,
    now: std::time::Instant,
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
    let tip_height = block_tree_guard
        .latest_canonical_block_height()
        .ok_or_else(|| {
            IngressProofGenerationError::GenerationFailed(
                "block tree has no canonical tip; cannot check the ingress proof anchor"
                    .to_string(),
            )
        })?;
    observe_migration_lag(tip_height, anchor_height, config, limiter, now);
    let anchor = select_migrated_anchor(tip_height, anchor_height, anchor, config)?;
    Ok((anchor_height, anchor))
}

fn observe_migration_lag(
    tip_height: u64,
    anchor_height: u64,
    config: &Config,
    limiter: &MigrationLagWarnLimiter,
    now: std::time::Instant,
) {
    let lag = tip_height.saturating_sub(anchor_height);
    let min_anchor_height = min_signing_anchor_height(tip_height, config);
    let alert_lag_threshold = ingress_proof_migration_lag_alert_threshold(config);
    let stalled = anchor_height < min_anchor_height;
    let warning_state = if stalled {
        Some("stalled")
    } else if lag > alert_lag_threshold {
        Some("approaching")
    } else {
        None
    };
    crate::metrics::record_ingress_proof_migration_lag(lag, warning_state);
    if warning_state.is_some() && limiter.should_warn_at(now, stalled) {
        let stall_lag = signing_stall_lag(
            u64::from(config.consensus.mempool.ingress_proof_anchor_expiry_depth),
            u64::from(config.consensus.block_migration_depth),
        );
        if stalled {
            warn!(
                tip_height,
                anchor_height,
                lag,
                alert_lag_threshold,
                stall_lag,
                min_signing_anchor_height = min_anchor_height,
                stalled,
                "Block-migration lag has stalled local ingress-proof signing"
            );
        } else {
            warn!(
                tip_height,
                anchor_height,
                lag,
                alert_lag_threshold,
                stall_lag,
                min_signing_anchor_height = min_anchor_height,
                stalled,
                "Block-migration lag is approaching the local ingress-proof signing stall threshold"
            );
        }
    }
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

/// The tip can move after [`latest_migrated_anchor`] samples it. Refuse a
/// proof whose anchor is below the live tip's signing floor.
///
/// This takes the block-tree read lock. Call it outside a cache write.
/// Inside a write, check [`select_migrated_anchor`] against a tip height
/// read before that write opens.
pub(crate) fn reject_if_anchor_too_old_for_live_tip(
    block_tree_guard: &BlockTreeReadGuard,
    config: &Config,
    anchor_height: u64,
    anchor: H256,
) -> Result<(), IngressProofGenerationError> {
    let tip_height = block_tree_guard
        .latest_canonical_block_height()
        .ok_or_else(|| {
            IngressProofGenerationError::GenerationFailed(
                "block tree has no canonical tip; cannot check the ingress proof anchor"
                    .to_string(),
            )
        })?;
    select_migrated_anchor(tip_height, anchor_height, anchor, config).map(|_| ())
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

/// Maximum `tip_height - anchor_height` lag before signing stalls under `min_headroom`.
pub(crate) fn signing_stall_lag(expiry_depth: u64, min_headroom: u64) -> u64 {
    expiry_depth.saturating_sub(min_headroom)
}

/// Lag threshold strictly above which migration lag emits an early warning.
///
/// Computed from the remaining slack between normal `anchor_depth` and the
/// signing stall point (`expiry_depth - min_headroom`), clamped to
/// [`signing_stall_lag`] so `alert_lag_threshold <= stall_lag` holds even on
/// unvalidated test configs.
pub(crate) fn migration_lag_alert_threshold(
    expiry_depth: u64,
    anchor_depth: u64,
    min_headroom: u64,
) -> u64 {
    let stall_lag = signing_stall_lag(expiry_depth, min_headroom);
    let effective_ttl = expiry_depth.saturating_sub(anchor_depth);
    let stall_slack = effective_ttl.saturating_sub(min_headroom);
    anchor_depth.saturating_add(stall_slack / 2).min(stall_lag)
}

/// Early-warning lag threshold for current `block_index` anchoring.
pub(crate) fn ingress_proof_migration_lag_alert_threshold(config: &Config) -> u64 {
    let expiry_depth = u64::from(config.consensus.mempool.ingress_proof_anchor_expiry_depth);
    let migration_depth = u64::from(config.consensus.block_migration_depth);
    migration_lag_alert_threshold(expiry_depth, migration_depth, migration_depth)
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

/// The store committed this proof. A later tip can put the anchor below the
/// signing floor. Keep the proof.
/// The proof stays valid for a short time. The sweep re-anchors it after
/// migration passes the re-anchor margin. The sweep signs a fresh proof when
/// this proof expires. The sweep gossips the replacement.
pub(crate) fn reject_if_stored_anchor_misses_live_signing_floor(
    block_tree_guard: &BlockTreeReadGuard,
    config: &Config,
    anchor_height: u64,
    anchor: H256,
) -> Result<(), IngressProofGenerationError> {
    #[cfg(test)]
    invoke_post_store_signing_floor_hook();
    reject_if_anchor_too_old_for_live_tip(block_tree_guard, config, anchor_height, anchor)
}

/// Generates and stores an ingress proof once every leaf in the requested
/// range is present for the local signer.
/// Validates the generated proof's anchor against the canonical chain and gossips it if valid.
/// Returns the generated proof and its durable-store outcome on success.
/// The proof anchors to the latest migrated block.
pub fn generate_and_store_ingress_proof(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
    anchor_hint: Option<H256>,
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
        block_tree_guard,
        block_index_guard,
        db,
        config,
        tx_id,
        data_commitment,
        chunk_start,
        chunk_end,
        anchor_hint,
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

/// Generates a proof from a leaf sequence already verified by the readiness
/// check while holding the range's generation lease. This keeps the hot ingress
/// path to one ordered leaf walk.
pub(crate) fn generate_and_store_ingress_proof_from_chunk_roots<S>(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
    anchor_hint: Option<H256>,
    copied_root: Option<irys_types::IngressRoot>,
    chunk_roots: Vec<H256>,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_lease: IngressProofGenerationLease,
    after_fold: impl FnOnce(),
    signing_snapshot: impl FnOnce() -> Result<(u64, S), IngressProofGenerationError>,
    store_check: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &S,
    ) -> eyre::Result<()>,
) -> Result<(IngressProof, StoreOutcome), IngressProofGenerationError> {
    let generation_state = generation_lease.generation_state().clone();
    let _generation_lease = generation_lease;
    let signer: IrysSigner = config.irys_signer();

    // Only staked nodes should generate ingress proofs
    let epoch_snapshot = block_tree_guard.read().canonical_epoch_snapshot();
    if !epoch_snapshot.is_staked(signer.address()) {
        return Err(IngressProofGenerationError::NodeNotStaked);
    }

    let chain_id = config.consensus.chain_id;

    let anchor_expiry_depth = u64::from(config.consensus.mempool.ingress_proof_anchor_expiry_depth);

    let (proof, store_outcome) = super::chunks::generate_ingress_proof_with_store_check(
        block_tree_guard,
        block_index_guard,
        db.clone(),
        config,
        &generation_state,
        tx_id,
        data_commitment,
        chunk_roots,
        copied_root,
        chunk_start,
        chunk_end,
        signer,
        chain_id,
        anchor_hint,
        anchor_expiry_depth,
        |stored_anchor| {
            crate::anchor_validation::get_anchor_height(block_tree_guard, db, stored_anchor, true)
        },
        after_fold,
        || signing_snapshot().map_err(eyre::Report::new),
        store_check,
    )
    .map_err(
        |error| match error.downcast::<IngressProofGenerationError>() {
            Ok(error) => error,
            Err(error) => IngressProofGenerationError::GenerationFailed(error.to_string()),
        },
    )?;

    if matches!(store_outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
        gossip_ingress_proof(gossip_sender, &proof, block_tree_guard, db, config);
    }
    Ok((proof, store_outcome))
}

pub(crate) fn reanchor_and_store_held_ingress_proof(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    storage_modules: &StorageModulesReadGuard,
    proof: &IngressProof,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_state: &IngressProofGenerationState,
) -> Result<Option<(IngressProof, StoreOutcome)>, IngressProofGenerationError> {
    let signer = config.irys_signer();
    let geometry = config.data_tree_geometry();
    let data_commitment = proof
        .data_commitment(&geometry)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    let _lease = generation_state
        .try_acquire(
            proof.tx_id,
            data_commitment,
            proof.chunk_start,
            proof.chunk_end,
        )
        .ok_or(IngressProofGenerationError::AlreadyGenerating)?;
    let (_, _, _tip_hash, latest_height) = super::chunks::revalidate_upload_range(
        block_tree_guard,
        db,
        config,
        storage_modules,
        proof.tx_id,
        data_commitment,
        proof.data_root,
        proof.data_size,
        proof.chunk_start,
        proof.chunk_end,
    )?;
    let (anchor_height, anchor) =
        latest_migrated_anchor(block_tree_guard, block_index_guard, config)?;
    let expiry = u64::from(config.consensus.mempool.ingress_proof_anchor_expiry_depth);
    let tip_height = latest_height.max(
        block_tree_guard
            .latest_canonical_block_height()
            .unwrap_or(latest_height),
    );
    let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
        tip_height.saturating_add(1),
        config,
    );
    let margin = expiry / 2;
    let own = db
        .view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_tx_signer(tx, proof.tx_id, signer.address())
        })
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    let (_, anchor_heights) = super::chunks::precompute_ingress_proof_anchor_heights(
        db,
        proof.tx_id,
        signer.address(),
        anchor,
        Some(anchor_height),
        |stored_anchor| {
            crate::anchor_validation::get_anchor_height(block_tree_guard, db, stored_anchor, true)
        },
    )
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    for compact in own {
        if compact.proof.chunk_start <= proof.chunk_start
            && compact.proof.chunk_end >= proof.chunk_end
        {
            let height = anchor_heights.get(&compact.proof.anchor).copied().flatten();
            // A proof must cover the range and remain usable by the next block.
            if height.is_some_and(|height| {
                height >= minimum && anchor_height <= height.saturating_add(margin)
            }) {
                return Ok(None);
            }
        }
    }

    let mut refreshed = proof.clone();
    refreshed.anchor = anchor;
    signer
        .sign_ingress_proof(&mut refreshed)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    let store_tip_height = std::cell::Cell::new(None);
    let outcome = super::chunks::store_ingress_proof_with_pre_write(
        db,
        refreshed.tx_id,
        signer.address(),
        refreshed.anchor,
        Some(anchor_height),
        |stored_anchor| {
            crate::anchor_validation::get_anchor_height(block_tree_guard, db, stored_anchor, true)
        },
        || {
            // Sample the tip before the cache write. The check below is arithmetic.
            #[cfg(test)]
            invoke_store_tip_sample_hook();
            store_tip_height.set(Some(live_tip_height(block_tree_guard)?));
            Ok(())
        },
        |tx, anchor_heights| {
            let sampled_tip = store_tip_height
                .get()
                .expect("signing tip is sampled before the cache write");
            select_migrated_anchor(sampled_tip, anchor_height, refreshed.anchor, config)
                .map_err(eyre::Report::new)?;
            let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
                sampled_tip.max(tip_height).saturating_add(1),
                config,
            );
            irys_database::store_ingress_proof_checked(
                tx,
                &refreshed,
                &signer,
                &geometry,
                Some(anchor_height),
                minimum,
                margin,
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
    if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
        reject_if_stored_anchor_misses_live_signing_floor(
            block_tree_guard,
            config,
            anchor_height,
            refreshed.anchor,
        )?;
        gossip_ingress_proof(gossip_sender, &refreshed, block_tree_guard, db, config);
    }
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
pub fn load_complete_ingress_chunk_roots(
    db: &DatabaseProvider,
    data_commitment: DataCommitment,
    address: irys_types::IrysAddress,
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
                irys_types::ConsensusConfig::testing().chain_id,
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
                irys_types::ConsensusConfig::testing().chain_id,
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
                irys_types::ConsensusConfig::testing().chain_id,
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
                    irys_types::ConsensusConfig::testing().chain_id,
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
                .process_pending_ingress_proofs_for(side_chain_block.block_hash, Some(proof_id))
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
}

#[cfg(test)]
mod migrated_anchor_tests {
    use super::*;
    use irys_types::{ConsensusConfig, ConsensusOptions, NodeConfig};
    use proptest::prelude::*;
    use rstest::rstest;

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

    #[rstest]
    #[case::mainnet(200, 6, 6, 100, 194)]
    #[case::tight_valid_m6(13, 6, 6, 6, 7)]
    #[case::tight_valid_m2(5, 2, 2, 2, 3)]
    #[case::tight_valid_m1(3, 1, 1, 1, 2)]
    #[case::general_deeper_anchor(17, 10, 6, 10, 11)]
    #[case::general_lower_bound(4, 2, 1, 2, 3)]
    #[case::unvalidated_test_fixture(8, 6, 6, 2, 2)]
    fn migration_lag_alert_threshold_never_exceeds_stall_lag(
        #[case] expiry_depth: u64,
        #[case] anchor_depth: u64,
        #[case] min_headroom: u64,
        #[case] expected_alert: u64,
        #[case] expected_stall: u64,
    ) {
        let stall = signing_stall_lag(expiry_depth, min_headroom);
        let alert = migration_lag_alert_threshold(expiry_depth, anchor_depth, min_headroom);
        assert_eq!(stall, expected_stall);
        assert_eq!(alert, expected_alert);
        assert!(
            alert <= stall,
            "alert threshold {alert} must be <= stall lag {stall}"
        );
    }

    #[test]
    fn config_alert_threshold_matches_mainnet_testnet_and_tight_valid_configs() {
        for consensus in [
            ConsensusConfig::mainnet(),
            ConsensusConfig::testnet(),
            {
                let mut tight = ConsensusConfig::testing();
                tight.block_migration_depth = 6;
                tight.mempool.ingress_proof_anchor_expiry_depth = 13;
                tight
            },
            {
                let mut tight_min = ConsensusConfig::testing();
                tight_min.block_migration_depth = 1;
                tight_min.mempool.ingress_proof_anchor_expiry_depth = 3;
                tight_min
            },
        ] {
            let expiry = u64::from(consensus.mempool.ingress_proof_anchor_expiry_depth);
            let migration = u64::from(consensus.block_migration_depth);
            let mut node_config = NodeConfig::testing();
            node_config.consensus = ConsensusOptions::Custom(consensus);
            let config = Config::new_with_random_peer_id(node_config);
            let alert = ingress_proof_migration_lag_alert_threshold(&config);
            let stall = signing_stall_lag(expiry, migration);
            assert_eq!(
                alert,
                migration_lag_alert_threshold(expiry, migration, migration)
            );
            assert!(
                alert < stall,
                "valid config (E={expiry}, m={migration}) must alert strictly before stall ({alert} < {stall})"
            );
        }
    }

    proptest! {
        #[test]
        fn migration_lag_alert_threshold_is_bounded_by_stall_lag(
            expiry_depth in 0_u64..10_000,
            anchor_depth in 0_u64..10_000,
            min_headroom in 0_u64..10_000,
        ) {
            let stall = signing_stall_lag(expiry_depth, min_headroom);
            let alert = migration_lag_alert_threshold(expiry_depth, anchor_depth, min_headroom);
            prop_assert!(alert <= stall);
            if expiry_depth > anchor_depth.saturating_add(min_headroom) {
                prop_assert!(alert >= anchor_depth);
                prop_assert!(alert < stall);
            }
        }
    }

    #[test]
    fn migration_lag_warn_limiter_rate_limits_and_escalates_on_stall() {
        let limiter = MigrationLagWarnLimiter::new(Duration::from_secs(30));
        let t0 = std::time::Instant::now();

        assert!(limiter.should_warn_at(t0, false));
        assert!(!limiter.should_warn_at(t0 + Duration::from_secs(10), false));
        assert!(
            limiter.should_warn_at(t0 + Duration::from_secs(15), true),
            "escalating from approaching to stalled must warn immediately"
        );
        assert!(!limiter.should_warn_at(t0 + Duration::from_secs(20), true));
        assert!(!limiter.should_warn_at(t0 + Duration::from_secs(44), true));
        assert!(limiter.should_warn_at(t0 + Duration::from_secs(45), true));

        // Dropping back to approaching during the cooldown is suppressed, yet
        // must update observed state so a later re-escalation to stalled warns
        // immediately without resetting the periodic emission timestamp.
        assert!(!limiter.should_warn_at(t0 + Duration::from_secs(55), false));
        assert!(
            limiter.should_warn_at(t0 + Duration::from_secs(60), true),
            "re-escalating after a suppressed approaching observation must warn immediately"
        );
        assert!(!limiter.should_warn_at(t0 + Duration::from_secs(70), false));
        assert!(!limiter.should_warn_at(t0 + Duration::from_secs(89), false));
        assert!(limiter.should_warn_at(t0 + Duration::from_secs(90), false));
    }

    #[tracing_test::traced_test]
    #[test]
    fn latest_migrated_anchor_silent_below_threshold_and_warns_approaching_then_stalled() {
        use irys_database::DatabaseProviderTestExt as _;
        use irys_domain::{
            BlockIndex, BlockState, BlockTree, ChainState, CommitmentSnapshot, EpochSnapshot,
            dummy_ema_snapshot,
        };
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
        use irys_types::{BlockBody, BlockIndexItem, SealedBlock, U256};

        let temp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("migration-lag-warn")
            .build();
        let db = DatabaseProvider::for_testing(temp.path(), &temp.path().join("cache"))
            .expect("open test database");
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = temp.path().to_path_buf();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 4;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 20;
        }
        let config = Config::new_with_random_peer_id(node_config);

        let mut genesis = new_mock_signed_header();
        genesis.height = 0;
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let genesis_hash = genesis.block_hash;

        let block_index = BlockIndex::new_for_testing(db);
        block_index
            .push_item(
                &BlockIndexItem {
                    block_hash: genesis_hash,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                0,
            )
            .expect("index genesis");
        let block_index_guard = BlockIndexReadGuard::new(block_index);
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(block_tree)));

        let push_blocks = |count: u64| {
            let mut tree = block_tree_guard.write();
            for _ in 0..count {
                let parent = tree.get_latest_canonical_entry().header().clone();
                let mut child = new_mock_signed_header();
                child.height = parent.height + 1;
                child.previous_block_hash = parent.block_hash;
                child.cumulative_diff = parent.cumulative_diff + U256::from(1);
                child.test_sign();
                let sealed = Arc::new(
                    SealedBlock::new(
                        child.clone(),
                        BlockBody {
                            block_hash: child.block_hash,
                            ..Default::default()
                        },
                    )
                    .expect("seal block"),
                );
                tree.add_common(
                    child.block_hash,
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::new(EpochSnapshot::default()),
                    dummy_ema_snapshot(),
                    ChainState::Validated(BlockState::ValidBlock),
                )
                .expect("add child");
                tree.mark_tip(&child.block_hash).expect("mark tip");
            }
        };

        let limiter = MigrationLagWarnLimiter::new(Duration::from_secs(30));
        let t0 = std::time::Instant::now();
        let metrics = crate::metrics::capture_test_metrics();

        // E = 20, m = 4 -> alert_lag_threshold = 10, stall_lag = 16.
        push_blocks(10);
        let at_threshold = latest_migrated_anchor_with_limiter(
            &block_tree_guard,
            &block_index_guard,
            &config,
            &limiter,
            t0,
        )
        .expect("lag equal to alert threshold still succeeds");
        assert_eq!(at_threshold, (0, genesis_hash));
        assert!(!logs_contain("WARN"));
        assert_eq!(metrics.migration_lag_warning_count("approaching"), 0);
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 0);

        push_blocks(1);
        let approaching = latest_migrated_anchor_with_limiter(
            &block_tree_guard,
            &block_index_guard,
            &config,
            &limiter,
            t0,
        )
        .expect("approaching lag still signs");
        assert_eq!(approaching, (0, genesis_hash));
        assert!(logs_contain("WARN"));
        assert!(logs_contain("approaching"));
        assert_eq!(metrics.migration_lag_warning_count("approaching"), 1);
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 0);

        // Second approaching call inside the 30 s window records the metric without stalling.
        let approaching_repeat = latest_migrated_anchor_with_limiter(
            &block_tree_guard,
            &block_index_guard,
            &config,
            &limiter,
            t0 + Duration::from_secs(1),
        )
        .expect("approaching lag still signs");
        assert_eq!(approaching_repeat, (0, genesis_hash));
        assert_eq!(metrics.migration_lag_warning_count("approaching"), 2);

        // Tip 17 -> min_signing = (17 + 4) - 20 = 1 > 0 -> stalled.
        push_blocks(6);
        let stalled = latest_migrated_anchor_with_limiter(
            &block_tree_guard,
            &block_index_guard,
            &config,
            &limiter,
            t0 + Duration::from_secs(2),
        )
        .expect_err("lag past stall threshold refuses signing");
        assert!(matches!(
            stalled,
            IngressProofGenerationError::MigratedAnchorTooOld {
                anchor_height: 0,
                min_anchor_height: 1,
            }
        ));
        assert!(logs_contain("stalled"));
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 1);
    }
}
