use super::ChunkIngressServiceInner;
use crate::anchor_validation::get_anchor_height;
use crate::tx_selector::helpers::min_ingress_proof_anchor_height;
use irys_database::DatabaseProvider;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::data_size_to_chunk_count;
use irys_database::tables::CompactCachedIngressProof;
use irys_database::{
    cached_data_root_by_data_root, complete_ingress_leaves, delete_ingress_proof_if_unchanged,
    ingress_leaf_count_complete, ingress_proof_by_data_root_address, store_ingress_proof,
    store_ingress_proof_checked,
};
use irys_domain::{BlockIndexReadGuard, BlockTreeReadGuard};
use irys_types::ingress::CachedIngressProof;
use irys_types::irys::IrysSigner;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    BlockHash, Config, DataRoot, H256, IngressMerkleLeaf, IngressProof, SendTraced as _, Traced,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Shared, process-local exclusion so one task generates a data root's proof.
///
/// Cache eviction does not take this lock.
#[derive(Clone, Debug, Default)]
pub struct IngressProofGenerationState {
    inner: Arc<RwLock<IngressProofGenerationStateInner>>,
}

#[derive(Debug, Default)]
struct IngressProofGenerationStateInner {
    active: HashSet<DataRoot>,
    retry_attempts: HashMap<DataRoot, u8>,
    index_lag_attempts: HashMap<DataRoot, u8>,
    retry_scheduled: HashSet<DataRoot>,
    /// Proof IDs left in `IngressProofs` when a post-store rollback failed.
    /// Retries must replace a matching stored row rather than clearing retries.
    stale_proofs: HashMap<DataRoot, H256>,
}

impl IngressProofGenerationState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn try_acquire(&self, data_root: DataRoot) -> Option<IngressProofGenerationLease> {
        let inserted = self
            .inner
            .write()
            .expect("proof generation state lock poisoned")
            .active
            .insert(data_root);
        inserted.then(|| IngressProofGenerationLease {
            state: self.clone(),
            data_root,
        })
    }

    #[cfg(test)]
    pub(crate) fn is_generating(&self, data_root: DataRoot) -> bool {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
            .active
            .contains(&data_root)
    }

    /// Reserves one bounded, monotonic retry for a failed generation attempt.
    /// Concurrent failures coalesce, and persistent failures stop after the
    /// capped sequence instead of creating an unbounded retry loop.
    pub(crate) fn reserve_retry(&self, data_root: DataRoot) -> Option<Duration> {
        const MAX_RETRIES: u8 = 6;
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        if inner.retry_scheduled.contains(&data_root) {
            return None;
        }
        let attempt = *inner.retry_attempts.get(&data_root).unwrap_or(&0);
        if attempt >= MAX_RETRIES {
            return None;
        }
        inner.retry_attempts.insert(data_root, attempt + 1);
        inner.retry_scheduled.insert(data_root);
        Some(Duration::from_secs(1_u64 << attempt))
    }

    /// Reserves a coalesced retry that does not count toward [`Self::reserve_retry`]'s
    /// cap. The migrated anchor is below the signing floor until the index
    /// catches the tip; a later attempt succeeds, so generation must not stop
    /// after six failures.
    pub(crate) fn reserve_retry_while_index_lags(&self, data_root: DataRoot) -> Option<Duration> {
        const MAX_SHIFT: u32 = 5;
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        if inner.retry_scheduled.contains(&data_root) {
            return None;
        }
        let attempt = *inner.index_lag_attempts.get(&data_root).unwrap_or(&0);
        inner
            .index_lag_attempts
            .insert(data_root, attempt.saturating_add(1));
        inner.retry_scheduled.insert(data_root);
        let shift = u32::from(attempt).min(MAX_SHIFT);
        Some(Duration::from_secs(1_u64 << shift))
    }

    pub(crate) fn mark_retry_dispatched(&self, data_root: DataRoot) {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .retry_scheduled
            .remove(&data_root);
    }

    pub(crate) fn clear_retries(&self, data_root: DataRoot) {
        let mut inner = self
            .inner
            .write()
            .expect("proof generation state lock poisoned");
        inner.retry_attempts.remove(&data_root);
        inner.index_lag_attempts.remove(&data_root);
        inner.retry_scheduled.remove(&data_root);
        inner.stale_proofs.remove(&data_root);
    }

    pub(crate) fn mark_stale_proof(&self, data_root: DataRoot, proof_id: H256) {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .stale_proofs
            .insert(data_root, proof_id);
    }

    pub(crate) fn clear_stale_proof(&self, data_root: DataRoot) {
        self.inner
            .write()
            .expect("proof generation state lock poisoned")
            .stale_proofs
            .remove(&data_root);
    }

    pub(crate) fn is_stale_proof(&self, data_root: DataRoot, proof_id: H256) -> bool {
        self.inner
            .read()
            .expect("proof generation state lock poisoned")
            .stale_proofs
            .get(&data_root)
            .is_some_and(|stale_id| *stale_id == proof_id)
    }
}

pub struct IngressProofGenerationLease {
    state: IngressProofGenerationState,
    data_root: DataRoot,
}

impl Drop for IngressProofGenerationLease {
    fn drop(&mut self) {
        self.state
            .inner
            .write()
            .expect("proof generation state lock poisoned")
            .active
            .remove(&self.data_root);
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
    /// Proof generation is already in progress for this data root.
    #[error("Proof generation already in progress")]
    AlreadyGenerating,
    /// Invalid data size for the transaction.
    #[error("Invalid data size: {0}")]
    InvalidDataSize(String),
    /// The data root was removed before proof generation could begin.
    #[error("Cached data root is no longer available")]
    DataRootUnavailable,
    /// Validated compact leaves have not arrived for every expected position.
    #[error("Compact ingress leaves are incomplete")]
    IncompleteLeaves,
    /// Failed to generate the proof.
    #[error("Proof generation failed: {0}")]
    GenerationFailed(String),
    /// The latest migrated block is below the signing floor because the block
    /// index lags the canonical tip. The migration that follows a tip move
    /// clears it, so a retry succeeds.
    #[error(
        "latest migrated block at height {anchor_height} is below the ingress proof signing floor {min_anchor_height}: migration lags the canonical tip"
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
        )
    }

    /// True when generation should keep retrying until the block index
    /// advances far enough for [`latest_migrated_anchor`] to succeed.
    pub fn should_retry_until_index_catches_up(&self) -> bool {
        matches!(self, Self::MigratedAnchorTooOld { .. })
    }
}

/// Keep the stored proof when it is canonical and the incoming proof is not.
/// A canonical repair must not yield to a delayed fork proof; the reverse
/// replacement is still allowed.
fn keep_canonical_ingress_proof(existing_canonical: bool, incoming_canonical: bool) -> bool {
    existing_canonical && !incoming_canonical
}

fn anchor_is_canonical(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    anchor: H256,
) -> Result<bool, IngressProofError> {
    Ok(get_anchor_height(block_tree, db, anchor, true)
        .map_err(|error| IngressProofError::DatabaseError(error.to_string()))?
        .is_some())
}

impl ChunkIngressServiceInner {
    #[tracing::instrument(level = "trace", skip_all, fields(data_root = %ingress_proof.data_root))]
    pub(crate) fn handle_ingest_ingress_proof(
        &self,
        ingress_proof: IngressProof,
    ) -> Result<(), IngressProofError> {
        // A foreign signed payload is invalid independently of whether its signature recovers.
        if ingress_proof.chain_id != self.config.consensus.chain_id {
            return Err(IngressProofError::InvalidSignature);
        }

        // Validate the proofs signature and basic details
        let address = ingress_proof
            .pre_validate(&ingress_proof.data_root)
            .map_err(|_| IngressProofError::InvalidSignature)?;

        // Reject proofs from addresses not staked or pending stake (spam protection)
        let block_tree = self.block_tree_read_guard.read();
        let epoch_snapshot = block_tree.canonical_epoch_snapshot();
        let commitment_snapshot = block_tree.canonical_commitment_snapshot();
        drop(block_tree);

        if !epoch_snapshot.is_staked(address) && !commitment_snapshot.is_staked(address) {
            return Err(IngressProofError::UnstakedAddress);
        }

        // Validate the anchor. An unknown block is a receiver-behind race:
        // park the proof and ack so gossip does not treat the sender as
        // InvalidData. Too-old anchors are still a hard reject.
        match self.validate_ingress_proof_anchor(&ingress_proof) {
            Ok(()) => {}
            Err(IngressProofError::UnknownAnchor(anchor)) => {
                debug!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    ingress_proof.anchor = ?anchor,
                    "parking ingress proof until its anchor block is known"
                );
                let queued = self
                    .pending_ingress_proofs
                    .lock()
                    .expect("pending ingress proofs lock poisoned")
                    .put(ingress_proof);
                if queued {
                    return Ok(());
                }
                return Err(IngressProofError::Overloaded);
            }
            Err(error) => return Err(error),
        }

        if self.should_keep_existing_ingress_proof(&ingress_proof, address)? {
            debug!(
                ingress_proof.data_root = ?ingress_proof.data_root,
                "keeping existing canonical ingress proof; delayed fork proof is not stored"
            );
            return Ok(());
        }

        self.irys_db
            .update_cache_eyre(|rw_tx| {
                irys_database::store_external_ingress_proof_checked(rw_tx, &ingress_proof, address)
            })
            .map_err(|e| {
                tracing::error!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    "Failed to store ingress proof data root: {:?}",
                    e
                );
                IngressProofError::DatabaseError(e.to_string())
            })?;

        let gossip_sender = &self.service_senders.gossip_broadcast;
        let data_root = ingress_proof.data_root;
        let gossip_broadcast_message = GossipBroadcastMessageV2::from(ingress_proof);

        if let Err(error) = gossip_sender.send_traced(gossip_broadcast_message) {
            tracing::error!(
                "Failed to send gossip data for ingress proof data_root {:?}: {:?}",
                data_root,
                error
            );
        }

        Ok(())
    }

    /// True when this node already holds a canonical proof for the same root
    /// and signer, and `incoming` is not canonical. A delayed fork proof must
    /// not replace a repair; a canonical proof still replaces a fork proof.
    /// Canonical membership is the predicate, not anchor height: a migrated
    /// repair can sit below the original fork block.
    fn should_keep_existing_ingress_proof(
        &self,
        incoming: &IngressProof,
        address: irys_types::IrysAddress,
    ) -> Result<bool, IngressProofError> {
        let existing = self
            .irys_db
            .view_cache_eyre(|tx| {
                ingress_proof_by_data_root_address(tx, incoming.data_root, address)
            })
            .map_err(|error| IngressProofError::DatabaseError(error.to_string()))?;
        let Some(existing) = existing else {
            return Ok(false);
        };
        let existing_canonical = anchor_is_canonical(
            &self.block_tree_read_guard,
            &self.irys_db,
            existing.proof.anchor,
        )?;
        let incoming_canonical =
            anchor_is_canonical(&self.block_tree_read_guard, &self.irys_db, incoming.anchor)?;
        Ok(keep_canonical_ingress_proof(
            existing_canonical,
            incoming_canonical,
        ))
    }

    /// Re-ingest proofs parked for `anchor` now that that block is in the tree.
    pub(crate) fn process_pending_ingress_proofs(&self, anchor: irys_types::BlockHash) {
        let pending = self
            .pending_ingress_proofs
            .lock()
            .expect("pending ingress proofs lock poisoned")
            .take_for_anchor(anchor);
        for proof in pending {
            if let Err(error) = self.handle_ingest_ingress_proof(proof) {
                warn!(
                    proof.anchor = ?anchor,
                    "Failed to ingest parked ingress proof after its anchor became known: {error:?}"
                );
            }
        }
    }

    pub(crate) fn validate_ingress_proof_anchor(
        &self,
        ingress_proof: &IngressProof,
    ) -> Result<(), IngressProofError> {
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
    ) -> Result<(), IngressProofError> {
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
            Ok(())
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
            Ok(()) => {
                debug!(
                    ingress_proof.data_root = ?ingress_proof.data_root,
                    "Ingress proof anchor is valid"
                );
                ProofCheckResult {
                    expired_or_invalid: false,
                    regeneration_action: RegenAction::DoNotRegenerate,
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
                            regeneration_action: RegenAction::Reanchor,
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
                            regeneration_action: RegenAction::Regenerate,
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
                            regeneration_action: RegenAction::DoNotRegenerate,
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
                            regeneration_action: RegenAction::DoNotRegenerate,
                        }
                    }
                    IngressProofError::Overloaded => {
                        warn!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            "Ingress proof service overloaded during expiration validation"
                        );
                        ProofCheckResult {
                            expired_or_invalid: false,
                            regeneration_action: RegenAction::DoNotRegenerate,
                        }
                    }
                    IngressProofError::Other(reason_message) => {
                        error!(
                            ingress_proof.data_root = ?ingress_proof.data_root,
                            "Unexpected error during ingress proof expiration validation: {}", reason_message
                        );
                        ProofCheckResult {
                            expired_or_invalid: false,
                            regeneration_action: RegenAction::DoNotRegenerate,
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
    /// Whether the proof should be reanchored after pruning if possible
    pub regeneration_action: RegenAction,
}

#[derive(Copy, Clone, Debug)]
pub enum RegenAction {
    /// The proof has expired. Update the anchor to the latest migrated block
    /// and re-sign the proof.
    Reanchor,
    /// The proof is invalid (e.g., bad signature) - the proof should be fully regenerated.
    Regenerate,
    /// The proof should not be regenerated.
    DoNotRegenerate,
}

impl ProofCheckResult {
    pub fn is_expired(&self) -> bool {
        self.expired_or_invalid
    }
}

/// Generates and stores an ingress proof once every expected validated compact
/// leaf is present for the local signer.
/// It anchors to the latest migrated block, which a tip reorg cannot orphan;
/// only a reorg that forks below the block index tip can, after a restart or
/// in partition recovery. While migration lags the tip too far for that block
/// to stay in the anchor window, it returns
/// [`IngressProofGenerationError::MigratedAnchorTooOld`].
/// Validates the generated proof's anchor against the canonical chain and gossips it if valid.
/// Returns the generated proof on success.
pub fn generate_and_store_ingress_proof(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    data_root: DataRoot,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_state: &IngressProofGenerationState,
) -> Result<IngressProof, IngressProofGenerationError> {
    // Resolve readiness before taking the exclusion lease. A caller holding
    // the lease with an incomplete snapshot could otherwise race the final
    // leaf writer, causing that writer to drop its only generation wake-up.
    let leaves = load_complete_ingress_leaves(
        db,
        data_root,
        config.irys_signer().address(),
        config.consensus.chunk_size,
    )?;
    let generation_lease = generation_state
        .try_acquire(data_root)
        .ok_or(IngressProofGenerationError::AlreadyGenerating)?;
    generate_and_store_ingress_proof_from_leaves(
        block_tree_guard,
        block_index_guard,
        db,
        config,
        data_root,
        leaves,
        gossip_sender,
        generation_lease,
    )
}

struct GenerationEnv<'a> {
    block_tree_guard: &'a BlockTreeReadGuard,
    block_index_guard: &'a BlockIndexReadGuard,
    db: &'a DatabaseProvider,
    config: &'a Config,
    gossip_sender: &'a tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
}

struct LocalProofWrite<'a> {
    signer: &'a IrysSigner,
    proof: &'a IngressProof,
    anchor_height: u64,
    previous_proof: Option<&'a IngressProof>,
    generation_state: &'a IngressProofGenerationState,
}

/// Generates a proof from a leaf sequence already verified by the readiness
/// check while holding the root's generation lease. This keeps the hot ingress
/// path to one ordered leaf walk.
/// It anchors to the latest migrated block, which a tip reorg cannot orphan;
/// only a reorg that forks below the block index tip can, after a restart or
/// in partition recovery. While migration lags the tip too far for that block
/// to stay in the anchor window, it returns
/// [`IngressProofGenerationError::MigratedAnchorTooOld`].
pub(crate) fn generate_and_store_ingress_proof_from_leaves(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    data_root: DataRoot,
    leaves: Vec<IngressMerkleLeaf>,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_lease: IngressProofGenerationLease,
) -> Result<IngressProof, IngressProofGenerationError> {
    generate_and_store_with_hook(
        &GenerationEnv {
            block_tree_guard,
            block_index_guard,
            db,
            config,
            gossip_sender,
        },
        data_root,
        leaves,
        generation_lease,
        || {},
    )
}

fn generate_and_store_with_hook(
    env: &GenerationEnv<'_>,
    data_root: DataRoot,
    leaves: Vec<IngressMerkleLeaf>,
    generation_lease: IngressProofGenerationLease,
    after_store: impl FnOnce(),
) -> Result<IngressProof, IngressProofGenerationError> {
    generate_and_store_with_hooks(
        env,
        data_root,
        leaves,
        generation_lease,
        after_store,
        rollback_stale_local_proof,
    )
}

fn generate_and_store_with_hooks(
    env: &GenerationEnv<'_>,
    data_root: DataRoot,
    leaves: Vec<IngressMerkleLeaf>,
    generation_lease: IngressProofGenerationLease,
    after_store: impl FnOnce(),
    rollback: impl FnOnce(
        &DatabaseProvider,
        &IngressProof,
        Option<&IngressProof>,
        &IrysSigner,
    ) -> eyre::Result<()>,
) -> Result<IngressProof, IngressProofGenerationError> {
    let signer: IrysSigner = env.config.irys_signer();

    // Only staked nodes should generate ingress proofs
    let epoch_snapshot = env.block_tree_guard.read().canonical_epoch_snapshot();
    if !epoch_snapshot.is_staked(signer.address()) {
        return Err(IngressProofGenerationError::NodeNotStaked);
    }

    let chain_id = env.config.consensus.chain_id;

    let (anchor_height, anchor) =
        latest_migrated_anchor(env.block_tree_guard, env.block_index_guard, env.config)?;

    let proof = irys_types::ingress::generate_ingress_proof_from_leaves(
        &signer, data_root, leaves, chain_id, anchor,
    )
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;

    store_and_gossip_fresh_proof(
        env,
        LocalProofWrite {
            signer: &signer,
            proof: &proof,
            anchor_height,
            previous_proof: None,
            generation_state: &generation_lease.state,
        },
        after_store,
        rollback,
    )?;

    info!(
        "generated ingress proof {} for data root {}",
        &proof.proof, &data_root
    );
    Ok(proof)
}

/// Reanchors a proof to the latest migrated block, which a tip reorg cannot
/// orphan; only a reorg that forks below the block index tip can, after a
/// restart or in partition recovery. While migration lags the tip too far for
/// that block to stay in the anchor window, it returns
/// [`IngressProofGenerationError::MigratedAnchorTooOld`].
pub fn reanchor_and_store_ingress_proof(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    signer: &IrysSigner,
    proof: &IngressProof,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    generation_state: &IngressProofGenerationState,
) -> Result<IngressProof, IngressProofGenerationError> {
    reanchor_and_store_with_hook(
        &GenerationEnv {
            block_tree_guard,
            block_index_guard,
            db,
            config,
            gossip_sender,
        },
        signer,
        proof,
        generation_state,
        || {},
    )
}

fn reanchor_and_store_with_hook(
    env: &GenerationEnv<'_>,
    signer: &IrysSigner,
    proof: &IngressProof,
    generation_state: &IngressProofGenerationState,
    after_store: impl FnOnce(),
) -> Result<IngressProof, IngressProofGenerationError> {
    // Only staked nodes should reanchor ingress proofs
    let epoch_snapshot = env.block_tree_guard.read().canonical_epoch_snapshot();
    if !epoch_snapshot.is_staked(signer.address()) {
        return Err(IngressProofGenerationError::NodeNotStaked);
    }

    // The proof root does not change on a reanchor, so the leaves are not
    // rebuilt; a count confirms they are all still here.
    require_complete_ingress_leaf_count(
        env.db,
        proof.data_root,
        signer.address(),
        env.config.consensus.chunk_size,
    )?;

    let _generation_lease = generation_state
        .try_acquire(proof.data_root)
        .ok_or(IngressProofGenerationError::AlreadyGenerating)?;

    let (anchor_height, latest_anchor) =
        latest_migrated_anchor(env.block_tree_guard, env.block_index_guard, env.config)?;

    let mut reanchored = proof.clone();
    // Re-anchor and re-sign
    reanchored.anchor = latest_anchor;
    signer
        .sign_ingress_proof(&mut reanchored)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;

    store_and_gossip_fresh_proof(
        env,
        LocalProofWrite {
            signer,
            proof: &reanchored,
            anchor_height,
            previous_proof: Some(proof),
            generation_state,
        },
        after_store,
        rollback_stale_local_proof,
    )?;

    Ok(reanchored)
}

/// Persists a locally signed proof and broadcasts it only if its anchor still
/// meets the live tip's signing floor both before and after the write.
///
/// Checking again after `store_ingress_proof` closes the race where the tip
/// advances between the pre-store check and broadcast without holding the block
/// tree lock across MDBX writes. When the post-store check fails, the written
/// row is rolled back (or restored to the prior proof on reanchor) if unchanged
/// so retries continue and no stale local proof blocks re-generation. If the
/// rollback transaction itself fails, the proof ID is recorded as stale in
/// `generation_state` so retries still replace it instead of clearing retries.
fn store_and_gossip_fresh_proof(
    env: &GenerationEnv<'_>,
    write: LocalProofWrite<'_>,
    after_store: impl FnOnce(),
    rollback: impl FnOnce(
        &DatabaseProvider,
        &IngressProof,
        Option<&IngressProof>,
        &IrysSigner,
    ) -> eyre::Result<()>,
) -> Result<(), IngressProofGenerationError> {
    reject_if_anchor_too_old_for_live_tip(
        env.block_tree_guard,
        env.config,
        write.anchor_height,
        write.proof.anchor,
    )?;

    store_ingress_proof(env.db, write.proof, write.signer)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;

    after_store();

    if let Err(error) = reject_if_anchor_too_old_for_live_tip(
        env.block_tree_guard,
        env.config,
        write.anchor_height,
        write.proof.anchor,
    ) {
        if let Err(rollback_error) =
            rollback(env.db, write.proof, write.previous_proof, write.signer)
        {
            warn!(
                proof.data_root = ?write.proof.data_root,
                ?rollback_error,
                "Failed to roll back stale generated ingress proof after tip advance; marking stale for retry replacement"
            );
            write
                .generation_state
                .mark_stale_proof(write.proof.data_root, write.proof.id());
        }
        return Err(error);
    }

    write
        .generation_state
        .clear_stale_proof(write.proof.data_root);

    // The signing floor `(tip + block_migration_depth) - expiry_depth` is at
    // least the gossip floor `tip - expiry_depth`, so the proof just verified
    // above is valid to broadcast without a second tip read that could diverge
    // and silently skip gossip while returning `Ok`.
    send_ingress_proof_gossip(env.gossip_sender, write.proof);
    Ok(())
}

fn rollback_stale_local_proof(
    db: &DatabaseProvider,
    stored_proof: &IngressProof,
    previous_proof: Option<&IngressProof>,
    signer: &IrysSigner,
) -> eyre::Result<()> {
    let expected = CompactCachedIngressProof(CachedIngressProof {
        address: signer.address(),
        proof: stored_proof.clone(),
    });
    db.update_cache_eyre(|rw_tx| {
        let removed = delete_ingress_proof_if_unchanged(rw_tx, stored_proof.data_root, expected)?;
        if removed && let Some(previous) = previous_proof {
            store_ingress_proof_checked(rw_tx, previous, signer)?;
        }
        Ok(())
    })
}

/// The latest migrated block, as the anchor of a new or reanchored proof.
///
/// # Errors
///
/// Returns [`IngressProofGenerationError::MigratedAnchorTooOld`] when that
/// block is below [`min_signing_anchor_height`]. Generation for a tip's roots
/// can run before the tip's own migration, and a tip move of several blocks
/// widens that lag; a proof signed then would expire before its tx migrates.
fn latest_migrated_anchor(
    block_tree_guard: &BlockTreeReadGuard,
    block_index_guard: &BlockIndexReadGuard,
    config: &Config,
) -> Result<(u64, H256), IngressProofGenerationError> {
    // Read the index first, then the tip, so a tip move between the two
    // reads raises the signing floor. The previous order (tip then index)
    // left the floor stale when the tip moved and migration had not run.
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
    let anchor = select_migrated_anchor(tip_height, anchor_height, anchor, config)?;
    Ok((anchor_height, anchor))
}

/// Accepts `anchor` when its height meets the signing floor for `tip_height`.
fn select_migrated_anchor(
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

/// The tip can move after [`latest_migrated_anchor`] samples it. Refuse to
/// accept a proof whose anchor is below the live tip's signing floor.
fn reject_if_anchor_too_old_for_live_tip(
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
/// A tx confirmed at the tip migrates, and its header reaches the consensus
/// database, `block_migration_depth` blocks later. The prune pass deletes an
/// expired proof whose tx has no header, so the proof must stay inside the
/// anchor window until then: this is the floor a producer applies to the block
/// at that height. It is no lower than the next block's floor, because the
/// migration depth is at least one.
fn min_signing_anchor_height(tip_height: u64, config: &Config) -> u64 {
    min_ingress_proof_anchor_height(
        tip_height.saturating_add(u64::from(config.consensus.block_migration_depth)),
        config,
    )
}

fn send_ingress_proof_gossip(
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    ingress_proof: &IngressProof,
) {
    let msg = GossipBroadcastMessageV2::from(ingress_proof.clone());
    if let Err(e) = gossip_sender.send_traced(msg) {
        tracing::error!(
            proof.data_root = ?ingress_proof.data_root,
            "Failed to gossip regenerated ingress proof: {e}"
        );
    }
}

pub fn gossip_ingress_proof(
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    ingress_proof: &IngressProof,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &Config,
) {
    // Validate anchor freshness prior to broadcast
    match ChunkIngressServiceInner::validate_ingress_proof_anchor_static(
        block_tree_guard,
        db,
        config,
        ingress_proof,
    ) {
        Ok(()) => send_ingress_proof_gossip(gossip_sender, ingress_proof),
        Err(e) => {
            // Skip gossip; proof stored for potential later use/regeneration.
            warn!(proof.data_root = ?ingress_proof.data_root, "Generated ingress proof anchor invalid (not gossiped): {e}");
        }
    }
}

/// Loads the exact gap-free compact leaf sequence for a confirmed data root.
/// This is the sole database scan used by proof generation.
pub fn load_complete_ingress_leaves(
    db: &DatabaseProvider,
    data_root: DataRoot,
    address: irys_types::IrysAddress,
    chunk_size: u64,
) -> Result<Vec<IngressMerkleLeaf>, IngressProofGenerationError> {
    let data_size = cached_data_size(db, data_root, chunk_size)?;
    db.view_cache_eyre(|tx| {
        complete_ingress_leaves(tx.inner(), data_root, address, data_size, chunk_size)
    })
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?
    .ok_or(IngressProofGenerationError::IncompleteLeaves)
}

/// [`load_complete_ingress_leaves`] without rebuilding the leaves: the same
/// errors, from one count read instead of a walk and a hash per leaf.
fn require_complete_ingress_leaf_count(
    db: &DatabaseProvider,
    data_root: DataRoot,
    address: irys_types::IrysAddress,
    chunk_size: u64,
) -> Result<(), IngressProofGenerationError> {
    let data_size = cached_data_size(db, data_root, chunk_size)?;
    let complete = db
        .view_cache_eyre(|tx| {
            ingress_leaf_count_complete(tx.inner(), data_root, address, data_size, chunk_size)
        })
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    if complete {
        Ok(())
    } else {
        Err(IngressProofGenerationError::IncompleteLeaves)
    }
}

/// The cached root's `data_size`, checked for a valid chunk count.
fn cached_data_size(
    db: &DatabaseProvider,
    data_root: DataRoot,
    chunk_size: u64,
) -> Result<u64, IngressProofGenerationError> {
    let cdr = db
        .view_cache_eyre(|tx| cached_data_root_by_data_root(tx, data_root))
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
    fn generation_lease_is_atomic_and_released_on_drop() {
        let state = IngressProofGenerationState::new();
        let data_root = H256::random();

        let lease = state.try_acquire(data_root).expect("first acquisition");
        assert!(state.is_generating(data_root));
        assert!(state.try_acquire(data_root).is_none());

        drop(lease);
        assert!(!state.is_generating(data_root));
        assert!(state.try_acquire(data_root).is_some());
    }

    #[test]
    fn generation_retries_are_bounded_and_coalesced() {
        let state = IngressProofGenerationState::new();
        let data_root = H256::random();

        assert_eq!(state.reserve_retry(data_root), Some(Duration::from_secs(1)));
        assert_eq!(state.reserve_retry(data_root), None, "one retry at a time");

        for expected_secs in [2, 4, 8, 16, 32] {
            state.mark_retry_dispatched(data_root);
            assert_eq!(
                state.reserve_retry(data_root),
                Some(Duration::from_secs(expected_secs))
            );
        }
        state.mark_retry_dispatched(data_root);
        assert_eq!(state.reserve_retry(data_root), None, "retry cap");

        state.clear_retries(data_root);
        assert_eq!(state.reserve_retry(data_root), Some(Duration::from_secs(1)));
    }

    #[test]
    fn index_lag_retries_do_not_stop_after_the_ordinary_cap() {
        let state = IngressProofGenerationState::new();
        let data_root = H256::random();

        assert_eq!(
            state.reserve_retry_while_index_lags(data_root),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            state.reserve_retry_while_index_lags(data_root),
            None,
            "one retry at a time"
        );

        for expected_secs in [2, 4, 8, 16, 32, 32] {
            state.mark_retry_dispatched(data_root);
            assert_eq!(
                state.reserve_retry_while_index_lags(data_root),
                Some(Duration::from_secs(expected_secs))
            );
        }

        state.mark_retry_dispatched(data_root);
        assert_eq!(
            state.reserve_retry(data_root),
            Some(Duration::from_secs(1)),
            "index-lag retries must not consume the ordinary retry budget"
        );

        state.clear_retries(data_root);
        assert_eq!(
            state.reserve_retry_while_index_lags(data_root),
            Some(Duration::from_secs(1)),
            "clear_retries resets index-lag backoff"
        );
    }
}

#[cfg(test)]
mod keep_canonical_ingress_proof_tests {
    use super::*;
    use rstest::rstest;

    /// A delayed fork proof must not replace a canonical repair. The other
    /// three combinations still replace, including canonical-for-canonical.
    #[rstest]
    #[case::canonical_then_fork(true, false, true)]
    #[case::canonical_then_canonical(true, true, false)]
    #[case::fork_then_fork(false, false, false)]
    #[case::fork_then_canonical(false, true, false)]
    fn keep_canonical_only_when_existing_is_canonical_and_incoming_is_not(
        #[case] existing_canonical: bool,
        #[case] incoming_canonical: bool,
        #[case] keep: bool,
    ) {
        assert_eq!(
            keep_canonical_ingress_proof(existing_canonical, incoming_canonical),
            keep
        );
    }
}

#[cfg(test)]
mod unknown_anchor_tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{
        BlockState, BlockTree, ChainState, CommitmentSnapshot, StorageModulesReadGuard,
        dummy_ema_snapshot,
    };
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::{
        BlockTransactions, CommitmentStatus, ConsensusConfig, DataTransactionHeader,
        IrysBlockHeader, IrysSignature, NodeConfig, SealedBlock, U256, ingress::IngressProofV1,
        irys::IrysSigner,
    };
    use reth::tasks::TaskExecutor;
    use std::num::NonZeroUsize;
    use std::sync::RwLock as StdRwLock;

    pub(super) fn signed_genesis() -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 0;
        header.poa.chunk = Some(Default::default());
        header.test_sign();
        header
    }

    fn dummy_proof(anchor: H256) -> IngressProof {
        IngressProof::V1(IngressProofV1 {
            signature: IrysSignature::default(),
            data_root: H256::zero(),
            proof: H256::zero(),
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
        data_root: H256,
        anchor: H256,
        chain_id: u64,
    ) -> IngressProof {
        let mut proof = IngressProof::V1(IngressProofV1 {
            signature: IrysSignature::default(),
            data_root,
            proof: H256::random(),
            chain_id,
            anchor,
        });
        signer.sign_ingress_proof(&mut proof).unwrap();
        proof
    }

    pub(super) fn child_of(parent: &IrysBlockHeader, extra_diff: u64) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = parent.height + 1;
        header.previous_block_hash = parent.block_hash();
        header.cumulative_diff = parent.cumulative_diff + U256::from(extra_diff);
        header.poa.chunk = Some(Default::default());
        header.test_sign();
        header
    }

    pub(super) fn add_block(
        tree: &mut BlockTree,
        header: &IrysBlockHeader,
        epoch_snapshot: Arc<irys_domain::EpochSnapshot>,
        chain_state: ChainState,
    ) {
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(header.clone()),
            BlockTransactions::default(),
        ));
        tree.add_common(
            header.block_hash(),
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            epoch_snapshot,
            dummy_ema_snapshot(),
            chain_state,
        )
        .expect("add_common");
    }

    fn chunk_ingress_inner(
        block_tree_read_guard: BlockTreeReadGuard,
        db: DatabaseProvider,
        config: Config,
        service_senders: crate::services::ServiceSenders,
    ) -> ChunkIngressServiceInner {
        ChunkIngressServiceInner {
            block_index_guard: irys_domain::BlockIndexReadGuard::new(
                irys_domain::BlockIndex::new_for_testing(db.clone()),
            ),
            block_tree_read_guard,
            config,
            exec: TaskExecutor::test(),
            irys_db: db,
            message_handler_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(StdRwLock::new(vec![]))),
            recent_valid_chunks: tokio::sync::RwLock::new(lru::LruCache::new(
                NonZeroUsize::new(8).unwrap(),
            )),
            pending_chunks: Arc::new(tokio::sync::RwLock::new(
                super::super::PriorityPendingChunks::new(8, 8),
            )),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(8),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state: IngressProofGenerationState::new(),
            http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
            after_missing_data_size_scan: None,
        }
    }

    fn stored_anchor(db: &DatabaseProvider, data_root: H256) -> H256 {
        let stored = db
            .view_cache_eyre(|tx| irys_database::ingress_proofs_by_data_root(tx, data_root))
            .unwrap();
        assert_eq!(stored.len(), 1, "one proof per data root");
        stored[0].1.proof.anchor
    }

    #[test]
    fn ingest_rejects_foreign_chain_ingress_proof_without_storage_or_gossip() {
        use irys_database::{cache_data_root, ingress_proofs_by_data_root};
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
        let foreign_root = H256::repeat_byte(1);
        let same_chain_root = H256::repeat_byte(2);
        db.update_cache_eyre(|tx| {
            for data_root in [foreign_root, same_chain_root] {
                let mut header = DataTransactionHeader::new(&config.consensus);
                header.data_root = data_root;
                header.data_size = 1;
                cache_data_root(tx, &header, None)?;
            }
            Ok(())
        })
        .unwrap();

        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let inner = ChunkIngressServiceInner {
            block_index_guard: irys_domain::BlockIndexReadGuard::new(
                irys_domain::BlockIndex::new_for_testing(db.clone()),
            ),
            block_tree_read_guard,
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
            pending_chunks: Arc::new(tokio::sync::RwLock::new(
                super::super::PriorityPendingChunks::new(8, 8),
            )),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(8),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state: IngressProofGenerationState::new(),
            http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
            after_missing_data_size_scan: None,
        };

        let foreign = signed_proof(
            &signer,
            foreign_root,
            genesis.block_hash(),
            config.consensus.chain_id + 1,
        );
        assert_eq!(
            inner.handle_ingest_ingress_proof(foreign),
            Err(IngressProofError::InvalidSignature)
        );
        let stored_foreign = db
            .view_cache_eyre(|tx| ingress_proofs_by_data_root(tx, foreign_root))
            .unwrap();
        assert!(stored_foreign.is_empty());
        assert!(receivers.gossip_broadcast.try_recv().is_err());

        let same_chain = signed_proof(
            &signer,
            same_chain_root,
            genesis.block_hash(),
            config.consensus.chain_id,
        );
        inner
            .handle_ingest_ingress_proof(same_chain.clone())
            .expect("same-chain proof keeps the existing ingest behavior");
        let stored_same_chain = db
            .view_cache_eyre(|tx| ingress_proofs_by_data_root(tx, same_chain_root))
            .unwrap();
        assert_eq!(stored_same_chain.len(), 1);
        assert_eq!(stored_same_chain[0].1.proof, same_chain);
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("same-chain proof is gossiped");
    }

    /// Canonical membership, not height, decides replacement: a genesis-anchored
    /// repair (height 0) must beat a later fork proof (height 1) in both
    /// delivery orders.
    #[test]
    fn ingest_keeps_canonical_repair_over_delayed_fork_in_both_delivery_orders() {
        use irys_database::cache_data_root;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let signer = IrysSigner::random_signer(&config.consensus);
        let genesis = signed_genesis();
        let fork = child_of(&genesis, 1);
        let canonical = child_of(&genesis, 2);

        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        {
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
        }
        let snapshot = tree
            .blocks
            .get(&genesis.block_hash())
            .unwrap()
            .epoch_snapshot
            .clone();
        add_block(
            &mut tree,
            &fork,
            Arc::clone(&snapshot),
            ChainState::Validated(BlockState::ValidBlock),
        );
        add_block(&mut tree, &canonical, snapshot, ChainState::Onchain);
        tree.mark_tip(&canonical.block_hash())
            .expect("canonical child becomes the tip");

        let db =
            DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))
                .unwrap();
        let canonical_then_fork_root = H256::repeat_byte(3);
        let fork_then_canonical_root = H256::repeat_byte(4);
        db.update_cache_eyre(|tx| {
            for data_root in [canonical_then_fork_root, fork_then_canonical_root] {
                let mut header = DataTransactionHeader::new(&config.consensus);
                header.data_root = data_root;
                header.data_size = 1;
                cache_data_root(tx, &header, None)?;
            }
            Ok(())
        })
        .unwrap();

        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let inner = chunk_ingress_inner(
            BlockTreeReadGuard::new(Arc::new(StdRwLock::new(tree))),
            db.clone(),
            config.clone(),
            service_senders,
        );

        let canonical_proof = |data_root| {
            signed_proof(
                &signer,
                data_root,
                genesis.block_hash(),
                config.consensus.chain_id,
            )
        };
        let fork_proof = |data_root| {
            signed_proof(
                &signer,
                data_root,
                fork.block_hash(),
                config.consensus.chain_id,
            )
        };

        inner
            .handle_ingest_ingress_proof(canonical_proof(canonical_then_fork_root))
            .expect("canonical repair is stored");
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("canonical repair is gossiped");
        inner
            .handle_ingest_ingress_proof(fork_proof(canonical_then_fork_root))
            .expect("delayed fork is acknowledged without replacing the repair");
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "delayed fork is not re-gossiped"
        );
        assert_eq!(
            stored_anchor(&db, canonical_then_fork_root),
            genesis.block_hash()
        );

        inner
            .handle_ingest_ingress_proof(fork_proof(fork_then_canonical_root))
            .expect("fork proof is stored when no canonical repair exists");
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("fork proof is gossiped");
        inner
            .handle_ingest_ingress_proof(canonical_proof(fork_then_canonical_root))
            .expect("canonical repair replaces the fork proof");
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("canonical repair is gossiped");
        assert_eq!(
            stored_anchor(&db, fork_then_canonical_root),
            genesis.block_hash()
        );
    }
}

#[cfg(test)]
mod latest_migrated_anchor_tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockIndex, BlockTree};
    use irys_testing_utils::new_mock_signed_header;
    use irys_types::NodeConfig;
    use std::sync::RwLock as StdRwLock;

    /// With nothing migrated there is no anchor to sign. The error names the
    /// empty index, distinct from a read failure.
    #[test]
    fn empty_block_index_fails_generation_with_its_own_message() -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let tree = BlockTree::new(&new_mock_signed_header(), config.consensus.clone());
        let block_tree = BlockTreeReadGuard::new(Arc::new(StdRwLock::new(tree)));
        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        let block_index = BlockIndexReadGuard::new(BlockIndex::new_for_testing(db));

        let error = latest_migrated_anchor(&block_tree, &block_index, &config)
            .expect_err("an empty block index has no anchor");
        assert!(
            matches!(
                &error,
                IngressProofGenerationError::GenerationFailed(message)
                    if message.starts_with("block index is empty")
            ),
            "unexpected error: {error:?}"
        );
        Ok(())
    }

    /// With migration depth 6 and expiry 13, index height 94 is above the
    /// signing floor at tip 100 (93) and below it at tip 110 (103).
    #[test]
    fn select_migrated_anchor_uses_the_live_tip_as_the_signing_floor() {
        let mut node_config = NodeConfig::testing();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 6;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 13;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let anchor = H256::random();

        assert_eq!(
            select_migrated_anchor(100, 94, anchor, &config).expect("94 is above floor 93"),
            anchor
        );
        let error = select_migrated_anchor(110, 94, anchor, &config)
            .expect_err("94 is below floor 103 after the tip moves");
        assert!(
            matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 94,
                    min_anchor_height: 103
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    /// Advancing the canonical tip after `latest_migrated_anchor` selects an
    /// anchor must cause the pre-store live-tip check to reject it with
    /// `MigratedAnchorTooOld`.
    #[test]
    fn live_tip_advance_rejects_previously_selected_migrated_anchor() -> eyre::Result<()> {
        use super::unknown_anchor_tests::{add_block, child_of, signed_genesis};
        use irys_domain::ChainState;
        use irys_types::BlockIndexItem;

        let mut node_config = NodeConfig::testing();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 1;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 3;
        }
        let config = Config::new_with_random_peer_id(node_config);

        let genesis = signed_genesis();
        let b1 = child_of(&genesis, 1);
        let b2 = child_of(&b1, 1);
        let b3 = child_of(&b2, 1);

        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        let snapshot = tree
            .blocks
            .get(&genesis.block_hash())
            .expect("genesis in tree")
            .epoch_snapshot
            .clone();
        add_block(&mut tree, &b1, Arc::clone(&snapshot), ChainState::Onchain);
        add_block(&mut tree, &b2, Arc::clone(&snapshot), ChainState::Onchain);
        tree.mark_tip(&b2.block_hash())
            .expect("block 2 becomes canonical tip");

        let tree_lock = Arc::new(StdRwLock::new(tree));
        let block_tree = BlockTreeReadGuard::new(Arc::clone(&tree_lock));

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        let block_index = BlockIndex::new_for_testing(db);
        block_index.push_item(
            &BlockIndexItem {
                block_hash: genesis.block_hash(),
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            genesis.height,
        )?;
        let block_index_guard = BlockIndexReadGuard::new(block_index);

        // At tip 2 (floor = (2 + 1) - 3 = 0), migrated anchor 0 is accepted.
        let (anchor_height, selected) =
            latest_migrated_anchor(&block_tree, &block_index_guard, &config)?;
        assert_eq!((anchor_height, selected), (0, genesis.block_hash()));
        reject_if_anchor_too_old_for_live_tip(&block_tree, &config, anchor_height, selected)?;

        // Canonical tip advances to 3 (floor = (3 + 1) - 3 = 1) before store.
        {
            let mut tree = tree_lock.write().expect("block tree lock");
            add_block(&mut tree, &b3, snapshot, ChainState::Onchain);
            tree.mark_tip(&b3.block_hash())
                .expect("block 3 becomes canonical tip");
        }

        let error =
            reject_if_anchor_too_old_for_live_tip(&block_tree, &config, anchor_height, selected)
                .expect_err("anchor 0 must be rejected once tip advances to 3");
        assert!(
            matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 0,
                    min_anchor_height: 1
                }
            ),
            "unexpected error: {error:?}"
        );
        Ok(())
    }

    /// If the canonical tip advances past the signing floor after
    /// `store_ingress_proof` commits but before broadcast, generation must roll
    /// back the stored row, skip gossip, and return `MigratedAnchorTooOld` so
    /// retries continue; once migration catches up, a retry stores and gossips
    /// the fresh proof.
    #[test]
    fn generate_rolls_back_and_retries_when_tip_advances_after_store() -> eyre::Result<()> {
        use super::unknown_anchor_tests::{add_block, child_of, signed_genesis};
        use irys_database::{cache_data_root, ingress_proof_by_data_root_address};
        use irys_domain::ChainState;
        use irys_types::{
            BlockIndexItem, CommitmentStatus, DataTransactionHeader, U256,
            generate_ingress_data_hash, generate_ingress_leaf_from_data_hash,
        };

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 1;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 3;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let signer = config.irys_signer();

        let genesis = signed_genesis();
        let b1 = child_of(&genesis, 1);
        let b2 = child_of(&b1, 1);
        let b3 = child_of(&b2, 1);

        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        {
            let genesis_entry = tree
                .blocks
                .get_mut(&genesis.block_hash())
                .expect("genesis in tree");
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
        }
        let snapshot = tree
            .blocks
            .get(&genesis.block_hash())
            .expect("genesis in tree")
            .epoch_snapshot
            .clone();
        add_block(&mut tree, &b1, Arc::clone(&snapshot), ChainState::Onchain);
        add_block(&mut tree, &b2, Arc::clone(&snapshot), ChainState::Onchain);
        tree.mark_tip(&b2.block_hash())
            .expect("block 2 becomes canonical tip");

        let tree_lock = Arc::new(StdRwLock::new(tree));
        let block_tree = BlockTreeReadGuard::new(Arc::clone(&tree_lock));

        let db =
            DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))?;
        let data_root = H256::repeat_byte(7);
        db.update_cache_eyre(|tx| {
            let mut header = DataTransactionHeader::new(&config.consensus);
            header.data_root = data_root;
            header.data_size = 1;
            cache_data_root(tx, &header, None)?;
            Ok(())
        })?;

        let block_index = BlockIndex::new_for_testing(db.clone());
        block_index.push_item(
            &BlockIndexItem {
                block_hash: genesis.block_hash(),
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            genesis.height,
        )?;
        let block_index_guard = BlockIndexReadGuard::new(block_index.clone());

        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let env = GenerationEnv {
            block_tree_guard: &block_tree,
            block_index_guard: &block_index_guard,
            db: &db,
            config: &config,
            gossip_sender: &service_senders.gossip_broadcast,
        };
        let state = IngressProofGenerationState::new();
        let leaf = generate_ingress_leaf_from_data_hash(
            generate_ingress_data_hash([42_u8], signer.address()),
            1,
        )?;

        let lease = state.try_acquire(data_root).expect("generation lease");
        let error = generate_and_store_with_hook(&env, data_root, vec![leaf], lease, || {
            // Prove the row was stored before the tip moved.
            let stored = db
                .view_cache_eyre(|tx| {
                    ingress_proof_by_data_root_address(tx, data_root, signer.address())
                })
                .expect("read stored proof");
            assert!(stored.is_some(), "proof is present right after store");

            let mut tree = tree_lock.write().expect("block tree lock");
            add_block(&mut tree, &b3, Arc::clone(&snapshot), ChainState::Onchain);
            tree.mark_tip(&b3.block_hash())
                .expect("block 3 becomes canonical tip");
        })
        .expect_err("tip advance after store must reject stale anchor");

        assert!(
            matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 0,
                    min_anchor_height: 1
                }
            ),
            "unexpected error: {error:?}"
        );
        assert!(
            error.should_retry_until_index_catches_up(),
            "error must trigger index-lag retry rather than clearing retries"
        );
        let stored_after_rollback = db.view_cache_eyre(|tx| {
            ingress_proof_by_data_root_address(tx, data_root, signer.address())
        })?;
        assert!(
            stored_after_rollback.is_none(),
            "stale proof must be rolled back so later generation is not blocked"
        );
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "stale proof must not be gossiped"
        );

        // Once block 1 migrates (height 1 meets floor 1 at tip 3), a retry succeeds.
        block_index.push_item(
            &BlockIndexItem {
                block_hash: b1.block_hash(),
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            b1.height,
        )?;
        let retry_leaf = generate_ingress_leaf_from_data_hash(
            generate_ingress_data_hash([42_u8], signer.address()),
            1,
        )?;
        let retry_lease = state.try_acquire(data_root).expect("retry lease");
        let stored =
            generate_and_store_with_hook(&env, data_root, vec![retry_leaf], retry_lease, || {})?;
        assert_eq!(stored.anchor, b1.block_hash());
        let persisted = db
            .view_cache_eyre(|tx| {
                ingress_proof_by_data_root_address(tx, data_root, signer.address())
            })?
            .expect("retried proof persisted");
        assert_eq!(persisted.proof, stored);
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("retried proof is gossiped");
        Ok(())
    }

    /// On the reanchor path, a post-store tip advance past the signing floor
    /// must restore the previous proof rather than deleting it or leaving a
    /// stale reanchor behind.
    #[test]
    fn reanchor_restores_previous_proof_when_tip_advances_after_store() -> eyre::Result<()> {
        use super::unknown_anchor_tests::{add_block, child_of, signed_genesis};
        use irys_database::{
            cache_data_root,
            db_cache::{CachedIngressLeaf, CachedIngressLeafKey},
            ingress_proof_by_data_root_address,
            tables::CachedIngressLeaves,
        };
        use irys_domain::ChainState;
        use irys_types::{
            BlockIndexItem, CommitmentStatus, DataTransactionHeader, TxChunkOffset, U256,
            generate_ingress_data_hash, generate_ingress_leaf_from_data_hash,
        };
        use reth_db::transaction::DbTxMut as _;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 1;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 3;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let signer = config.irys_signer();

        let genesis = signed_genesis();
        let b1 = child_of(&genesis, 1);
        let b2 = child_of(&b1, 1);
        let b3 = child_of(&b2, 1);

        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        {
            let genesis_entry = tree
                .blocks
                .get_mut(&genesis.block_hash())
                .expect("genesis in tree");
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
        }
        let snapshot = tree
            .blocks
            .get(&genesis.block_hash())
            .expect("genesis in tree")
            .epoch_snapshot
            .clone();
        add_block(&mut tree, &b1, Arc::clone(&snapshot), ChainState::Onchain);
        add_block(&mut tree, &b2, Arc::clone(&snapshot), ChainState::Onchain);
        tree.mark_tip(&b2.block_hash())
            .expect("block 2 becomes canonical tip");

        let tree_lock = Arc::new(StdRwLock::new(tree));
        let block_tree = BlockTreeReadGuard::new(Arc::clone(&tree_lock));

        let db =
            DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))?;
        let data_root = H256::repeat_byte(8);
        let data_hash = generate_ingress_data_hash([99_u8], signer.address());
        let leaf = generate_ingress_leaf_from_data_hash(data_hash, 1)?;
        let prior_proof = irys_types::ingress::generate_ingress_proof_from_leaves(
            &signer,
            data_root,
            vec![leaf],
            config.consensus.chain_id,
            H256::repeat_byte(0xAA),
        )?;
        db.update_cache_eyre(|tx| {
            let mut header = DataTransactionHeader::new(&config.consensus);
            header.data_root = data_root;
            header.data_size = 1;
            cache_data_root(tx, &header, None)?;
            tx.inner().put::<CachedIngressLeaves>(
                CachedIngressLeafKey {
                    data_root,
                    address: signer.address(),
                },
                CachedIngressLeaf {
                    tx_offset: TxChunkOffset::from(0),
                    ingress_data_hash: data_hash,
                },
            )?;
            store_ingress_proof_checked(tx, &prior_proof, &signer)?;
            Ok(())
        })?;

        let block_index = BlockIndex::new_for_testing(db.clone());
        block_index.push_item(
            &BlockIndexItem {
                block_hash: genesis.block_hash(),
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            genesis.height,
        )?;
        let block_index_guard = BlockIndexReadGuard::new(block_index);

        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let env = GenerationEnv {
            block_tree_guard: &block_tree,
            block_index_guard: &block_index_guard,
            db: &db,
            config: &config,
            gossip_sender: &service_senders.gossip_broadcast,
        };
        let state = IngressProofGenerationState::new();

        let error = reanchor_and_store_with_hook(&env, &signer, &prior_proof, &state, || {
            let mut tree = tree_lock.write().expect("block tree lock");
            add_block(&mut tree, &b3, Arc::clone(&snapshot), ChainState::Onchain);
            tree.mark_tip(&b3.block_hash())
                .expect("block 3 becomes canonical tip");
        })
        .expect_err("tip advance after store must reject stale reanchor");

        assert!(
            matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 0,
                    min_anchor_height: 1
                }
            ),
            "unexpected error: {error:?}"
        );
        let persisted = db
            .view_cache_eyre(|tx| {
                ingress_proof_by_data_root_address(tx, data_root, signer.address())
            })?
            .expect("prior proof must be restored after rollback");
        assert_eq!(persisted.proof, prior_proof);
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "rolled-back reanchor must not be gossiped"
        );
        Ok(())
    }

    /// When a post-store tip advance triggers rollback and the rollback write
    /// fails, the stale proof remains in `IngressProofs` but is marked in
    /// `IngressProofGenerationState`. Retries via `try_generate_ingress_proof_for_root`
    /// must not short-circuit or clear retries on that stale proof; once
    /// migration catches up, they replace it with a fresh proof and gossip it.
    #[tokio::test]
    async fn failed_rollback_keeps_retry_path_alive_and_replaces_stale_proof() -> eyre::Result<()> {
        use super::unknown_anchor_tests::{add_block, child_of, signed_genesis};
        use irys_database::{
            cache_data_root,
            db_cache::{CachedIngressLeaf, CachedIngressLeafKey},
            ingress_proof_by_data_root_address,
            tables::CachedIngressLeaves,
        };
        use irys_domain::{ChainState, StorageModulesReadGuard};
        use irys_types::{
            BlockIndexItem, CommitmentStatus, DataTransactionHeader, TxChunkOffset, U256,
            generate_ingress_data_hash, generate_ingress_leaf_from_data_hash,
        };
        use reth::tasks::TaskExecutor;
        use reth_db::transaction::DbTxMut as _;
        use std::num::NonZeroUsize;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.block_migration_depth = 1;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 3;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let signer = config.irys_signer();

        let genesis = signed_genesis();
        let b1 = child_of(&genesis, 1);
        let b2 = child_of(&b1, 1);
        let b3 = child_of(&b2, 1);

        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        {
            let genesis_entry = tree
                .blocks
                .get_mut(&genesis.block_hash())
                .expect("genesis in tree");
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
        }
        let snapshot = tree
            .blocks
            .get(&genesis.block_hash())
            .expect("genesis in tree")
            .epoch_snapshot
            .clone();
        add_block(&mut tree, &b1, Arc::clone(&snapshot), ChainState::Onchain);
        add_block(&mut tree, &b2, Arc::clone(&snapshot), ChainState::Onchain);
        tree.mark_tip(&b2.block_hash())
            .expect("block 2 becomes canonical tip");

        let tree_lock = Arc::new(StdRwLock::new(tree));
        let block_tree = BlockTreeReadGuard::new(Arc::clone(&tree_lock));

        let db =
            DatabaseProvider::for_testing(&tmp.path().join("db"), &tmp.path().join("db/cache"))?;
        let data_root = H256::repeat_byte(9);
        let data_hash = generate_ingress_data_hash([77_u8], signer.address());
        let leaf = generate_ingress_leaf_from_data_hash(data_hash, 1)?;
        db.update_cache_eyre(|tx| {
            let mut header = DataTransactionHeader::new(&config.consensus);
            header.data_root = data_root;
            header.data_size = 1;
            cache_data_root(tx, &header, Some(&b2))?;
            irys_database::confirm_data_size_for_data_root(tx, &data_root, 1)?;
            tx.inner().put::<CachedIngressLeaves>(
                CachedIngressLeafKey {
                    data_root,
                    address: signer.address(),
                },
                CachedIngressLeaf {
                    tx_offset: TxChunkOffset::from(0),
                    ingress_data_hash: data_hash,
                },
            )?;
            Ok(())
        })?;

        let block_index = BlockIndex::new_for_testing(db.clone());
        block_index.push_item(
            &BlockIndexItem {
                block_hash: genesis.block_hash(),
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            genesis.height,
        )?;
        let block_index_guard = BlockIndexReadGuard::new(block_index.clone());

        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let generation_state = IngressProofGenerationState::new();
        let env = GenerationEnv {
            block_tree_guard: &block_tree,
            block_index_guard: &block_index_guard,
            db: &db,
            config: &config,
            gossip_sender: &service_senders.gossip_broadcast,
        };

        let lease = generation_state
            .try_acquire(data_root)
            .expect("generation lease");
        let error = generate_and_store_with_hooks(
            &env,
            data_root,
            vec![leaf],
            lease,
            || {
                let mut tree = tree_lock.write().expect("block tree lock");
                add_block(&mut tree, &b3, Arc::clone(&snapshot), ChainState::Onchain);
                tree.mark_tip(&b3.block_hash())
                    .expect("block 3 becomes canonical tip");
            },
            |_, _, _, _| Err(eyre::eyre!("simulated rollback db failure")),
        )
        .expect_err("tip advance after store must still return MigratedAnchorTooOld");

        assert!(
            matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 0,
                    min_anchor_height: 1
                }
            ),
            "unexpected error: {error:?}"
        );
        let stale_row = db
            .view_cache_eyre(|tx| {
                ingress_proof_by_data_root_address(tx, data_root, signer.address())
            })?
            .expect("failed rollback leaves the stale proof in DB");
        assert_eq!(stale_row.proof.anchor, genesis.block_hash());
        let stale_proof_id = stale_row.proof.id();
        assert!(
            generation_state.is_stale_proof(data_root, stale_proof_id),
            "failed rollback must mark the stored proof ID as stale"
        );
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "stale proof must not be gossiped"
        );

        let chunk_size = config.consensus.chunk_size;
        let inner = ChunkIngressServiceInner {
            block_index_guard,
            block_tree_read_guard: block_tree,
            config,
            exec: TaskExecutor::test(),
            irys_db: db.clone(),
            message_handler_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(StdRwLock::new(vec![]))),
            recent_valid_chunks: tokio::sync::RwLock::new(lru::LruCache::new(
                NonZeroUsize::new(8).expect("nonzero"),
            )),
            pending_chunks: Arc::new(tokio::sync::RwLock::new(
                super::super::PriorityPendingChunks::new(8, 8),
            )),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(8),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state: generation_state.clone(),
            http_ingress_open: Arc::new(std::sync::Mutex::new(true)),
            after_missing_data_size_scan: None,
        };

        // Advance the block index to height 1 (meets signing floor 1 at tip 3)
        // and run the retry entry point: it must not clear retries on the stale
        // row, and must regenerate, overwrite, and gossip the fresh proof.
        block_index.push_item(
            &BlockIndexItem {
                block_hash: b1.block_hash(),
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            b1.height,
        )?;
        inner.try_generate_ingress_proof_for_root(data_root, chunk_size)?;

        let broadcast =
            tokio::time::timeout(Duration::from_secs(5), receivers.gossip_broadcast.recv())
                .await
                .expect("retry generation should broadcast within timeout")
                .expect("gossip channel open");
        let irys_types::v2::GossipBroadcastDataV2::Data(
            irys_types::v2::GossipDataV2::IngressProof(gossiped_proof),
        ) = broadcast.into_inner().0.data
        else {
            panic!("expected IngressProof gossip broadcast");
        };
        assert_eq!(gossiped_proof.anchor, b1.block_hash());

        let replaced = db
            .view_cache_eyre(|tx| {
                ingress_proof_by_data_root_address(tx, data_root, signer.address())
            })?
            .expect("replaced proof persisted");
        assert_eq!(replaced.proof.anchor, b1.block_hash());
        assert_ne!(replaced.proof.id(), stale_proof_id);
        assert!(
            !generation_state.is_stale_proof(data_root, stale_proof_id),
            "stale marker must be cleared once replacement succeeds"
        );
        Ok(())
    }
}
