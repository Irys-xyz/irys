pub(crate) mod helpers;

use crate::block_discovery::{TxLookupResult, get_data_tx_in_parallel_inner};
use crate::block_producer::ledger_expiry::LedgerExpiryError;
use crate::block_validation::{
    clamped_assigned_requirement, get_assigned_ingress_proofs, required_ingress_proofs_total,
};
use crate::chunk_ingress_service::ChunkIngressState;
use crate::data_tx_validation::data_tx_structural_defect;
use crate::mempool_guard::MempoolReadGuard;
use crate::mempool_service::{AtomicMempoolState, MempoolTxs, validate_commitment_transaction};
use crate::shadow_tx_generator::PublishLedgerWithTxs;
use eyre::{OptionExt as _, eyre};
use futures::FutureExt as _;
use helpers::{
    anchor_valid_ingress_proofs, dedup_ingress_proofs_by_signer, min_ingress_proof_anchor_height,
    same_chain_ingress_proofs, unexpired_ingress_proofs,
};
use irys_database::DatabaseProvider;
use irys_database::db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _};
use irys_database::db_cache::CachedDataRoot;
use irys_database::tables::IngressProofs;
use irys_database::{
    cached_data_root_by_data_root, canonical_commitment_included_height, canonical_submit_height,
    ingress_proofs_by_data_root, tx_header_by_txid,
};
use irys_domain::{
    BlockIndex, BlockTreeEntry, BlockTreeReadGuard, CommitmentSnapshotStatus, EpochSnapshot,
    HardforkConfigExt as _,
};
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_types::ingress::IngressProof;
use irys_types::transaction::fee_distribution::{PublishFeeCharges, TermFeeCharges};
use irys_types::{
    BlockHash, BoundedFee, CommitmentTypeV2, DataLedger, DataTransactionHeader, IngressProofsList,
    IrysTransactionId, TxKnownStatus,
};
use irys_types::{Config, H256, IrysTransactionCommon as _, U256};
use irys_types::{IrysAddress, SystemLedger, UnixTimestamp};
use reth::rpc::types::BlockId;
use reth_db::Database as _;
use reth_db::cursor::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, info, instrument, trace, warn};

/// Errors from mempool transaction selection and bundling.
#[derive(Debug, thiserror::Error)]
pub enum TxSelectorError {
    /// The selected parent block is no longer on the canonical chain, likely due to a reorg.
    /// Retrying with the new canonical tip will resolve this.
    #[error(
        "parent block {parent_block_hash:?} is not on the canonical chain (tip: {canonical_tip:?})"
    )]
    StaleParent {
        parent_block_hash: BlockHash,
        canonical_tip: Option<BlockHash>,
    },
    /// Commitment-refund derivation found the local commitment snapshot
    /// internally inconsistent.
    #[error(transparent)]
    CommitmentRefund(#[from] crate::commitment_refunds::CommitmentRefundError),
    /// Ledger-expiry fee calculation for an epoch block failed.
    #[error(transparent)]
    LedgerExpiry(#[from] LedgerExpiryError),
    /// Any other error during tx selection or bundle assembly.
    #[error(transparent)]
    Other(#[from] eyre::Error),
}

impl From<TxSelectorError> for crate::block_producer::BlockProductionError {
    fn from(e: TxSelectorError) -> Self {
        match e {
            // A reorg can move the canonical tip while we're selecting transactions,
            // leaving our parent off the canonical chain. Retrying with the new tip
            // resolves it.
            TxSelectorError::StaleParent { .. } => Self::Retryable { source: e.into() },
            // A snapshot invariant violation proves local corruption; the
            // validator treats the same error as a node fault.
            TxSelectorError::CommitmentRefund(_) => Self::Irrecoverable { source: e.into() },
            // A local bug that every attempt hits again; the validator treats
            // every ledger-expiry failure as a node fault.
            TxSelectorError::LedgerExpiry(LedgerExpiryError::AttributedTxHeadersMismatch {
                ..
            }) => Self::Irrecoverable { source: e.into() },
            // Local reads (block index, block tree, DB) fail here, not mempool data.
            // TODO: Some of these errors are actually stale-parent races — the parent
            // passes the initial canonical-chain check but a concurrent reorg removes
            // it before we query its snapshots/header (e.g. "Block not found",
            // "snapshot not found", "block header not found"). These should be
            // Retryable, not Recoverable, so the solution is not wasted. Needs a
            // cleaner approach than downcasting the eyre chain — consider adding typed
            // error variants for the specific lookup failures so they can be matched
            // directly.
            TxSelectorError::LedgerExpiry(LedgerExpiryError::Other(source)) => Self::Recoverable {
                reason: "ledger_expiry",
                source,
            },
            // The same stale-parent TODO applies to `Other`.
            TxSelectorError::Other(source) => Self::Recoverable {
                reason: "tx_selection",
                source,
            },
        }
    }
}

/// Borrowed dependencies for transaction selection.
pub struct TxSelectionContext<'a> {
    pub block_tree: &'a BlockTreeReadGuard,
    pub db: &'a DatabaseProvider,
    pub reth_adapter: &'a IrysRethNodeAdapter,
    pub config: &'a Config,
    pub mempool_state: &'a AtomicMempoolState,
    pub chunk_ingress_state: &'a ChunkIngressState,
    /// Canonical block index — the NC-0042 §4b publish-candidate filter uses it
    /// to resolve each candidate's Submit inclusion block.
    pub block_index: &'a BlockIndex,
    /// Mempool guard — used by the §4b filter to read the inclusion block's
    /// Submit-ledger tx headers (same lookup path as the expiry walk).
    pub mempool_guard: &'a MempoolReadGuard,
}

/// Main entry point: selects the best transactions from the mempool for block production.
#[instrument(skip(ctx), fields(block.parent_block_hash = ?parent_block_hash), err)]
pub async fn select_best_txs(
    parent_block_hash: BlockHash,
    new_block_timestamp: UnixTimestamp,
    ctx: &TxSelectionContext<'_>,
) -> Result<MempoolTxs, TxSelectorError> {
    let mempool_state = ctx.mempool_state;
    let mut fees_spent_per_address: HashMap<IrysAddress, U256> = HashMap::new();
    let mut confirmed_commitments = HashSet::new();
    let mut commitment_tx = Vec::new();
    let mut unfunded_address = HashSet::new();

    let max_commitments: usize = ctx
        .config
        .node_config
        .consensus_config()
        .mempool
        .max_commitment_txs_per_block
        .try_into()
        .expect("max_commitment_txs_per_block to fit into usize");

    let (
        canonical,
        parent_block_height,
        tip_block_height,
        parent_evm_block_id,
        commitment_snapshot,
        parent_epoch_snapshot,
        parent_ema_snapshot,
    ) = {
        let tree = ctx.block_tree.read();

        // Get the canonical chain bounded by the parent block to avoid including
        // blocks beyond the parent when building on a non-tip parent.
        let (full_canonical, _) = tree.get_canonical_chain();

        let Some(parent_pos) = full_canonical
            .iter()
            .position(|entry| entry.block_hash() == parent_block_hash)
        else {
            return Err(TxSelectorError::StaleParent {
                parent_block_hash,
                canonical_tip: full_canonical.last().map(BlockTreeEntry::block_hash),
            });
        };

        // Truncate to only include entries up to and including the parent block
        if parent_pos != full_canonical.len() - 1 {
            warn!(
                block.parent_block_hash = ?parent_block_hash,
                block.canonical_tip = ?full_canonical.last().map(BlockTreeEntry::block_hash),
                block.parent_pos = parent_pos,
                block.canonical_len = full_canonical.len(),
                "parent_block_hash is not the canonical tip, truncating chain for consistent state"
            );
        }
        let canonical = full_canonical[..=parent_pos].to_vec();

        // Height of the true canonical tip (before truncation to the parent). The
        // finalized-inclusion dedup floor is anchored here, not at the parent, so
        // the in-memory reorg-window set and the DB finalized index meet with no
        // gap even when building on a non-tip parent — see the dedup pre-pass below.
        let tip_block_height = full_canonical
            .last()
            .expect("canonical chain always has at least one entry")
            .height();

        // The commitment/Submit dedup sets below iterate `canonical`
        // (`full_canonical[..=parent_pos]`) directly, i.e. every ancestor of the
        // parent we build on. We must NOT narrow this to `Onchain`-only entries:
        // the validator dedups against the parent ancestry BY HASH regardless of
        // `ChainState` (`commitment_dedup::ancestor_commitment_tx_ids` and
        // `data_txs_are_valid`'s inclusion walk both follow `previous_block_hash`,
        // not chain state). During reorg replay an in-window ancestor can
        // transiently be `Validated` before the longest-chain walk promotes it; if
        // the producer skipped it here while the validator still saw it by hash,
        // the producer would re-select a tx the validator rejects
        // (`DuplicateCommitmentTransaction` / double-publish). Deduping against the
        // full parent ancestry keeps the producer symmetric with the validator.
        // (An ancestor that later rolls back takes the parent with it, so the
        // whole production attempt is on a doomed branch and self-corrects.)

        let block = tree
            .get_block(&parent_block_hash)
            .ok_or_eyre(format!("Block not found: {:?}", parent_block_hash))?;

        // Extract only the data we need before the tree guard is dropped
        let block_height = block.height;
        let evm_block_id = Some(BlockId::Hash(block.evm_block_hash.into()));

        let ema_snapshot = tree
            .get_ema_snapshot(&parent_block_hash)
            .ok_or_else(|| eyre!("EMA snapshot not found for block {:?}", parent_block_hash))?;
        let epoch_snapshot = tree
            .get_epoch_snapshot(&parent_block_hash)
            .ok_or_else(|| eyre!("Epoch snapshot not found for block {:?}", parent_block_hash))?;
        let commitment_snapshot =
            tree.get_commitment_snapshot(&parent_block_hash)
                .map_err(|e| {
                    eyre!(
                        "Failed to get commitment snapshot for block {:?}: {}",
                        parent_block_hash,
                        e
                    )
                })?;

        (
            canonical,
            block_height,
            tip_block_height,
            evm_block_id,
            commitment_snapshot,
            epoch_snapshot,
            ema_snapshot,
        )
    };

    let current_height = parent_block_height;
    let next_block_height = parent_block_height + 1;
    // Use the new block's timestamp for hardfork params, matching what the validator uses
    let current_timestamp = new_block_timestamp;
    // Lower anchor bound for an item type: its expiry window pulled in by the
    // migration-depth maturity margin, floored at genesis. Shared by data txs
    // and commitments so the two windows can't drift apart.
    let min_anchor_floor = |expiry_depth: u64| {
        current_height.saturating_sub(
            expiry_depth.saturating_sub(u64::from(ctx.config.consensus.block_migration_depth)),
        )
    };
    let min_anchor_height =
        min_anchor_floor(ctx.config.consensus.mempool.tx_anchor_expiry_depth.into());

    let max_anchor_height =
        current_height.saturating_sub(u64::from(ctx.config.consensus.block_migration_depth));

    // Commitments use a longer expiry window than data txs; keep the same
    // maturity upper bound (max_anchor_height).
    let commitment_min_anchor_height = min_anchor_floor(
        ctx.config
            .consensus
            .mempool
            .commitment_anchor_expiry_depth
            .into(),
    );

    let mut balances: HashMap<IrysAddress, U256> = HashMap::new();

    info!(
        block.height = parent_block_height,
        block.hash = ?parent_block_hash,
        "Starting mempool transaction selection"
    );

    // Collect confirmed commitment transactions from the parent ancestry to
    // avoid duplicates. Iterates every entry in `canonical` (all ancestors of the
    // parent) regardless of `ChainState` — matching the validator's by-hash
    // replay-dedup walk (`commitment_dedup::ancestor_commitment_tx_ids`). See the
    // rationale where `canonical` is built.
    for entry in canonical.iter() {
        let commitment_ledger = entry
            .header()
            .system_ledgers
            .iter()
            .find(|l| l.ledger_id == SystemLedger::Commitment as u32);
        if let Some(commitment_ledger) = commitment_ledger {
            for tx_id in &commitment_ledger.tx_ids.0 {
                confirmed_commitments.insert(*tx_id);
            }
        }
    }

    // Collect all stake and pledge commitments from mempool
    let mut sorted_commitments = mempool_state.sorted_commitments().await;

    // Sort all commitments according to our priority rules
    sorted_commitments.sort();

    // Filter out commitment transactions with versions below the hardfork minimum
    // Use the new block's timestamp to match what the validator enforces
    ctx.config
        .consensus
        .hardforks
        .retain_valid_commitment_versions(&mut sorted_commitments, new_block_timestamp);

    // `confirmed_commitments` (built from the canonical cache above) only reaches
    // ~block_tree_depth blocks back. A commitment included below that window is
    // pruned from the block tree yet may still sit inside its much longer
    // anchor-expiry window, so it stays selectable — and re-including it would
    // produce a block the producer's own validation rejects as a replay (see
    // `find_replayed_commitment`). Extend the dedup with the same durable
    // finalized-inclusion index the validator uses. That index is only
    // branch-invariant at or below the tip's reorg floor, so cap it at
    // `tip_height - block_tree_depth` — the exact floor the canonical cache
    // reaches down to — so the in-memory set and the finalized index meet with no
    // gap, even on a non-tip parent (anchoring at the parent instead would leave
    // the band `[parent - depth + 1, tip - depth]` uncovered). No over-skip: the
    // parent is canonical (StaleParent check) and sits within the cache
    // (`parent >= tip - depth`), so every height `<= tip - depth` is finalized AND
    // on the parent's own ancestry.
    if !sorted_commitments.is_empty() {
        let commitment_finalized_floor =
            tip_block_height.saturating_sub(ctx.config.consensus.block_tree_depth);
        ctx.db.view_eyre(|read_tx| -> eyre::Result<()> {
            for tx in &sorted_commitments {
                if !confirmed_commitments.contains(&tx.id())
                    && canonical_commitment_included_height(
                        read_tx,
                        &tx.id(),
                        commitment_finalized_floor,
                    )?
                    .is_some()
                {
                    confirmed_commitments.insert(tx.id());
                }
            }
            Ok(())
        })?;
    }

    balances.extend(
        helpers::fetch_balances_for_transactions(
            ctx.reth_adapter,
            parent_evm_block_id,
            &sorted_commitments,
        )
        .await?,
    );

    // Process sorted commitments
    // create a throw away commitment snapshot so we can simulate behaviour before including a commitment tx in returned txs
    let mut simulation_commitment_snapshot = commitment_snapshot.as_ref().clone();
    for tx in &sorted_commitments {
        if confirmed_commitments.contains(&tx.id()) {
            debug!(
                tx.id = ?tx.id(),
                tx.commitment_type = ?tx.commitment_type(),
                tx.signer = ?tx.signer(),
                "Skipping already confirmed commitment transaction"
            );
            continue;
        }

        // Full validation (fee, funding at parent block, value) before simulation
        if let Err(error) = validate_commitment_transaction(
            ctx.reth_adapter,
            &ctx.config.consensus,
            tx,
            parent_evm_block_id,
        )
        .await
        {
            tracing::warn!(
                tx.error = ?error,
                tx.id = ?tx.id(),
                tx.commitment_type = ?tx.commitment_type(),
                tx.signer = ?tx.signer(),
                "rejecting commitment tx"
            );
            continue;
        }

        if !crate::anchor_validation::validate_anchor_for_inclusion(
            ctx.block_tree,
            ctx.db,
            commitment_min_anchor_height,
            max_anchor_height,
            tx,
        )? {
            debug!(
                tx.id = ?tx.id(),
                tx.signer = ?tx.signer(),
                tx.commitment_type = ?tx.commitment_type(),
                tx.anchor = ?tx.anchor(),
                commitment_min_anchor_height = commitment_min_anchor_height,
                max_anchor_height = max_anchor_height,
                "Not promoting commitment tx - anchor validation failed"
            );
            continue;
        }

        // signer stake status check
        if matches!(tx.commitment_type(), CommitmentTypeV2::Stake) {
            let is_staked = parent_epoch_snapshot.is_staked(tx.signer());
            debug!(
                tx.id = ?tx.id(),
                tx.signer = ?tx.signer(),
                tx.is_staked = is_staked,
                "Checking stake status for commitment tx"
            );
            if is_staked {
                // if a signer has stake commitments in the mempool, but is already staked, we should ignore them
                debug!(
                    tx.id = ?tx.id(),
                    tx.signer = ?tx.signer(),
                    tx.commitment_type = ?tx.commitment_type(),
                    "Not promoting commitment tx - signer already staked"
                );
                continue;
            }
        }
        // simulation check
        {
            let simulation =
                simulation_commitment_snapshot.add_commitment(tx, &parent_epoch_snapshot);

            // skip commitments that would not be accepted
            if simulation != CommitmentSnapshotStatus::Accepted {
                warn!(
                    tx.commitment_type = ?tx.commitment_type(),
                    tx.id = ?tx.id(),
                    tx.simulation_status = ?simulation,
                    "Commitment tx rejected by simulation"
                );
                continue;
            }
        }

        trace!(
            tx.id = ?tx.id(),
            tx.signer = ?tx.signer(),
            tx.fee = ?tx.total_cost(),
            "Checking funding for commitment transaction"
        );
        if helpers::check_funding(
            tx,
            &balances,
            &mut unfunded_address,
            &mut fees_spent_per_address,
        ) {
            trace!(
                tx.id = ?tx.id(),
                tx.signer = ?tx.signer(),
                tx.fee = ?tx.total_cost(),
                tx.selected_count = commitment_tx.len() + 1,
                tx.max_commitments = max_commitments,
                "Commitment transaction passed funding check"
            );
        } else {
            trace!(
                tx.id = ?tx.id(),
                tx.signer = ?tx.signer(),
                tx.fee = ?tx.total_cost(),
                tx.validation_failed_reason = "insufficient_funds",
                "Commitment failed funding check"
            );
            continue;
        }

        debug!(
            tx.id = ?tx.id(),
            tx.commitment_type = ?tx.commitment_type(),
            tx.signer = ?tx.signer(),
            tx.fee = ?tx.total_cost(),
            tx.selected_count = commitment_tx.len() + 1,
            tx.max_commitments = max_commitments,
            "Adding commitment transaction to block"
        );

        commitment_tx.push(tx.clone());

        // if we have reached the maximum allowed number of commitment txs per block
        // do not push anymore
        if commitment_tx.len() >= max_commitments {
            break;
        }
    }

    // Log commitment selection summary
    if !commitment_tx.is_empty() {
        let (mut stakes, mut pledges, mut unpledges, mut unstakes, mut update_reward_addresses) =
            (0_usize, 0, 0, 0, 0);
        for tx in &commitment_tx {
            match tx.commitment_type() {
                CommitmentTypeV2::Stake => stakes += 1,
                CommitmentTypeV2::Pledge { .. } => pledges += 1,
                CommitmentTypeV2::Unpledge { .. } => unpledges += 1,
                CommitmentTypeV2::Unstake => unstakes += 1,
                CommitmentTypeV2::UpdateRewardAddress { .. } => update_reward_addresses += 1,
            }
        }
        info!(
            commitment_selection.selected_commitments = commitment_tx.len(),
            commitment_selection.stake_txs = stakes,
            commitment_selection.pledge_txs = pledges,
            commitment_selection.unpledge_txs = unpledges,
            commitment_selection.unstake_txs = unstakes,
            commitment_selection.update_reward_address_txs = update_reward_addresses,
            commitment_selection.max_allowed = max_commitments,
            "Completed commitment transaction selection"
        );
    }

    // Prepare data transactions for inclusion after commitments
    let mut submit_ledger_txs = get_pending_submit_ledger_txs(parent_block_hash, ctx).await?;
    let total_data_available = submit_ledger_txs.len();

    // Sort data transactions by fee (highest first) to maximize revenue
    // The miner will get proportionally higher rewards for higher term fee values
    submit_ledger_txs.sort_by(|a, b| {
        BoundedFee::cmp_fee_then_id((&a.user_fee(), &a.id), (&b.user_fee(), &b.id)).reverse()
    });

    // Apply block size constraint and funding checks to data transactions
    let mut submit_tx = Vec::new();
    let mut one_year_tx = Vec::new();
    let mut thirty_day_tx = Vec::new();
    let max_data_txs: usize = ctx
        .config
        .node_config
        .consensus_config()
        .mempool
        .max_data_txs_per_block
        .try_into()
        .expect("max_data_txs_per_block to fit into usize");
    let (chain_id, chunk_size, max_data_tx_chunks) = {
        let consensus = ctx.config.node_config.consensus_config();
        (
            consensus.chain_id,
            consensus.chunk_size,
            consensus.mempool.max_data_tx_chunks,
        )
    };

    balances.extend(
        helpers::fetch_balances_for_transactions(
            ctx.reth_adapter,
            parent_evm_block_id,
            &submit_ledger_txs,
        )
        .await?,
    );

    // Select data transactions in fee-priority order, respecting funding limits
    // and maximum transaction count per block
    let mut individually_unfunded_tx_ids: Vec<H256> = Vec::new();
    let mut pending_balances_cache: HashMap<IrysAddress, Option<U256>> = HashMap::new();
    for tx in submit_ledger_txs {
        // Validate fees based on ledger type
        let Ok(ledger) = irys_types::DataLedger::try_from(tx.ledger_id) else {
            debug!(
                tx.id = ?tx.id,
                tx.ledger_id = tx.ledger_id,
                "Skipping tx: invalid ledger ID"
            );
            continue;
        };

        // Never select a structurally-defective tx; consensus prevalidation would reject the
        // resulting block. Uses the same shared predicate as ingress and prevalidation
        // (`data_tx_structural_defect`) so block production can't drift from those gates.
        // Ingress already rejects these, so this is defense-in-depth.
        if let Some(defect) =
            data_tx_structural_defect(&tx, chain_id, chunk_size, max_data_tx_chunks)
        {
            debug!(
                tx.id = ?tx.id,
                tx.data_size = tx.data_size,
                ?defect,
                "Skipping tx: structural defect"
            );
            continue;
        }
        match ledger {
            irys_types::DataLedger::Publish => {
                // For Publish ledger, validate both term and perm fees
                // Calculate expected fees based on current EMA for the next block height
                let Ok(expected_term_fee) = ctx.config.required_term_fee_at(
                    ledger,
                    current_timestamp,
                    next_block_height,
                    tx.data_size,
                    parent_ema_snapshot.ema_for_public_pricing(),
                ) else {
                    debug!(
                        tx.id = ?tx.id,
                        tx.data_size = tx.data_size,
                        "Failed to calculate term fee"
                    );
                    continue;
                };

                let Ok(expected_perm_fee) = ctx.config.required_publish_perm_fee_at(
                    current_timestamp,
                    tx.data_size,
                    parent_ema_snapshot.ema_for_public_pricing(),
                    tx.term_fee.get(),
                    expected_term_fee,
                ) else {
                    debug!(
                        tx.id = ?tx.id,
                        tx.data_size = tx.data_size,
                        "Failed to calculate perm fee"
                    );
                    continue;
                };

                // Validate term fee
                if tx.term_fee < expected_term_fee {
                    debug!(
                        tx.id = ?tx.id,
                        tx.actual_term_fee = ?tx.term_fee,
                        tx.expected_term_fee = ?expected_term_fee,
                        "Skipping Publish tx: insufficient term_fee"
                    );
                    continue;
                }

                // Validate perm fee must be present for Publish ledger
                let Some(perm_fee) = tx.perm_fee else {
                    // Missing perm_fee for Publish ledger transaction is invalid
                    warn!(
                        tx.id = ?tx.id,
                        tx.signer = ?tx.signer,
                        "Invalid Publish tx: missing perm_fee"
                    );
                    // todo: add to list of invalid txs because all publish txs must have perm fee present
                    continue;
                };
                if perm_fee < expected_perm_fee.amount {
                    debug!(
                        tx.id = ?tx.id,
                        tx.actual_perm_fee = ?perm_fee,
                        tx.expected_perm_fee = ?expected_perm_fee.amount,
                        "Skipping Publish tx: insufficient perm_fee"
                    );
                    continue;
                }

                // Mirror API-only structural checks to filter gossip txs that would fail API validation
                if TermFeeCharges::new(tx.term_fee, &ctx.config.node_config.consensus_config())
                    .is_err()
                {
                    debug!(
                        tx.id = ?tx.id,
                        tx.term_fee = ?tx.term_fee,
                        "Skipping Publish tx: invalid term fee structure"
                    );
                    continue;
                }

                if ctx
                    .config
                    .ingress_proof_reward_pool_at(current_timestamp, tx.term_fee.get())
                    .and_then(|pool| PublishFeeCharges::new(perm_fee, pool))
                    .is_err()
                {
                    debug!(
                        tx.id = ?tx.id,
                        tx.perm_fee = ?perm_fee,
                        tx.term_fee = ?tx.term_fee,
                        "Skipping Publish tx: invalid perm fee structure"
                    );
                    continue;
                }
            }
            irys_types::DataLedger::Submit => {
                // Ingress rejects `ledger_id == Submit`, and block validation rejects it in
                // every ledger list (the Submit list requires `ledger_id == Publish`). Skip it,
                // so a tx that got past ingress cannot make this producer build an invalid block.
                warn!(
                    tx.id = ?tx.id,
                    tx.signer = ?tx.signer(),
                    "Skipping tx with ledger_id Submit: never valid in a block"
                );
                continue;
            }
            DataLedger::OneYear | DataLedger::ThirtyDay => {
                // Term-only ledgers: validate cascade is active, term fee, and fee structure
                let consensus = ctx.config.node_config.consensus_config();
                if !consensus
                    .hardforks
                    .cascade_for_epoch(&parent_epoch_snapshot)
                    .is_active()
                {
                    debug!(
                        tx.id = ?tx.id,
                        tx.ledger = ?ledger,
                        "Skipping term ledger tx - Cascade hardfork not active"
                    );
                    continue;
                }

                // Term-only ledgers must not carry a perm_fee AT ALL. The validator
                // (`block_validation` term-ledger prevalidation) and mempool ingress
                // (`data_txs.rs`) both reject any `perm_fee.is_some()`, so a `Some(0)`
                // accepted here would make the producer build a block every peer
                // rejects (producer-more-permissive-than-validator). Match `is_some()`
                // so the producer can never select such a tx. (NC-0042)
                if tx.perm_fee.is_some() {
                    debug!(
                        tx.id = ?tx.id,
                        tx.ledger = ?ledger,
                        "Skipping term ledger tx: has perm_fee"
                    );
                    continue;
                }

                // Validate term fee structure
                if TermFeeCharges::new(tx.term_fee, &consensus).is_err() {
                    debug!(
                        tx.id = ?tx.id,
                        tx.term_fee = ?tx.term_fee,
                        "Skipping term ledger tx: invalid term fee structure"
                    );
                    continue;
                }

                // Validate term fee amount against EMA pricing
                let Ok(expected_term_fee) = ctx.config.required_term_fee_at(
                    ledger,
                    current_timestamp,
                    next_block_height,
                    tx.data_size,
                    parent_ema_snapshot.ema_for_public_pricing(),
                ) else {
                    debug!(
                        tx.id = ?tx.id,
                        "Skipping term ledger tx: failed to calculate expected term fee"
                    );
                    continue;
                };
                if tx.term_fee < expected_term_fee {
                    debug!(
                        tx.id = ?tx.id,
                        tx.actual_term_fee = ?tx.term_fee,
                        tx.expected_term_fee = ?expected_term_fee,
                        "Skipping term ledger tx: insufficient term_fee"
                    );
                    continue;
                }
            }
        }

        if !crate::anchor_validation::validate_anchor_for_inclusion(
            ctx.block_tree,
            ctx.db,
            min_anchor_height,
            max_anchor_height,
            &tx,
        )? {
            debug!(
                tx.id = ?tx.id,
                tx.signer = ?tx.signer(),
                tx.anchor = ?tx.anchor,
                min_anchor_height = min_anchor_height,
                max_anchor_height = max_anchor_height,
                "Not promoting data tx - anchor validation failed"
            );
            continue;
        }

        trace!(
            tx.id = ?tx.id,
            tx.signer = ?tx.signer(),
            tx.fee = ?tx.total_cost(),
            "Checking funding for data transaction"
        );
        if helpers::check_funding(
            &tx,
            &balances,
            &mut unfunded_address,
            &mut fees_spent_per_address,
        ) {
            let total_selected = submit_tx.len() + one_year_tx.len() + thirty_day_tx.len();
            trace!(
                tx.id = ?tx.id,
                tx.signer = ?tx.signer(),
                tx.fee = ?tx.total_cost(),
                tx.selected_count = total_selected + 1,
                tx.max_data_txs = max_data_txs,
                "Data transaction passed funding check"
            );
            match ledger {
                DataLedger::Publish | DataLedger::Submit => submit_tx.push(tx),
                DataLedger::OneYear => one_year_tx.push(tx),
                DataLedger::ThirtyDay => thirty_day_tx.push(tx),
            }
            if submit_tx.len() + one_year_tx.len() + thirty_day_tx.len() >= max_data_txs {
                break;
            }
        } else {
            trace!(
                tx.id = ?tx.id,
                tx.signer = ?tx.signer(),
                tx.fee = ?tx.total_cost(),
                tx.validation_failed_reason = "insufficient_funds",
                "Data transaction failed funding check"
            );
            // Drop transactions that cannot cover their own fee on either the parent block or
            // the canonical+pending view (matching API ingress), so unfunded gossip txs do not
            // linger in the mempool until anchor expiry. Transactions that only failed due to
            // cumulative spend from earlier txs in the same block or a pending EVM funding
            // transfer are preserved.
            let balance_at_parent = balances
                .get(&tx.signer())
                .copied()
                .unwrap_or_else(U256::zero);
            if balance_at_parent < tx.total_cost() {
                let pending_balance =
                    *pending_balances_cache
                        .entry(tx.signer())
                        .or_insert_with(|| {
                            ctx.reth_adapter
                                .get_balance_irys_canonical_and_pending(tx.signer(), None)
                                .ok()
                        });
                if pending_balance.is_some_and(|bal| bal < tx.total_cost()) {
                    individually_unfunded_tx_ids.push(tx.id);
                }
            }
        }
    }

    if !individually_unfunded_tx_ids.is_empty() {
        debug!(
            dropped_count = individually_unfunded_tx_ids.len(),
            "Dropping individually unfunded data transactions from mempool"
        );
        mempool_state
            .remove_unfunded_submit_txs(&individually_unfunded_tx_ids)
            .await;
    }

    // note: publish txs are sorted internally by the get_publish_txs_and_proofs fn
    let publish_txs_and_proofs = get_publish_txs_and_proofs(
        ctx,
        &canonical,
        current_height,
        tip_block_height,
        current_timestamp,
        &parent_epoch_snapshot,
    )
    .await?;

    // Calculate total fees and log final summary
    let total_fee_collected: U256 = submit_tx
        .iter()
        .map(irys_types::IrysTransactionCommon::user_fee)
        .fold(U256::zero(), irys_types::U256::saturating_add)
        .saturating_add(
            commitment_tx
                .iter()
                .map(irys_types::IrysTransactionCommon::total_cost)
                .fold(U256::zero(), irys_types::U256::saturating_add),
        );

    info!(
        mempool_selected.commitment_txs = commitment_tx.len(),
        mempool_selected.data_txs = submit_tx.len(),
        mempool_selected.publish_txs = publish_txs_and_proofs.txs.len(),
        mempool_selected.total_fee_collected = ?total_fee_collected,
        mempool_selected.unfunded_addresses = unfunded_address.len(),
        "Mempool transaction selection completed"
    );

    // Check for high rejection rate.
    //
    // `total_available == 0` is ambiguous: either the mempool was genuinely
    // empty, or `sorted_commitments` / `all_valid_submit_ledgers_cloned`
    // returned empty under read-lock contention (best-effort during
    // shutdown — see their docstrings). The guard suppresses a misleading
    // 100% rejection warning during shutdown, at the cost of also missing
    // it on a genuinely-empty mempool. Acceptable: if the mempool is empty,
    // there is nothing to reject.
    let total_commitments_available = sorted_commitments.len();
    let total_available = total_commitments_available + total_data_available;
    let total_selected = commitment_tx.len() + submit_tx.len();

    const REJECTION_RATE_THRESHOLD: usize = 70;
    // `checked_div` yields `None` on an empty mempool (total_available == 0),
    // skipping the warning — nothing to reject when there's nothing available.
    if let Some(rejection_rate) =
        ((total_available - total_selected) * 100).checked_div(total_available)
        && rejection_rate > REJECTION_RATE_THRESHOLD
    {
        warn!(
            mempool_selected.rejection_rate = rejection_rate,
            mempool_selected.total_available = total_available,
            mempool_selected.total_selected = total_selected,
            mempool_selected.commitments_available = total_commitments_available,
            mempool_selected.commitments_selected = commitment_tx.len(),
            mempool_selected.data_available = total_data_available,
            mempool_selected.data_selected = submit_tx.len(),
            mempool_selected.unfunded_addresses = unfunded_address.len(),
            "High transaction rejection rate detected"
        );
    }

    // Return selected transactions grouped by type
    Ok(MempoolTxs {
        commitment_tx,
        submit_tx,
        one_year_tx,
        thirty_day_tx,
        publish_tx: publish_txs_and_proofs,
    })
}

#[tracing::instrument(level = "trace", skip_all, fields(canonical.len = canonical.len()))]
async fn get_publish_txs_and_proofs(
    ctx: &TxSelectionContext<'_>,
    canonical: &[BlockTreeEntry],
    current_height: u64,
    tip_block_height: u64,
    current_timestamp: UnixTimestamp,
    epoch_snapshot: &Arc<EpochSnapshot>,
) -> Result<PublishLedgerWithTxs, eyre::Error> {
    let mut publish_txs: Vec<DataTransactionHeader> = Vec::new();
    let mut publish_proofs: Vec<IngressProof> = Vec::new();
    // IMPORTANT: must be valid for THE HEIGHT WE ARE ABOUT TO PRODUCE
    let next_block_height = current_height + 1;
    // Parent of the block we're producing (`select_best_txs` truncates the
    // canonical chain at the parent, so it is the last entry). Bounds the §4b
    // expiry check to data as of the parent rather than this node's moving tip.
    let parent_block_header = canonical
        .last()
        .ok_or_eyre("canonical chain must contain the parent block")?
        .header();

    // only max anchor age is constrained for ingress proofs
    let min_ingress_proof_anchor_height =
        min_ingress_proof_anchor_height(next_block_height, ctx.config);

    {
        let (publish_txids, cached_data_roots) = ctx
            .db
            .view_cache_eyre(|tx| {
                let mut read_cursor = tx
                    .cursor_read::<IngressProofs>()
                    .map_err(|e| eyre!("Failed to create DB read cursor: {}", e))?;

                let walker = read_cursor
                    .walk(None)
                    .map_err(|e| eyre!("Failed to create DB read cursor walker: {}", e))?;

                let ingress_proofs = walker
                    .collect::<Result<HashMap<_, _>, _>>()
                    .map_err(|e| eyre!("Failed to collect ingress proofs from database: {}", e))?;

                let mut publish_txids: Vec<H256> = Vec::new();
                let mut cached_data_roots: HashMap<H256, CachedDataRoot> = HashMap::new();

                // Loop through all the data_roots with ingress proofs and find corresponding transaction ids
                for data_root in ingress_proofs.keys() {
                    let cached_data_root =
                        cached_data_root_by_data_root(tx, *data_root).map_err(|e| {
                            eyre!("Failed to read cached data root for {}: {}", data_root, e)
                        })?;
                    if let Some(cached_data_root) = cached_data_root {
                        let txids = cached_data_root.txid_set.clone();
                        trace!(tx.ids = ?txids, "Publish candidates");
                        publish_txids.extend(txids);
                        cached_data_roots.insert(*data_root, cached_data_root);
                    }
                }
                Ok((publish_txids, cached_data_roots))
            })
            .map_err(|e| eyre!("Failed to create DB transaction: {}", e))?;

        // Loop through all the pending tx to see which haven't been promoted
        let txs = get_data_txs(ctx, publish_txids.clone()).await?;

        // Note: get_data_tx_in_parallel_inner() read from both the mempool and
        //       db as publishing can happen to a tx that is no longer in the mempool
        // TODO: improve this
        let publish_txids_for_lookup = publish_txids.clone();
        let TxLookupResult {
            found: mut tx_headers,
            missing,
        } = get_data_tx_in_parallel_inner(
            publish_txids,
            |tx_ids| {
                let txs = txs.clone();
                let all_ids = publish_txids_for_lookup.clone();
                async move {
                    let lookup: HashMap<_, _> = all_ids.into_iter().zip(txs.into_iter()).collect();
                    Ok(tx_ids
                        .into_iter()
                        .map(|id| lookup.get(&id).cloned().flatten())
                        .collect())
                }
                .boxed()
            },
            ctx.db,
        )
        .await
        .map_err(|e| eyre!("Failed to fetch publish tx headers: {}", e))?;

        if !missing.is_empty() {
            warn!(
                missing.count = missing.len(),
                missing.txids = ?missing,
                "Skipping txids not found in mempool or DB (stale CachedDataRoot references)"
            );
            // The mempool prune removes a tx first, and the cache service
            // scrubs it from `txid_set` later on its own thread. Until the
            // scrub ends, the pruned txid is still a candidate. The prune
            // marks the tx invalid in the same write, so a missing txid that
            // the mempool knows as invalid is expected. Any other missing
            // txid is a stale reference, and this debug assert makes tests
            // that cause one hard-fail. Limit: a pruned txid whose scrub is
            // lost (the worker returned an error) also passes while the txid
            // stays in the mempool's bounded invalid-tx cache.
            if cfg!(debug_assertions) {
                let mut unexplained = Vec::new();
                for txid in &missing {
                    let status = ctx.mempool_state.mempool_data_tx_status(txid).await;
                    if !matches!(status, Some(TxKnownStatus::InvalidSeen)) {
                        unexplained.push(*txid);
                    }
                }
                debug_assert!(
                    unexplained.is_empty(),
                    "Stale txids found in publish candidate lookup — \
                     CachedDataRoot.txid_set contains txids not in mempool or DB: {:?}",
                    unexplained
                );
            }
        }

        // Same priority as the Submit ledger: highest fee first, then tx id.
        // The Publish cap below selects in this order.
        tx_headers.sort_by(|a, b| {
            BoundedFee::cmp_fee_then_id((&a.user_fee(), &a.id), (&b.user_fee(), &b.id)).reverse()
        });

        // Filter out any tx headers with the wrong data_size for this data_root
        tx_headers.retain(|tx| {
            cached_data_roots
                .get(&tx.data_root)
                .is_none_or(|cdr| !cdr.data_size_confirmed || tx.data_size == cdr.data_size)
        });

        // Reduce down the parent ancestry to the txs in the Submit ledger — the
        // fast-path prior-Submit gate for publish candidates. Iterates every
        // entry in `canonical` (all ancestors of the parent) regardless of
        // `ChainState`, matching the validator's by-hash inclusion walk; skipping
        // a transiently-`Validated` ancestor here would drop a genuine prior
        // Submit and make the producer promote a tx the validator rejects. A miss
        // still falls through to the content-verified `canonical_submit_height` DB
        // check below.
        let submit_txs_from_canonical = canonical.iter().fold(HashSet::new(), |mut acc, v| {
            acc.extend(v.header().data_ledgers[DataLedger::Submit].tx_ids.0.clone());
            acc
        });

        // NC-0042 §4b: the expired-Submit range is the same for every candidate,
        // so compute it once here and reuse it per-candidate via `submit_tx_expired`
        // (which then costs at most one canonical Submit-height read each). `None`
        // means nothing has expired as of this block → no candidate is filtered.
        let cascade_for_block = ctx
            .config
            .consensus
            .hardforks
            .cascade_for_block(current_timestamp);
        let expired_submit_range = crate::block_producer::ledger_expiry::expired_submit_range(
            next_block_height,
            epoch_snapshot,
            parent_block_header,
            cascade_for_block,
        )?;

        // Branch-correct "already promoted?" set. `DataTransactionHeader::
        // promoted_height` is node-local mempool state, set at block confirmation
        // within the reorg window and cleared only on reorg, so it is
        // branch-variant: under reorg replay it can read `None` for a tx already
        // promoted on the parent's branch, letting the producer re-select it and
        // mint a block validators reject with `TxFoundInMultipleBlocks`.
        // `resolve_promoted_on_branch` answers purely from the parent's ancestry
        // (by-hash over the reorg window, MBH-verified below the floor) — the same
        // branch-correct signal the validator's duplicate-inclusion walk uses, so
        // an honest producer cannot select a tx the validator will reject.
        let candidate_txids: Vec<IrysTransactionId> = tx_headers.iter().map(|tx| tx.id).collect();
        let promoted_on_branch = crate::block_producer::ledger_expiry::resolve_promoted_on_branch(
            &candidate_txids,
            parent_block_header.block_hash,
            next_block_height,
            ctx.config,
            ctx.block_tree,
            ctx.db,
        )?;

        // Sorted by priority above. Stop once the cap is full so later candidates
        // skip ingress-proof work. Ineligible candidates do not count, and
        // anything not selected stays eligible for a later block.
        let publish_cap = usize::try_from(ctx.config.consensus.mempool.max_publish_txs_per_block)
            .expect("max_publish_txs_per_block to fit into usize");

        for tx_header in &tx_headers {
            if publish_txs.len() >= publish_cap {
                info!(
                    publish_selection.selected = publish_txs.len(),
                    publish_selection.cap = publish_cap,
                    "Publish-ledger cap reached; remaining candidates stay eligible for a later block"
                );
                break;
            }
            debug!(
                "Processing publish candidate tx {} {:#?}",
                &tx_header.id, &tx_header
            );

            if promoted_on_branch.contains(&tx_header.id) {
                // Already promoted on the parent's branch — re-selecting it would
                // produce a block validators reject as a double-promotion.
                warn!(
                    tx.id = ?tx_header.id,
                    "Publish candidate is already promoted on the parent branch"
                );
                continue;
            }
            // check for previous submit inclusion in a parent block.
            // The Publish-targeting tx (ledger_id == Publish) can only have
            // gotten `included_height` set via Submit-ledger inclusion: term
            // ledgers (OneYear / ThirtyDay) reject `ledger_id == Publish` at
            // structural validation, so a `Some` from the canonical DB index
            // is sufficient evidence of prior Submit.
            //
            // Prior-Submit gate: live-tree candidates are in the canonical fold;
            // others must have a canonical (migrated) Submit inclusion. The §4b
            // expiry check below resolves the inclusion itself (branch-correct),
            // so we only need the gate's continue-on-missing side effect here.
            //
            // Cap the DB lookup at the tip's reorg floor: the fold already
            // covers the parent's ancestry down to the cache floor, so any
            // in-band (reorg-mutable) inclusion is answered from the fold and
            // the DB is only consulted for finalized, branch-invariant heights
            // — mirroring `commitment_finalized_floor` above and the validator's
            // strictly-below-walk-window cap (keep the cap forms in sync).
            if !submit_txs_from_canonical.contains(&tx_header.id) {
                let submit_finalized_floor =
                    tip_block_height.saturating_sub(ctx.config.consensus.block_tree_depth);
                match ctx.db.view_eyre(|tx| {
                    canonical_submit_height(tx, &tx_header.id, submit_finalized_floor)
                }) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        warn!(
                            tx.id = ?tx_header.id,
                            tx.data_root = ?tx_header.data_root,
                            "Unable to find previous submit inclusion for publish candidate"
                        );
                        continue;
                    }
                    Err(e) => {
                        // TODO(block-producer-errors): the validator path
                        // (`data_txs_are_valid`) classifies this `Err` as a
                        // node-fault and panics+restarts.  The producer here
                        // still warn+continues.  Resolve via the block-producer
                        // error-handling pass (tracked as a followup, F3).
                        crate::metrics::record_block_production_lookup_failed(
                            "publish_prior_submit",
                        );
                        warn!(
                            tx.id = ?tx_header.id,
                            tx.data_root = ?tx_header.data_root,
                            error = %e,
                            "canonical_submit_height failed for publish candidate; skipping"
                        );
                        continue;
                    }
                }
            }

            // NC-0042 §4b: drop publish candidates whose Submit-ledger storage has
            // expired as of the block we're producing. `submit_tx_expired` is the
            // per-candidate form of the expired-tx set that the refund pipeline
            // (Pipeline B) acts on, so "is this tx refunded?" and "may this tx be
            // promoted?" cannot diverge. A tx that is expired here is (or will be,
            // at the next epoch) perm-fee-refunded; promoting it would be a
            // same-block or cross-block double-pay.
            if let Some(range) = &expired_submit_range
                && crate::block_producer::ledger_expiry::submit_tx_expired(
                    tx_header.id,
                    range,
                    ctx.config,
                    ctx.block_index,
                    ctx.block_tree,
                    ctx.mempool_guard,
                    ctx.db,
                )
                .await?
            {
                warn!(
                    tx.id = ?tx_header.id,
                    tx.data_root = ?tx_header.data_root,
                    next_block_height,
                    "Submit-ledger storage expired; tx is non-promotable (would conflict with perm_fee refund) — see NC-0042",
                );
                continue;
            }

            // If it's not promoted, validate the proofs

            // Get all the proofs for this tx
            let stored_proofs = ctx
                .db
                .view_cache_eyre(|read_tx| {
                    ingress_proofs_by_data_root(read_tx, tx_header.data_root)
                })?
                .into_iter()
                .map(|(_root, cached_proof)| cached_proof);
            // External ingest rejects foreign-chain proofs, but direct or
            // pre-existing cache rows can bypass that path.
            let stored_proofs =
                same_chain_ingress_proofs(stored_proofs, ctx.config.consensus.chain_id);
            let non_expired =
                unexpired_ingress_proofs(stored_proofs, ctx.block_tree, ctx.db, ctx.config);
            // Dedup by signer address, keeping the first proof per address.
            let (all_proofs, dropped) = dedup_ingress_proofs_by_signer(non_expired);
            if dropped > 0 {
                warn!(
                    tx.id = ?tx_header.id,
                    tx.data_root = ?tx_header.data_root,
                    before = all_proofs.len() + dropped,
                    after = all_proofs.len(),
                    "Duplicate ingress proof signers detected for data root, deduplicating"
                );
            }

            // Check for minimum number of ingress proofs
            let number_of_ingress_proofs_total = required_ingress_proofs_total(
                &ctx.config.consensus.hardforks,
                current_timestamp,
                epoch_snapshot,
            );
            let proofs_per_tx = usize::from(number_of_ingress_proofs_total);

            if all_proofs.len() < proofs_per_tx {
                info!(
                    "Not promoting tx {} - insufficient proofs (got {} wanted {})",
                    &tx_header.id,
                    &all_proofs.len(),
                    proofs_per_tx
                );
                continue;
            }

            // Filter these ingress proofs by anchor validity.
            // note: data root lifecycle work includes code to handle ingress proofs we find as invalid
            let all_tx_proofs = anchor_valid_ingress_proofs(
                all_proofs,
                ctx.block_tree,
                ctx.db,
                min_ingress_proof_anchor_height,
            )?;

            // Extract IngressProofs for get_assigned_ingress_proofs API
            let proofs_only: Vec<IngressProof> =
                all_tx_proofs.iter().map(|c| c.proof.clone()).collect();

            // Get assigned and unassigned proofs using the existing utility function.
            let (assigned_proofs, assigned_miners) = match get_assigned_ingress_proofs(
                &proofs_only,
                tx_header,
                current_height,
                ctx.block_tree,
                ctx.db,
                ctx.config,
                epoch_snapshot,
            ) {
                Ok(result) => result,
                Err(e) => {
                    // TODO(block-producer-errors): same asymmetry as the
                    // `canonical_submit_height` call above — the validator
                    // path (`get_assigned_ingress_proofs`) classifies this `Err`
                    // as a node-fault and panics+restarts.  The producer here
                    // still warn+continues.  Resolve via the block-producer
                    // error-handling pass (tracked as a followup, F3).
                    crate::metrics::record_block_production_lookup_failed(
                        "assigned_ingress_proofs",
                    );
                    warn!(
                        tx.id = %tx_header.id,
                        data_root = %tx_header.data_root,
                        current_height,
                        error = %e,
                        "tx_selector.assigned_proofs_lookup_failed"
                    );
                    continue;
                }
            };

            // Calculate expected assigned proofs, clamping to available miners
            let number_of_ingress_proofs_from_assignees = ctx
                .config
                .number_of_ingress_proofs_from_assignees_at(current_timestamp);
            let configured_assigned_proofs = usize::from(number_of_ingress_proofs_from_assignees);
            let expected_assigned_proofs =
                clamped_assigned_requirement(configured_assigned_proofs, assigned_miners);
            if expected_assigned_proofs < configured_assigned_proofs {
                warn!(
                    "Clamping expected_assigned_proofs from {} to {} for tx {}",
                    configured_assigned_proofs, expected_assigned_proofs, &tx_header.id
                );
            }

            // Check if we have enough assigned proofs
            if assigned_proofs.len() < expected_assigned_proofs {
                info!(
                    "Not promoting tx {} - insufficient assigned proofs (got {} wanted {})",
                    &tx_header.id,
                    assigned_proofs.len(),
                    expected_assigned_proofs
                );
                continue;
            }

            // Separate assigned and unassigned proofs
            let assigned_proof_set: HashSet<_> = assigned_proofs
                .iter()
                .map(|p| &p.proof.0) // Use signature as unique identifier
                .collect();

            let unassigned_proofs: Vec<IngressProof> = all_tx_proofs
                .iter()
                .filter(|c| !assigned_proof_set.contains(&c.proof.proof.0))
                .filter(|c| {
                    // Filter out proofs from unstaked signers
                    epoch_snapshot.is_staked(c.address)
                })
                .map(|c| c.proof.clone())
                .collect();

            // Build the final proof list
            let mut final_proofs = Vec::new();

            // First, add assigned proofs up to the clamped total limit
            // Use all available assigned proofs, but don't exceed the clamped network total
            let assigned_to_use = std::cmp::min(assigned_proofs.len(), proofs_per_tx);
            final_proofs.extend_from_slice(&assigned_proofs[..assigned_to_use]);

            // Then fill remaining slots with unassigned proofs if needed
            let remaining_slots = proofs_per_tx - final_proofs.len();
            if remaining_slots > 0 {
                let unassigned_to_use = std::cmp::min(unassigned_proofs.len(), remaining_slots);
                final_proofs.extend_from_slice(&unassigned_proofs[..unassigned_to_use]);
            }

            // Final check - do we have enough total proofs (using clamped limit)?
            if final_proofs.len() < proofs_per_tx {
                info!(
                    "Not promoting tx {} - insufficient total proofs after assignment filtering (got {} wanted {})",
                    &tx_header.id,
                    final_proofs.len(),
                    proofs_per_tx
                );
                continue;
            }

            // Success - add this transaction and its proofs
            publish_txs.push(tx_header.clone());
            publish_proofs.extend(final_proofs.clone()); // Clone to avoid moving final_proofs

            info!(
                "Promoting tx {} with {} assigned proofs and {} total proofs",
                &tx_header.id,
                assigned_to_use, // Show actual assigned proofs used (capped by network limit)
                final_proofs.len()
            );
        }
    }

    let txs = &publish_txs.iter().map(|h| h.id).collect::<Vec<_>>();
    debug!(tx.ids = ?txs, "Publish transactions");

    debug!("Processing Publish transactions {:#?}", &publish_txs);

    Ok(PublishLedgerWithTxs {
        txs: publish_txs,
        proofs: if publish_proofs.is_empty() {
            None
        } else {
            Some(IngressProofsList::from(publish_proofs))
        },
    })
}

/// Returns all Submit ledger transactions that are pending inclusion in future blocks.
///
/// This function specifically filters the Submit ledger mempool to exclude transactions
/// that have already been included in recent canonical blocks within the anchor expiry
/// window. Unlike the general mempool filter, this focuses solely on Submit transactions.
///
/// # Algorithm
/// 1. Starts with all valid Submit ledger transactions from mempool
/// 2. Walks backwards through canonical chain within anchor expiry depth
/// 3. Removes Submit transactions that already exist in historical blocks
/// 4. Returns remaining pending Submit transactions
///
/// # Returns
/// A vector of `DataTransactionHeader` representing Submit ledger transactions
/// that are pending inclusion and have not been processed in recent blocks.
///
/// # Notes
/// - Only considers Submit ledger transactions (filters out Publish, etc.)
/// - Only examines blocks within the configured `anchor_expiry_depth`
async fn get_pending_submit_ledger_txs(
    parent_block_hash: BlockHash,
    ctx: &TxSelectionContext<'_>,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    // Start traversal from the parent block, not the canonical tip.
    // This ensures we only consider history up to the parent when building
    // on a non-tip parent, avoiding inclusion of post-parent transactions.
    let block_hash = parent_block_hash;
    let parent_entry =
        crate::block_tree_service::get_block_header(ctx.block_tree, ctx.db, block_hash, false)?
            .ok_or_else(|| eyre::eyre!("No block header found for parent hash {}", block_hash))?;
    let block_height = parent_entry.height;

    let mut block = parent_entry;

    // Calculate the minimum block height we need to check for transaction conflicts
    // Only transactions anchored within this depth window are considered valid
    let anchor_expiry_depth = ctx.config.consensus.mempool.tx_anchor_expiry_depth as u64;
    let min_anchor_height = block_height.saturating_sub(anchor_expiry_depth);

    // Start with mempool-resident Submit candidates, but exclude anything that has already been
    // confirmed or promoted. Those transactions stay in mempool state for reorg handling, but
    // they must not be offered back to block production.
    let mut pending_valid_submit_ledger_tx =
        ctx.mempool_state.all_valid_submit_ledgers_cloned().await;
    retain_unconfirmed_submit_candidates(&mut pending_valid_submit_ledger_tx);

    // Walk backwards through the canonical chain, removing Submit transactions
    // that have already been included in recent blocks within the anchor expiry window
    while block.height >= min_anchor_height {
        let block_data_tx_ids = block.get_data_ledger_tx_ids()?;

        // Remove term ledger transactions that already exist in this historical block
        // This prevents double-inclusion and ensures we only return truly pending transactions
        for ledger in [
            DataLedger::Submit,
            DataLedger::OneYear,
            DataLedger::ThirtyDay,
        ] {
            if let Some(txids) = block_data_tx_ids.get(&ledger) {
                for txid in txids.iter() {
                    pending_valid_submit_ledger_tx.remove(txid);
                }
            }
        }

        // Stop if we've reached the genesis block
        if block.height == 0 {
            break;
        }

        // Move to the parent block and continue the traversal backwards
        let parent_block = crate::block_tree_service::get_block_header(
            ctx.block_tree,
            ctx.db,
            block.previous_block_hash,
            false,
        )
        .map_err(|e| eyre::eyre!("block header lookup failed: {}", e))?
        .ok_or_else(|| {
            eyre::eyre!(
                "parent block header not found for hash {}",
                block.previous_block_hash
            )
        })?;

        block = parent_block;
    }

    // Return all remaining Submit transactions by consuming the map
    // These represent Submit transactions that are pending and haven't been included in any recent block
    Ok(pending_valid_submit_ledger_tx.into_values().collect())
}

async fn get_data_txs(
    ctx: &TxSelectionContext<'_>,
    txids: Vec<H256>,
) -> eyre::Result<Vec<Option<DataTransactionHeader>>> {
    // Batch mempool lookup: single READ lock for all txids
    let mempool_results = ctx
        .mempool_state
        .batch_valid_submit_ledger_tx_cloned(&txids)
        .await;

    // Single DB read transaction for all txids. Even mempool hits may need fresh
    // metadata (included/promoted heights) from DB because confirmation metadata
    // is written to DB first, while mempool updates arrive asynchronously via a
    // queued BlockConfirmed message.
    let db_results: Vec<Result<Option<DataTransactionHeader>, _>> = ctx
        .db
        .view(|read_tx| {
            txids
                .iter()
                .map(|tx_id| tx_header_by_txid(read_tx, tx_id))
                .collect::<Vec<_>>()
        })
        .map_err(|e| {
            warn!("Failed to open DB read transaction: {}", e);
            eyre::eyre!("Failed to open DB read transaction: {}", e)
        })?;

    let mut found_txs: Vec<Option<DataTransactionHeader>> = Vec::with_capacity(txids.len());
    for ((tx_id, mempool_result), db_result) in txids.iter().zip(mempool_results).zip(db_results) {
        let db_header = match db_result {
            Ok(header) => header,
            Err(e) => {
                warn!("DB error reading tx {}: {}", tx_id, e);
                return Err(eyre::eyre!("DB error reading tx {}: {}", tx_id, e));
            }
        };

        match (mempool_result, db_header) {
            (Some(mut mempool_header), Some(db_header)) => {
                trace!("Got tx {} from mempool; overlaying DB metadata", tx_id);
                let merged = mempool_header.metadata().merge(db_header.metadata());
                mempool_header.set_metadata(merged);
                found_txs.push(Some(mempool_header));
            }
            (Some(mempool_header), None) => {
                trace!("Got tx {} from mempool", tx_id);
                found_txs.push(Some(mempool_header));
            }
            (None, Some(db_header)) => {
                trace!("Got tx {} from DB", tx_id);
                found_txs.push(Some(db_header));
            }
            (None, None) => {
                debug!("Tx {} not found in DB", tx_id);
                found_txs.push(None);
            }
        }
    }

    Ok(found_txs)
}

fn retain_unconfirmed_submit_candidates(
    pending_valid_submit_ledger_tx: &mut HashMap<H256, DataTransactionHeader>,
) {
    pending_valid_submit_ledger_tx
        .retain(|_, tx| tx.metadata().included_height.is_none() && tx.promoted_height().is_none());
}
