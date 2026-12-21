use irys_database::DatabaseProvider;
use irys_domain::{
    BlockIndex, BlockTreeReadGuard, CommitmentSnapshot, EpochSnapshot, HardforkConfigExt as _,
};
use irys_reth::shadow_tx::{
    BalanceDecrement, BalanceIncrement, BlockRewardIncrement, ShadowTransaction, TransactionPacket,
    UnstakeDebit,
};
use irys_types::{
    BoundedFee, CommitmentTransaction, Config, ConsensusConfig, DataLedger, DataTransactionHeader,
    DataTransactionLedger, H256, IngressProofsList, IrysAddress, IrysBlockHeader, U256,
    UnixTimestamp,
    hardfork_config::Activation,
    transaction::fee_distribution::{PublishFeeCharges, TermFeeCharges},
};
use reth::revm::primitives::ruint::Uint;
use std::collections::{BTreeMap, BTreeSet};
use tracing::Instrument as _;

use crate::block_producer::ledger_expiry::{self, LedgerExpiryBalanceDelta, LedgerExpiryError};
use crate::block_producer::{UnpledgeRefundEvent, UnstakeRefundEvent};
use crate::commitment_refunds::{self, CommitmentRefundError};
use crate::ingress_proof_coverage::coverage_rewards;
use crate::mempool_guard::MempoolReadGuard;

/// Typed error for shadow-transaction generation.
///
/// Distinguishes between failure modes so the validator can route each
/// to the correct `ValidationResult`:
///
/// - `SnapshotInvariant` → local snapshot/state inconsistency. Retry won't
///   heal. Validator-side: node fault (panic + supervisor restart).
///   Producer-side: code bug or corrupt local state.
/// - `TreasuryArithmetic` → treasury under/overflow whose operand is
///   peer-supplied (e.g. `tx.term_fee`, `tx.perm_fee`, `block.reward_amount`,
///   the aggregated ingress-proof reward derived from publish-ledger tx
///   fees, or the block reward's treasury share derived from the block's
///   height, timestamp and PoA kind). The running `treasury_balance` at the point of operation MAY
///   have been mutated earlier in the iterator by snapshot-derived
///   deductions, but those inputs are deterministic from canonical state,
///   so every honest validator with the same parent reaches the same
///   running balance — an over/underflow here means the peer's block is
///   structurally bad on every validator, not that our state diverged.
///   Validator-side: consensus rejection. Producer-side: code bug in our
///   own fee calc.
/// - `SnapshotTreasuryUnderflow` → treasury underflow where the deduction
///   amount is itself derived from a local snapshot (expired-ledger payout
///   or commitment-refund). INVARIANT: constructed only by
///   `deduct_from_treasury_for_payout`, never on a peer-supplied operand.
///   Two honest nodes cannot disagree on treasury balance, so an underflow
///   on a snapshot-derived amount means our snapshot disagrees with the
///   inherited treasury balance. Validator-side: node fault (loud restart
///   beats silent canonical-fork). Producer-side: code bug or corrupt
///   local state.
/// - `Structural` → per-tx structural error (e.g. publish-ledger tx missing
///   `perm_fee`, or fee-distribution constructors rejecting peer-supplied
///   values). Always peer-attributable → consensus rejection.
#[derive(Debug, thiserror::Error)]
pub enum ShadowTxGenError {
    /// Local snapshot/state invariant violation. Retry won't heal.
    /// Validator-side: node fault → panic + supervisor restart.
    /// Producer-side: code bug or corrupt state.
    #[error("snapshot invariant violation: {0}")]
    SnapshotInvariant(String),

    /// Treasury arithmetic under/overflow on a peer-supplied operand
    /// (publish-ledger ingress-proof reward, term/perm-fee accumulation,
    /// block reward and its treasury share). The running balance at this site is deterministic
    /// from canonical, so an underflow means the peer's block is
    /// structurally bad on every honest validator.
    /// Validator-side: consensus rejection.
    /// Producer-side: code bug in our fee calc.
    #[error("treasury arithmetic: {0}")]
    TreasuryArithmetic(String),

    /// Treasury underflow where the deduction amount is itself derived
    /// from a local snapshot (expired-ledger payout or commitment-refund).
    /// INVARIANT: constructed only by `deduct_from_treasury_for_payout`;
    /// never on a peer-supplied operand. Two honest nodes cannot disagree
    /// on treasury balance, so an underflow on a snapshot-derived amount
    /// means our local snapshot disagrees with the inherited treasury.
    /// Validator-side: node fault (loud restart over silent
    /// canonical-fork). Producer-side: code bug or corrupt local state.
    #[error("snapshot treasury underflow: {0}")]
    SnapshotTreasuryUnderflow(String),

    /// Per-tx structural error (e.g. publish-ledger tx missing perm_fee).
    /// Validator-side: consensus rejection. Producer-side: bad input.
    #[error("structural: {0}")]
    Structural(String),
}

// The block producer maps `ShadowTxGenError` into `BlockProductionError`
// by variant (`classify_shadow_tx_error`). Call sites that return
// `eyre::Result` use the blanket `From<E: std::error::Error + Send + Sync +
// 'static>` impl on `eyre::Report`, so `?` lifts `ShadowTxGenError`
// automatically — no explicit `From` needed (and adding one would conflict
// with the blanket impl).

/// Local `Result` alias for this module.
type Result<T> = std::result::Result<T, ShadowTxGenError>;

/// Structure holding publish ledger transactions with their proofs
#[derive(Debug, Clone, Default)]
pub struct PublishLedgerWithTxs {
    pub txs: Vec<DataTransactionHeader>,
    pub proofs: Option<IngressProofsList>,
    pub submit_start_offsets: Vec<u64>,
    pub recovered_signers: Vec<Vec<IrysAddress>>,
}

#[derive(Debug, PartialEq)]
pub struct ShadowMetadata {
    pub shadow_tx: ShadowTransaction,
    pub transaction_fee: u128,
}

/// Epoch-boundary inputs to shadow-tx generation (expired ledger fee payouts/refunds
/// and commitment unpledge/unstake refunds), computed identically by block production
/// and block validation.
#[derive(Debug, Default)]
pub struct EpochShadowPrep {
    pub expired_ledger_fees: LedgerExpiryBalanceDelta,
    pub commitment_refund_events: Vec<UnpledgeRefundEvent>,
    pub unstake_refund_events: Vec<UnstakeRefundEvent>,
}

/// Typed error for [`prepare_epoch_shadow_inputs`], preserving distinct
/// producer-side (`TxSelectorError`) and validator-side (`ValidationError`) routing.
#[derive(Debug)]
pub enum EpochShadowPrepError {
    LedgerExpiry(LedgerExpiryError),
    CommitmentRefund(CommitmentRefundError),
}

/// Prepares the epoch-only shadow-tx inputs (expired ledger fees and commitment
/// refunds). For non-epoch blocks returns an empty [`EpochShadowPrep`].
#[expect(clippy::too_many_arguments)]
pub async fn prepare_epoch_shadow_inputs(
    is_epoch_block: bool,
    parent_epoch_snapshot: &EpochSnapshot,
    parent_commitment_snapshot: &CommitmentSnapshot,
    prev_block_header: &IrysBlockHeader,
    block_height: u64,
    block_timestamp_secs: UnixTimestamp,
    config: &Config,
    block_index: &BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
    ledger_total_chunks: impl Fn(DataLedger) -> u64,
) -> std::result::Result<EpochShadowPrep, EpochShadowPrepError> {
    if !is_epoch_block {
        return Ok(EpochShadowPrep::default());
    }

    // Gate for the write-window exclusion: THIS block's own Cascade status —
    // the same value `perform_epoch_tasks` reads to gate `touch_active_ledger_slots`.
    // Must NOT be `cascade_for_epoch`, which lags by an epoch at activation.
    let cascade_for_block = config
        .consensus
        .hardforks
        .cascade_for_block(block_timestamp_secs);
    let cascade_for_epoch = config
        .consensus
        .hardforks
        .cascade_for_epoch(parent_epoch_snapshot);

    let expired_ledger_fees = ledger_expiry::calculate_all_expired_ledger_fees(
        parent_epoch_snapshot,
        prev_block_header,
        block_height,
        config,
        block_index,
        block_tree_guard,
        mempool_guard,
        db,
        cascade_for_block,
        cascade_for_epoch,
        ledger_total_chunks,
    )
    .in_current_span()
    .await
    .map_err(EpochShadowPrepError::LedgerExpiry)?;

    let commitment_refund_events = commitment_refunds::derive_unpledge_refunds_from_snapshot(
        parent_commitment_snapshot,
        &config.consensus,
    )
    .map_err(EpochShadowPrepError::CommitmentRefund)?;

    let unstake_refund_events = commitment_refunds::derive_unstake_refunds_from_snapshot(
        parent_commitment_snapshot,
        &config.consensus,
    )
    .map_err(EpochShadowPrepError::CommitmentRefund)?;

    Ok(EpochShadowPrep {
        expired_ledger_fees,
        commitment_refund_events,
        unstake_refund_events,
    })
}

/// All inputs required to deterministically derive a block's shadow transactions
/// and resulting treasury balance.
pub struct ShadowTxInput<'a> {
    pub block_height: u64,
    pub reward_amount: U256,
    /// Part of the block's reward-curve amount that goes to the treasury
    /// instead of the miner.
    pub treasury_reward_share: U256,
    /// The block's own timestamp. The ingress proof reward pool of a Publish tx
    /// included in this block is taken at it, as block validation does.
    pub block_timestamp_secs: UnixTimestamp,
    pub solution_hash: H256,
    pub config: &'a ConsensusConfig,
    pub commitment_txs: &'a [CommitmentTransaction],
    pub submit_txs: &'a [DataTransactionHeader],
    pub one_year_txs: &'a [DataTransactionHeader],
    pub thirty_day_txs: &'a [DataTransactionHeader],
    pub publish_ledger: &'a PublishLedgerWithTxs,
    pub initial_treasury_balance: U256,
    pub ledger_expiry_balance_delta: &'a LedgerExpiryBalanceDelta,
    pub refund_events: &'a [UnpledgeRefundEvent],
    pub unstake_refund_events: &'a [UnstakeRefundEvent],
    pub epoch_snapshot: &'a EpochSnapshot,
}

/// Deterministic output of [`generate_shadow_transactions`].
pub struct GeneratedShadowTxs {
    pub shadow_txs: Vec<ShadowMetadata>,
    pub treasury_balance: U256,
}

/// Deterministically generates all shadow transactions for a block and computes
/// the resulting treasury balance.
///
/// Phase order (consensus-pinned — DO NOT REORDER):
/// 1. Header (`BlockReward` + `treasury_reward_share` credit)
/// 2. Commitments (`Stake`/`Pledge`/`Unpledge`/`UnstakeDebit`/`UpdateRewardAddress`)
/// 3. Submit ledger (`StorageFees` + term/perm treasury credits)
/// 4. Term-only ledgers: `OneYear`, then `ThirtyDay` (`StorageFees` + term treasury credits)
/// 5. Expired ledger fees: `TermFeeReward` (sorted by address), then `PermFeeRefund`
/// 6. Publish ledger: `IngressProofReward` (aggregated and sorted by reward address)
/// 7. Commitment refunds (epoch-only): `UnpledgeRefund`, then `UnstakeRefund`
#[tracing::instrument(level = "trace", skip_all, err)]
pub fn generate_shadow_transactions(input: &ShadowTxInput<'_>) -> Result<GeneratedShadowTxs> {
    let aggregated_rewards = validate_and_prepare_publish_rewards(input)?;
    generate_shadow_transactions_with_rewards(input, aggregated_rewards)
}

/// Runs the pre-generation defence-in-depth refund/publish overlap check and
/// aggregates publish-ledger ingress proof rewards.
fn validate_and_prepare_publish_rewards(
    input: &ShadowTxInput<'_>,
) -> Result<BTreeMap<IrysAddress, (RewardAmount, RollingHash)>> {
    // Defence-in-depth: no publish-ledger tx may also have a perm_fee refund
    // scheduled (promoted transactions must not receive refunds). The canonical
    // validator check lives in `block_validation.rs` (NC-0042 §4c); this guard
    // protects non-validation callers and tests.
    for tx in &input.publish_ledger.txs {
        for (refund_tx_id, _, _) in &input.ledger_expiry_balance_delta.user_perm_fee_refunds {
            if tx.id == *refund_tx_id {
                return Err(ShadowTxGenError::SnapshotInvariant(format!(
                    "Transaction {} is in publish ledger but also has a perm_fee refund scheduled. \
                    Promoted transactions should not receive refunds.",
                    tx.id
                )));
            }
        }
    }

    tracing::debug!(
        "ShadowTxGenerator initialized with {} miner fee increments and {} user refund addresses",
        input
            .ledger_expiry_balance_delta
            .reward_balance_increment
            .len(),
        input
            .ledger_expiry_balance_delta
            .user_perm_fee_refunds
            .len()
    );

    accumulate_ingress_rewards(
        input.publish_ledger,
        input.config,
        input.block_timestamp_secs,
        input.epoch_snapshot,
        &input.publish_ledger.recovered_signers,
    )
}

fn generate_shadow_transactions_with_rewards(
    input: &ShadowTxInput<'_>,
    aggregated_rewards: BTreeMap<IrysAddress, (RewardAmount, RollingHash)>,
) -> Result<GeneratedShadowTxs> {
    // True from Delta, at the block's own timestamp. The inclusion treasury credit
    // for a Publish tx is then the full `perm_fee`, because promotion pays the
    // ingress proof rewards out of the treasury and a refund pays back the full
    // `perm_fee`.
    let credit_full_perm_fee = matches!(
        input
            .config
            .hardforks
            .delta_for_block(input.block_timestamp_secs),
        Activation::Active(_)
    );
    let solution_hash = input.solution_hash;
    let mut treasury_balance = input.initial_treasury_balance;
    let mut shadow_txs = Vec::with_capacity(
        1 + input.commitment_txs.len()
            + input.submit_txs.len()
            + input.one_year_txs.len()
            + input.thirty_day_txs.len()
            + input
                .ledger_expiry_balance_delta
                .reward_balance_increment
                .len()
            + input
                .ledger_expiry_balance_delta
                .user_perm_fee_refunds
                .len()
            + aggregated_rewards.len()
            + input.refund_events.len()
            + input.unstake_refund_events.len(),
    );

    // Local helpers for checked treasury updates with exact error classification.
    let add_treasury = |balance: &mut U256, amount: U256, msg: &str| -> Result<()> {
        *balance = balance
            .checked_add(amount)
            .ok_or_else(|| ShadowTxGenError::TreasuryArithmetic(msg.to_string()))?;
        Ok(())
    };
    // Snapshot-derived payouts (expired ledger rewards/refunds, commitment refunds):
    // two honest nodes cannot disagree on treasury balance, so underflow is a node fault.
    let deduct_snapshot_payout = |balance: &mut U256, amount: U256| -> Result<()> {
        *balance = balance.checked_sub(amount).ok_or_else(|| {
            ShadowTxGenError::SnapshotTreasuryUnderflow(format!(
                "Treasury balance underflow: cannot pay {} from balance {}",
                amount, *balance
            ))
        })?;
        Ok(())
    };

    // 1. Header: miner gets `reward_amount` via EVM; treasury share stays on CL treasury.
    add_treasury(
        &mut treasury_balance,
        input.treasury_reward_share,
        "Treasury balance overflow when adding block reward treasury share",
    )?;
    shadow_txs.push(ShadowMetadata {
        shadow_tx: ShadowTransaction::new_v1(
            TransactionPacket::BlockReward(BlockRewardIncrement {
                amount: input.reward_amount.into(),
            }),
            solution_hash.into(),
        ),
        transaction_fee: 0,
    });

    // 2. Commitments
    for tx in input.commitment_txs {
        let delta = tx.treasury_delta();
        if !delta.is_zero() {
            add_treasury(
                &mut treasury_balance,
                delta,
                "Treasury balance overflow when adding commitment value",
            )?;
        }
        shadow_txs.push(commitment_shadow_tx(tx, solution_hash));
    }

    // 3. Submit ledger
    for tx in input.submit_txs {
        let term_charges = TermFeeCharges::new(tx.term_fee, input.config)
            .map_err(|e| ShadowTxGenError::Structural(e.to_string()))?;
        let perm_charges = tx
            .perm_fee
            .map(|perm_fee| {
                input
                    .config
                    .ingress_proof_reward_pool_at(input.block_timestamp_secs, tx.term_fee.get())
                    .and_then(|pool| PublishFeeCharges::new(perm_fee, pool))
                    .map_err(|e| ShadowTxGenError::Structural(e.to_string()))
            })
            .transpose()?;

        shadow_txs.push(storage_fee_shadow_tx(tx, &term_charges, solution_hash)?);
        add_treasury(
            &mut treasury_balance,
            term_charges.term_fee_treasury,
            "Treasury balance overflow when adding term fee treasury",
        )?;
        if let Some(ref charges) = perm_charges {
            let perm_fee_credit = if credit_full_perm_fee {
                // Equals `tx.perm_fee`: `PublishFeeCharges` splits it into these two parts.
                charges.perm_fee_treasury + charges.ingress_proof_reward
            } else {
                charges.perm_fee_treasury
            };
            add_treasury(
                &mut treasury_balance,
                perm_fee_credit,
                "Treasury balance overflow when adding perm fee treasury",
            )?;
        }
    }

    // 4. Term-only ledgers (OneYear first, then ThirtyDay; no perm_fee)
    for tx in input.one_year_txs.iter().chain(input.thirty_day_txs) {
        let term_charges = TermFeeCharges::new(tx.term_fee, input.config)
            .map_err(|e| ShadowTxGenError::Structural(e.to_string()))?;
        shadow_txs.push(storage_fee_shadow_tx(tx, &term_charges, solution_hash)?);
        add_treasury(
            &mut treasury_balance,
            term_charges.term_fee_treasury,
            "Treasury balance overflow when adding term fee treasury",
        )?;
    }

    // 5. Expired ledger fees: miner rewards first, then user perm_fee refunds
    for (address, (amount, rolling_hash)) in
        &input.ledger_expiry_balance_delta.reward_balance_increment
    {
        let u256_amount = U256::from(Uint::from_le_bytes(amount.to_le_bytes()));
        deduct_snapshot_payout(&mut treasury_balance, u256_amount)?;
        shadow_txs.push(balance_increment_shadow_tx(
            TransactionPacket::TermFeeReward,
            Uint::from_le_bytes(amount.to_le_bytes()),
            *address,
            H256::from(rolling_hash.to_bytes()),
            solution_hash,
        ));
    }

    tracing::debug!(
        "Processing {} user perm fee refunds",
        input
            .ledger_expiry_balance_delta
            .user_perm_fee_refunds
            .len()
    );
    for (tx_id, refund_amount, user_address) in
        &input.ledger_expiry_balance_delta.user_perm_fee_refunds
    {
        let u256_amount = U256::from(Uint::from_le_bytes(refund_amount.to_le_bytes()));
        deduct_snapshot_payout(&mut treasury_balance, u256_amount)?;
        shadow_txs.push(balance_increment_shadow_tx(
            TransactionPacket::PermFeeRefund,
            Uint::from_le_bytes(refund_amount.to_le_bytes()),
            *user_address,
            *tx_id,
            solution_hash,
        ));
    }

    // 6. Publish ledger: aggregated ingress proof rewards (BTreeMap order = sorted by address)
    for (address, (reward_amount, rolling_hash)) in aggregated_rewards {
        let total_amount = reward_amount.into_inner();
        let irys_ref = H256::from(rolling_hash.to_bytes());
        // Deduct ingress proof reward from treasury. The deduction amount is
        // peer-derived (aggregated from publish-ledger tx fees), so an underflow
        // here is peer-attributable (`TreasuryArithmetic`, consensus rejection)
        // rather than a node fault — prevents a single crafted epoch block from
        // crashing every validator simultaneously.
        let prior_balance = treasury_balance;
        treasury_balance = treasury_balance.checked_sub(total_amount).ok_or_else(|| {
            ShadowTxGenError::TreasuryArithmetic(format!(
                "ingress proof reward underflow at block_height {}: \
                 cannot pay {} from balance {} (irys_ref {})",
                input.block_height,
                total_amount,
                prior_balance,
                reth::revm::primitives::FixedBytes::<32>::from(irys_ref),
            ))
        })?;
        shadow_txs.push(balance_increment_shadow_tx(
            TransactionPacket::IngressProofReward,
            Uint::from_le_bytes(total_amount.to_le_bytes()),
            address,
            irys_ref,
            solution_hash,
        ));
    }

    // 7. Commitment refunds (epoch-only): unpledge refunds first, then unstake refunds
    for event in input.refund_events.iter().copied() {
        deduct_snapshot_payout(&mut treasury_balance, event.amount)?;
        shadow_txs.push(balance_increment_shadow_tx(
            TransactionPacket::UnpledgeRefund,
            event.amount.into(),
            event.account,
            event.irys_ref_txid,
            solution_hash,
        ));
    }
    for event in input.unstake_refund_events.iter().copied() {
        deduct_snapshot_payout(&mut treasury_balance, event.amount)?;
        shadow_txs.push(balance_increment_shadow_tx(
            TransactionPacket::UnstakeRefund,
            event.amount.into(),
            event.account,
            event.irys_ref_txid,
            solution_hash,
        ));
    }

    Ok(GeneratedShadowTxs {
        shadow_txs,
        treasury_balance,
    })
}

fn balance_increment_shadow_tx(
    wrap: fn(BalanceIncrement) -> TransactionPacket,
    amount: Uint<256, 4>,
    target: IrysAddress,
    irys_ref: H256,
    solution_hash: H256,
) -> ShadowMetadata {
    ShadowMetadata {
        shadow_tx: ShadowTransaction::new_v1(
            wrap(BalanceIncrement {
                amount,
                target: target.into(),
                irys_ref: irys_ref.into(),
            }),
            solution_hash.into(),
        ),
        transaction_fee: 0,
    }
}

/// Processed on block inclusion (different fees applied immediately to the user for having the tx included).
fn commitment_shadow_tx(tx: &CommitmentTransaction, solution_hash: H256) -> ShadowMetadata {
    let packet = match tx.commitment_type() {
        irys_types::CommitmentTypeV2::Stake => TransactionPacket::Stake(BalanceDecrement {
            amount: tx.value().into(),
            target: tx.signer().into(),
            irys_ref: tx.id().into(),
        }),
        irys_types::CommitmentTypeV2::Pledge { .. } => {
            TransactionPacket::Pledge(BalanceDecrement {
                amount: tx.value().into(),
                target: tx.signer().into(),
                irys_ref: tx.id().into(),
            })
        }
        // Inclusion-time behavior for unpledge/unstake/update-reward-address:
        // fee-only via priority fee; no treasury movement here.
        irys_types::CommitmentTypeV2::Unpledge { .. } => {
            TransactionPacket::Unpledge(irys_reth::shadow_tx::UnpledgeDebit {
                target: tx.signer().into(),
                irys_ref: tx.id().into(),
            })
        }
        irys_types::CommitmentTypeV2::Unstake => TransactionPacket::UnstakeDebit(UnstakeDebit {
            target: tx.signer().into(),
            irys_ref: tx.id().into(),
        }),
        irys_types::CommitmentTypeV2::UpdateRewardAddress { new_reward_address } => {
            TransactionPacket::UpdateRewardAddress(irys_reth::shadow_tx::UpdateRewardAddressDebit {
                target: tx.signer().into(),
                irys_ref: tx.id().into(),
                new_reward_address: new_reward_address.into(),
            })
        }
    };
    ShadowMetadata {
        shadow_tx: ShadowTransaction::new_v1(packet, solution_hash.into()),
        transaction_fee: tx.fee() as u128,
    }
}

/// Creates a `StorageFees` shadow transaction for a Submit or term-only ledger tx.
fn storage_fee_shadow_tx(
    tx: &DataTransactionHeader,
    term_charges: &TermFeeCharges,
    solution_hash: H256,
) -> Result<ShadowMetadata> {
    // Amount deducted and sent to treasury: term_fee_treasury (95% of term_fee)
    // plus perm_fee (if present). The block producer reward (5% of term_fee)
    // is paid separately via transaction_fee (EVM priority fee).
    let treasury_amount = term_charges
        .term_fee_treasury
        .saturating_add(tx.perm_fee.unwrap_or(BoundedFee::zero()).get());

    Ok(ShadowMetadata {
        shadow_tx: ShadowTransaction::new_v1(
            TransactionPacket::StorageFees(BalanceDecrement {
                amount: Uint::from_le_bytes(treasury_amount.to_le_bytes()),
                target: tx.signer.into(),
                irys_ref: tx.id.into(),
            }),
            solution_hash.into(),
        ),
        transaction_fee: term_charges.block_producer_reward.try_into().map_err(|_| {
            ShadowTxGenError::TreasuryArithmetic(
                "Block producer reward exceeds u128 max".to_string(),
            )
        })?,
    })
}

fn accumulate_ingress_rewards(
    publish_ledger: &PublishLedgerWithTxs,
    config: &ConsensusConfig,
    block_timestamp_secs: UnixTimestamp,
    epoch_snapshot: &EpochSnapshot,
    recovered_signers: &[Vec<IrysAddress>],
) -> Result<BTreeMap<IrysAddress, (RewardAmount, RollingHash)>> {
    if publish_ledger.submit_start_offsets.len() != publish_ledger.txs.len() {
        return Err(ShadowTxGenError::Structural(format!(
            "publish ledger has {} transactions but {} Submit start offsets",
            publish_ledger.txs.len(),
            publish_ledger.submit_start_offsets.len(),
        )));
    }

    // Required ingress proofs per Publish tx, taken at the block's own
    // timestamp and clamped to the parent epoch's active stakes.
    let required_count = crate::block_validation::required_ingress_proofs_total(
        &config.hardforks,
        block_timestamp_secs,
        epoch_snapshot,
    );
    let mut rewards_map: BTreeMap<IrysAddress, (RewardAmount, RollingHash)> = BTreeMap::new();

    // The producer and validators must interpret the nested proof groups in
    // exactly the same way because the resulting shadow transactions are
    // consensus bytes. Construct the ledger fields owned by the block
    // header and use the validation decoder with the same parent snapshot
    // geometry and block-timestamp limit.
    let publish_data_ledger = DataTransactionLedger {
        proofs: publish_ledger.proofs.clone(),
        required_proof_count: Some(required_count),
        ..Default::default()
    };
    let geometry = config
        .data_tree_geometry()
        .map_err(|error| ShadowTxGenError::Structural(error.to_string()))?;
    let groups = crate::block_validation::decode_publish_ingress_proof_groups(
        &publish_data_ledger,
        &publish_ledger.txs,
        config.chain_id,
        &geometry,
        config
            .hardforks
            .max_ingress_proofs_per_tx_at(block_timestamp_secs),
    )
    .map_err(|error| ShadowTxGenError::Structural(error.to_string()))?;
    #[cfg(test)]
    let recovered_signers_owned;
    #[cfg(test)]
    let recovered_signers = if recovered_signers.is_empty() && !groups.is_empty() {
        recovered_signers_owned = groups
            .iter()
            .map(|group| {
                group
                    .proofs
                    .iter()
                    .map(|proof| {
                        proof
                            .recover_signer(&geometry)
                            .map_err(|error| ShadowTxGenError::Structural(error.to_string()))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;
        recovered_signers_owned.as_slice()
    } else {
        recovered_signers
    };
    if recovered_signers.len() != groups.len()
        || recovered_signers
            .iter()
            .zip(&groups)
            .any(|(signers, group)| signers.len() != group.proofs.len())
    {
        return Err(ShadowTxGenError::Structural(
            "recovered ingress signer vector does not match proof groups".to_string(),
        ));
    }

    for (group, signers) in groups.iter().zip(recovered_signers) {
        let tx_index = group.tx_index;
        let tx = &publish_ledger.txs[tx_index];
        let perm_fee = tx.perm_fee.ok_or_else(|| {
            ShadowTxGenError::Structural(format!("publish ledger tx missing perm_fee {}", tx.id))
        })?;
        let publish_charges = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, tx.term_fee.get())
            .and_then(|pool| PublishFeeCharges::new(perm_fee, pool))
            .map_err(|error| ShadowTxGenError::Structural(error.to_string()))?;
        let credited_bytes = crate::block_validation::credit_ingress_proof_tx(
            config,
            block_timestamp_secs,
            epoch_snapshot,
            required_count,
            tx,
            publish_ledger.submit_start_offsets[tx_index],
            group,
            signers,
        )
        .map_err(|error| ShadowTxGenError::Structural(error.to_string()))?;
        let amounts = coverage_rewards(
            &credited_bytes,
            usize::from(required_count),
            tx.data_size,
            publish_charges.ingress_proof_reward,
        )
        .map_err(|error| ShadowTxGenError::Structural(error.to_string()))?;
        let signer_amounts = signers
            .iter()
            .copied()
            .zip(credited_bytes)
            .zip(amounts)
            .filter_map(|((signer, credited_bytes), amount)| {
                (credited_bytes > 0).then_some((signer, amount))
            })
            .collect::<Vec<_>>();
        let fee_charges = publish_charges
            .ingress_proof_rewards(&signer_amounts)
            .map_err(|error| ShadowTxGenError::Structural(error.to_string()))?;

        let mut reward_addresses_hashed_for_tx = BTreeSet::new();

        // Aggregate rewards by address and update rolling hash. Each
        // charge is one proof credited for this tx.
        for charge in fee_charges {
            // Resolve to reward_address (falls back to miner address if no stake entry)
            let reward_addr = epoch_snapshot.resolve_reward_address(charge.address);
            let entry = rewards_map
                .entry(reward_addr)
                .or_insert((RewardAmount::zero(), RollingHash::zero()));
            entry.0.checked_add_assign(charge.amount)?;
            // XOR the tx id into the rolling hash once per (reward
            // address, tx). One signer can hold several credited range
            // proofs for one tx, and several signers can share a reward
            // address; a per-charge XOR would cancel the tx id.
            if reward_addresses_hashed_for_tx.insert(reward_addr) {
                entry.1.xor_assign(U256::from_be_bytes(tx.id.0));
            }
        }
    }

    Ok(rewards_map)
}

#[cfg(test)]
pub(crate) struct ShadowTxGenerator {
    items: std::vec::IntoIter<Result<ShadowMetadata>>,
    treasury_balance: U256,
}

#[cfg(test)]
impl Iterator for ShadowTxGenerator {
    type Item = Result<ShadowMetadata>;

    fn next(&mut self) -> Option<Self::Item> {
        self.items.next()
    }
}

#[cfg(test)]
impl ShadowTxGenerator {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        block_height: &u64,
        _reward_address: &IrysAddress,
        reward_amount: &U256,
        treasury_reward_share: U256,
        block_timestamp_secs: UnixTimestamp,
        solution_hash: &H256,
        config: &ConsensusConfig,
        commitment_txs: &[CommitmentTransaction],
        submit_txs: &[DataTransactionHeader],
        one_year_txs: &[DataTransactionHeader],
        thirty_day_txs: &[DataTransactionHeader],
        publish_ledger: &PublishLedgerWithTxs,
        initial_treasury_balance: U256,
        ledger_expiry_balance_delta: &LedgerExpiryBalanceDelta,
        refund_events: &[UnpledgeRefundEvent],
        unstake_refund_events: &[UnstakeRefundEvent],
        epoch_snapshot: &EpochSnapshot,
    ) -> Result<Self> {
        let input = ShadowTxInput {
            block_height: *block_height,
            reward_amount: *reward_amount,
            treasury_reward_share,
            block_timestamp_secs,
            solution_hash: *solution_hash,
            config,
            commitment_txs,
            submit_txs,
            one_year_txs,
            thirty_day_txs,
            publish_ledger,
            initial_treasury_balance,
            ledger_expiry_balance_delta,
            refund_events,
            unstake_refund_events,
            epoch_snapshot,
        };
        let aggregated_rewards = validate_and_prepare_publish_rewards(&input)?;
        match generate_shadow_transactions_with_rewards(&input, aggregated_rewards) {
            Ok(out) => Ok(Self {
                items: out
                    .shadow_txs
                    .into_iter()
                    .map(Ok)
                    .collect::<Vec<_>>()
                    .into_iter(),
                treasury_balance: out.treasury_balance,
            }),
            Err(err) => Ok(Self {
                items: vec![Err(err)].into_iter(),
                treasury_balance: initial_treasury_balance,
            }),
        }
    }

    fn accumulate_ingress_rewards_for_init(
        publish_ledger: &PublishLedgerWithTxs,
        config: &ConsensusConfig,
        block_timestamp_secs: UnixTimestamp,
        epoch_snapshot: &EpochSnapshot,
        recovered_signers: &[Vec<IrysAddress>],
    ) -> Result<BTreeMap<IrysAddress, (RewardAmount, RollingHash)>> {
        accumulate_ingress_rewards(
            publish_ledger,
            config,
            block_timestamp_secs,
            epoch_snapshot,
            recovered_signers,
        )
    }

    pub(crate) fn treasury_balance(&self) -> U256 {
        self.treasury_balance
    }
}

/// Newtype for reward amounts to prevent mixing with other U256 values
#[derive(Debug, Clone, Copy, Default)]
struct RewardAmount(U256);

impl RewardAmount {
    fn zero() -> Self {
        Self(U256::zero())
    }

    /// Adds `amount`. The summed amounts come from peer-supplied publish tx
    /// fees, so an overflow is a fault of the block: `TreasuryArithmetic`
    /// (consensus rejection), and the sum stays unchanged.
    fn checked_add_assign(&mut self, amount: U256) -> Result<()> {
        self.0 = self.0.checked_add(amount).ok_or_else(|| {
            ShadowTxGenError::TreasuryArithmetic(format!(
                "ingress proof reward sum overflow: {} + {}",
                self.0, amount
            ))
        })?;
        Ok(())
    }

    fn into_inner(self) -> U256 {
        self.0
    }
}

/// Newtype for rolling hash to prevent mixing with other U256 values
#[derive(Debug, Clone, Copy, Default)]
pub struct RollingHash(pub U256);

impl RollingHash {
    fn zero() -> Self {
        Self(U256::zero())
    }

    pub fn xor_assign(&mut self, value: U256) {
        self.0 ^= value;
    }

    pub fn to_bytes(self) -> [u8; 32] {
        self.0.to_be_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress_proof_coverage::{
        IngressProofGroup, check_group_order, ingress_proof_credit_order_key,
    };
    use irys_types::ingress::IngressProofV2;
    use irys_types::{BlockHash, CommitmentStatus, CommitmentTransactionV2, CommitmentTypeV1};
    use irys_types::{
        ConsensusConfig, H256, IrysSignature, Signature, ingress::IngressProof, irys::IrysSigner,
    };
    use itertools::Itertools as _;

    fn test_epoch_snapshot() -> EpochSnapshot {
        EpochSnapshot::default()
    }

    /// `snapshot` plus `count` active stakes that sign no proof, so a test's
    /// configured ingress-proof total is not clamped below what it exercises.
    fn with_bystander_stakes(mut snapshot: EpochSnapshot, count: usize) -> EpochSnapshot {
        use irys_domain::StakeEntry;
        for _ in 0..count {
            let address = IrysAddress::random();
            snapshot.commitment_state.stake_commitments.insert(
                address,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: address,
                    amount: U256::from(1000),
                    reward_address: address,
                },
            );
        }
        snapshot
    }

    /// Creates an epoch snapshot with stake entries where reward_address can differ from signer.
    /// miners_with_rewards is a slice of (signer, reward_address) tuples.
    fn test_epoch_snapshot_with_reward_addresses(
        miners_with_rewards: &[(IrysAddress, IrysAddress)],
    ) -> EpochSnapshot {
        use irys_domain::StakeEntry;
        let mut snapshot = EpochSnapshot::default();
        for (signer, reward_address) in miners_with_rewards {
            snapshot.commitment_state.stake_commitments.insert(
                *signer,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: *signer,
                    amount: U256::from(1000),
                    reward_address: *reward_address,
                },
            );
        }
        snapshot
    }

    fn create_test_commitment(
        commitment_type: CommitmentTypeV1,
        value: U256,
        fee: u64,
    ) -> CommitmentTransaction {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                id: H256::from([7_u8; 32]),
                commitment_type: commitment_type.into(),
                anchor: H256::from([8_u8; 32]),
                signer: signer.address(),
                value,
                fee,
                signature: IrysSignature::new(Signature::try_from([0_u8; 65].as_slice()).unwrap()),
                chain_id: config.chain_id,
            },
            metadata: Default::default(),
        })
    }

    fn create_data_tx_header(
        signer: &IrysSigner,
        term_fee: U256,
        perm_fee: Option<U256>,
    ) -> DataTransactionHeader {
        create_data_tx_header_with_data(signer, term_fee, perm_fee, vec![0_u8; 32])
    }

    fn create_data_tx_header_with_data(
        signer: &IrysSigner,
        term_fee: U256,
        perm_fee: Option<U256>,
        data: Vec<u8>,
    ) -> DataTransactionHeader {
        let anchor = H256::from([9_u8; 32]);

        // Always create with perm_fee for publish ledger (ledger_id = 0)
        // The tests simulate the actual usage where submit txs have been promoted to publish
        let actual_perm_fee = perm_fee.unwrap_or_else(|| {
            // If no perm_fee specified, calculate minimum required for ingress proofs
            let config = ConsensusConfig::testing();
            let number_of_ingress_proofs_total = config
                .hardforks
                .number_of_ingress_proofs_total_at(UnixTimestamp::from_secs(0));
            let ingress_reward_per_proof = (term_fee
                * config.immediate_tx_inclusion_reward_percent.amount)
                / U256::from(10000);
            let total_ingress_reward =
                ingress_reward_per_proof * U256::from(number_of_ingress_proofs_total);
            U256::from(1000000) + total_ingress_reward
        });

        let tx = signer
            .create_publish_transaction(data, anchor, actual_perm_fee.into(), term_fee.into())
            .expect("Failed to create publish transaction");

        // Modify the header to reflect the original perm_fee intent
        let mut header = tx.header;
        header.perm_fee = perm_fee.map(Into::into);
        header
    }

    fn create_test_ingress_proof(
        signer: &IrysSigner,
        tx: &DataTransactionHeader,
        chunk_start: u32,
        chunk_end: u32,
        anchor: BlockHash,
    ) -> IngressProof {
        let mut proof = IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            tx_id: tx.id,
            data_root: tx.data_root,
            data_size: tx.data_size,
            chunk_start,
            chunk_end,
            ingress_root: irys_types::IngressRoot(H256::from([12_u8; 32])),
            chain_id: tx.chain_id,
            anchor,
        });

        signer
            .sign_ingress_proof(&mut proof)
            .expect("Test Ingress proof generation failed");
        proof
    }

    #[test]
    fn test_header_only() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(2000000);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        let solution_hash = H256::zero();

        // Create expected shadow transactions
        let expected_shadow_txs: Vec<ShadowMetadata> = vec![ShadowMetadata {
            shadow_tx: ShadowTransaction::new_v1(
                TransactionPacket::BlockReward(BlockRewardIncrement {
                    amount: reward_amount.into(),
                }),
                solution_hash.into(),
            ),
            transaction_fee: 0,
        }];

        let empty_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };
        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &empty_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });
    }

    /// The treasury share raises the treasury by exactly its amount, and the
    /// block reward shadow tx pays the miner part only.
    #[test]
    fn block_reward_treasury_share_goes_to_treasury() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let miner_reward = U256::from(50);
        let treasury_reward_share = U256::from(51);
        let initial_treasury = U256::from(2_000_000);
        let publish_ledger = PublishLedgerWithTxs::default();
        let solution_hash = H256::zero();
        let empty_fees = LedgerExpiryBalanceDelta::default();
        let epoch_snapshot = test_epoch_snapshot();

        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &miner_reward,
            treasury_reward_share,
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &empty_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        let shadow_txs: Vec<ShadowMetadata> = generator
            .by_ref()
            .collect::<Result<_>>()
            .expect("Should be Ok");
        assert_eq!(
            shadow_txs,
            vec![ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::BlockReward(BlockRewardIncrement {
                        amount: miner_reward.into(),
                    }),
                    solution_hash.into(),
                ),
                transaction_fee: 0,
            }]
        );
        assert_eq!(
            generator.treasury_balance(),
            initial_treasury + treasury_reward_share
        );
    }

    /// A treasury share that overflows the treasury is a consensus rejection.
    #[test]
    fn block_reward_treasury_share_overflow_is_treasury_arithmetic() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let miner_reward = U256::from(50);
        let publish_ledger = PublishLedgerWithTxs::default();
        let solution_hash = H256::zero();
        let empty_fees = LedgerExpiryBalanceDelta::default();
        let epoch_snapshot = test_epoch_snapshot();

        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &miner_reward,
            U256::one(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            U256::MAX,
            &empty_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        assert!(matches!(
            generator.next(),
            Some(Err(ShadowTxGenError::TreasuryArithmetic(_)))
        ));
    }

    /// H2 (partial): BlockReward packet is amount-only. The generator stores
    /// `reward_address` but never binds it into the reward packet — EL pays the
    /// EVM beneficiary (coinbase) instead. Changing the address must not change
    /// the emitted header shadow tx.
    ///
    /// Paired with chain-tests validation test that rejects a header whose
    /// `reward_address` differs from the payload coinbase.
    #[test]
    fn block_reward_packet_ignores_reward_address() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101_u64;
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(2_000_000);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };
        let solution_hash = H256::zero();
        let empty_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };
        let epoch_snapshot = test_epoch_snapshot();

        let addr_a = IrysAddress::from([0xAA; 20]);
        let addr_b = IrysAddress::from([0xBB; 20]);
        assert_ne!(addr_a, addr_b);

        let first_shadow = |reward_address: &IrysAddress| {
            ShadowTxGenerator::new(
                &block_height,
                reward_address,
                &reward_amount,
                U256::zero(),
                block_timestamp_secs,
                &solution_hash,
                &config,
                &[],
                &[],
                &[],
                &[],
                &publish_ledger,
                initial_treasury,
                &empty_fees,
                &[],
                &[],
                &epoch_snapshot,
            )
            .expect("generator")
            .next()
            .expect("header phase")
            .expect("ok")
        };

        let a = first_shadow(&addr_a);
        let b = first_shadow(&addr_b);
        assert_eq!(
            a, b,
            "BlockReward shadow must be identical for different reward_address values"
        );
        let expected = ShadowMetadata {
            shadow_tx: ShadowTransaction::new_v1(
                TransactionPacket::BlockReward(BlockRewardIncrement {
                    amount: reward_amount.into(),
                }),
                solution_hash.into(),
            ),
            transaction_fee: 0,
        };
        assert_eq!(a, expected);
    }

    #[test]
    fn test_three_commitments() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(2000000);

        let stake_value = U256::from(100000);
        let stake_fee = 1000;
        let pledge_value = U256::from(100000);
        let pledge_fee = 500;
        let commitments = vec![
            create_test_commitment(CommitmentTypeV1::Stake, stake_value, stake_fee),
            create_test_commitment(
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: 2,
                },
                pledge_value,
                pledge_fee,
            ),
            create_test_commitment(CommitmentTypeV1::Unstake, stake_value, stake_fee),
            create_test_commitment(
                CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing: 1,
                    partition_hash: [0_u8; 32].into(),
                },
                pledge_value,
                pledge_fee,
            ),
        ];
        let stake_fee = stake_fee as u128;
        let pledge_fee = pledge_fee as u128;

        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        // Create expected shadow transactions for all commitment types
        let expected_shadow_txs: Vec<ShadowMetadata> = vec![
            // Block reward
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::BlockReward(BlockRewardIncrement {
                        amount: reward_amount.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
            // Stake
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::Stake(BalanceDecrement {
                        amount: stake_value.into(),
                        target: commitments[0].signer().into(),
                        irys_ref: commitments[0].id().into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: stake_fee,
            },
            // Pledge
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::Pledge(BalanceDecrement {
                        amount: pledge_value.into(),
                        target: commitments[1].signer().into(),
                        irys_ref: commitments[1].id().into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: pledge_fee,
            },
            // Unstake inclusion: fee-only via priority fee
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::UnstakeDebit(UnstakeDebit {
                        target: commitments[2].signer().into(),
                        irys_ref: commitments[2].id().into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: stake_fee,
            },
            // Unpledge: fee-only via priority fee
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::Unpledge(irys_reth::shadow_tx::UnpledgeDebit {
                        target: commitments[3].signer().into(),
                        irys_ref: commitments[3].id().into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: pledge_fee,
            },
        ];

        let empty_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };
        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &commitments,
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &empty_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });
    }

    #[test]
    fn test_one_submit_tx() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let signer = IrysSigner::random_signer(&config);

        let term_fee = U256::from(20000);
        let submit_tx = create_data_tx_header(&signer, term_fee, None);
        let submit_txs = vec![submit_tx.clone()];

        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(2000000);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        // Calculate expected values
        let term_charges = TermFeeCharges::new(term_fee.into(), &config).unwrap();

        // Create expected shadow transactions directly
        let expected_shadow_txs: Vec<ShadowMetadata> = vec![
            // Block reward
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::BlockReward(BlockRewardIncrement {
                        amount: reward_amount.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
            // Storage fee for the submit transaction (treasury amount only)
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::StorageFees(BalanceDecrement {
                        amount: term_charges.term_fee_treasury.into(),
                        target: submit_tx.signer.into(),
                        irys_ref: submit_tx.id.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: term_charges
                    .block_producer_reward
                    .try_into()
                    .expect("Block producer reward should fit in u128"),
            },
        ];

        let empty_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };
        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &submit_txs,
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &empty_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .by_ref()
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });

        // Verify treasury increased by the expected amount
        let expected_treasury = initial_treasury + term_charges.term_fee_treasury;
        assert_eq!(generator.treasury_balance(), expected_treasury);
    }

    fn config_with_delta_active(config: &mut ConsensusConfig) {
        config.hardforks.delta = Some(irys_types::hardfork_config::Delta {
            activation_timestamp: UnixTimestamp::from_secs(0),
            initial_slots_per_new_ledger:
                irys_types::hardfork_config::Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent:
                irys_types::hardfork_config::Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent:
                irys_types::hardfork_config::Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range:
                irys_types::hardfork_config::Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval:
                irys_types::hardfork_config::Delta::default_ema_price_adjustment_interval(),
        });
    }

    /// Treasury after one Publish tx is included in a block that may also promote
    /// it or refund its `perm_fee`. Returns (initial, final, term_fee_treasury,
    /// perm_fee, ingress_proof_reward).
    fn publish_tx_treasury(
        delta_active: bool,
        promote: bool,
        refund: bool,
    ) -> (U256, U256, U256, U256, U256) {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        if delta_active {
            config_with_delta_active(&mut config);
        } else {
            config.hardforks.delta = None;
        }
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(30000);
        let perm_fee = U256::from(1_000_000);
        let signer = IrysSigner::random_signer(&config);
        let publish_tx = create_data_tx_header(&signer, term_fee, Some(perm_fee));
        let submit_txs = vec![publish_tx.clone()];

        let term_charges = TermFeeCharges::new(term_fee.into(), &config).unwrap();
        let publish_charges = PublishFeeCharges::new(
            perm_fee.into(),
            config
                .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
                .unwrap(),
        )
        .unwrap();

        let publish_ledger = if promote {
            let proof_signer = IrysSigner::random_signer(&config);
            PublishLedgerWithTxs {
                txs: submit_txs.clone(),
                proofs: Some(IngressProofsList::from_full_proofs(&[vec![
                    create_test_ingress_proof(
                        &proof_signer,
                        &publish_tx,
                        0,
                        1,
                        H256::from([14_u8; 32]),
                    ),
                ]])),
                submit_start_offsets: vec![0],
                recovered_signers: Vec::new(),
            }
        } else {
            PublishLedgerWithTxs::default()
        };
        let expiry_delta = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: if refund {
                vec![(publish_tx.id, perm_fee, publish_tx.signer)]
            } else {
                Vec::new()
            },
        };

        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(20_000_000);
        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &submit_txs,
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expiry_delta,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");
        for result in generator.by_ref() {
            result.expect("Should be Ok");
        }
        (
            initial_treasury,
            generator.treasury_balance(),
            term_charges.term_fee_treasury,
            perm_fee,
            publish_charges.ingress_proof_reward,
        )
    }

    /// Before Delta the inclusion credit is `perm_fee` minus the ingress proof reward.
    #[test]
    fn publish_inclusion_credits_perm_fee_minus_reward_before_delta() {
        let (initial, after, term_treasury, perm_fee, reward) =
            publish_tx_treasury(false, false, false);
        assert!(reward > U256::zero());
        assert_eq!(after, initial + term_treasury + perm_fee - reward);
    }

    /// From Delta the inclusion credit is the full `perm_fee`.
    #[test]
    fn publish_inclusion_credits_full_perm_fee_from_delta() {
        let (initial, after, term_treasury, perm_fee, reward) =
            publish_tx_treasury(true, false, false);
        assert!(reward > U256::zero());
        assert_eq!(after, initial + term_treasury + perm_fee);
    }

    /// From Delta, promotion leaves only the storage share (`perm_fee` minus the
    /// reward) of the perm fee in the treasury.
    #[test]
    fn publish_promotion_leaves_storage_share_from_delta() {
        let (initial, after, term_treasury, perm_fee, reward) =
            publish_tx_treasury(true, true, false);
        assert_eq!(after, initial + term_treasury + perm_fee - reward);
    }

    /// From Delta, a refund returns the whole perm part: nothing of it stays.
    #[test]
    fn publish_refund_leaves_no_perm_fee_from_delta() {
        let (initial, after, term_treasury, _perm_fee, _reward) =
            publish_tx_treasury(true, false, true);
        assert_eq!(after, initial + term_treasury);
    }

    /// A tx priced before Delta (one reward share for each of N proofs) and promoted from
    /// Delta pays the proofs one pool of one share. The fee split succeeds, because the
    /// perm fee covers N shares, and the treasury pays out only the pool.
    #[test]
    fn publish_promotion_pays_one_pool_from_delta_for_tx_priced_before_delta() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;
        config_with_delta_active(&mut config);
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(30000);
        let reward_share = TermFeeCharges::new(term_fee.into(), &config)
            .unwrap()
            .block_producer_reward;
        let perm_fee = U256::from(1_000_000) + reward_share * U256::from(3);
        let publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(perm_fee),
        );
        let proofs = (0_u8..3)
            .map(|i| {
                create_test_ingress_proof(
                    &IrysSigner::random_signer(&config),
                    &publish_tx,
                    0,
                    1,
                    H256::from([14 + i; 32]),
                )
            })
            .collect();
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx],
            proofs: Some(IngressProofsList::from_full_proofs(&[proofs])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };

        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(20_000_000);
        let solution_hash = H256::zero();
        let epoch_snapshot = with_bystander_stakes(test_epoch_snapshot(), 3);
        let no_expiry = LedgerExpiryBalanceDelta::default();
        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &no_expiry,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("a perm fee priced for N shares covers the Delta pool");
        let mut paid_to_proofs = U256::zero();
        for result in generator.by_ref() {
            if let ShadowTransaction::V1 {
                packet: TransactionPacket::IngressProofReward(increment),
                ..
            } = result.expect("Should be Ok").shadow_tx
            {
                paid_to_proofs += U256::from_le_bytes(increment.amount.to_le_bytes());
            }
        }
        assert_eq!(paid_to_proofs, reward_share);
        assert_eq!(
            generator.treasury_balance(),
            initial_treasury - reward_share
        );
    }

    #[test]
    fn publish_reward_redirection_aggregates_disjoint_proofs_per_signer() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);

        // Calculate proper fees for publish transaction
        let term_fee = U256::from(30000);
        let ingress_reward_per_proof =
            (term_fee * config.immediate_tx_inclusion_reward_percent.amount) / U256::from(10000);
        let total_ingress_reward = ingress_reward_per_proof * U256::from(3);
        let perm_fee = U256::from(1000000) + total_ingress_reward;

        // Create transaction signer
        let tx_signer = IrysSigner::random_signer(&config);
        let publish_tx = create_data_tx_header_with_data(
            &tx_signer,
            term_fee,
            Some(perm_fee),
            vec![0_u8; usize::try_from(config.chunk_size * 2).unwrap()],
        );
        let submit_txs = vec![publish_tx.clone()];

        // Create three different proof signers
        let proof_signer1 = IrysSigner::random_signer(&config);
        let proof_signer2 = IrysSigner::random_signer(&config);
        let proof_signer3 = IrysSigner::random_signer(&config);

        // Create 4 proofs - signer2 has 2 proofs to test aggregation
        let mut signed_proofs = vec![
            (
                create_test_ingress_proof(
                    &proof_signer1,
                    &publish_tx,
                    0,
                    2,
                    H256::from([14_u8; 32]),
                ),
                proof_signer1.address(),
            ),
            (
                create_test_ingress_proof(
                    &proof_signer2,
                    &publish_tx,
                    0,
                    1,
                    H256::from([15_u8; 32]),
                ),
                proof_signer2.address(),
            ),
            (
                create_test_ingress_proof(
                    &proof_signer3,
                    &publish_tx,
                    0,
                    2,
                    H256::from([16_u8; 32]),
                ),
                proof_signer3.address(),
            ),
            (
                create_test_ingress_proof(
                    &proof_signer2,
                    &publish_tx,
                    1,
                    2,
                    H256::from([17_u8; 32]),
                ),
                proof_signer2.address(),
            ),
        ];
        signed_proofs.sort_by_key(|(proof, signer)| (proof.chunk_start, *signer));
        let (proofs, proof_signers): (Vec<_>, Vec<_>) = signed_proofs.into_iter().unzip();
        check_group_order(
            0,
            &IngressProofGroup {
                tx_id: publish_tx.id,
                tx_index: 0,
                data_root: publish_tx.data_root,
                data_size: publish_tx.data_size,
                proofs: proofs.as_slice().into(),
            },
            &proof_signers,
            config
                .hardforks
                .max_ingress_proofs_per_signer_per_tx_at(block_timestamp_secs)
                .into(),
        )
        .expect("the reward fixture must be a valid production proof group");

        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(20000000);
        let publish_ledger = PublishLedgerWithTxs {
            txs: submit_txs.clone(),
            proofs: Some(IngressProofsList::from_full_proofs(&[proofs])),
            submit_start_offsets: vec![0],
            recovered_signers: vec![proof_signers.clone()],
        };

        // Calculate expected values
        let term_charges = TermFeeCharges::new(term_fee.into(), &config).unwrap();

        let publish_charges = PublishFeeCharges::new(
            perm_fee.into(),
            config
                .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
                .unwrap(),
        )
        .unwrap();

        // Key difference: Create separate reward addresses for signers 1 and 2
        let reward_dest1 = IrysAddress::random(); // Different from signer1
        let reward_dest2 = IrysAddress::random(); // Different from signer2
        // signer3 keeps reward_address = signer (tests mixed scenario)

        // Create epoch snapshot with reward redirection. One bystander stake
        // keeps N at 4.
        let epoch_snapshot = with_bystander_stakes(
            test_epoch_snapshot_with_reward_addresses(&[
                (proof_signer1.address(), reward_dest1),
                (proof_signer2.address(), reward_dest2),
                (proof_signer3.address(), proof_signer3.address()), // No redirection
            ]),
            1,
        );

        // Build expected shadow txs with redirected addresses:
        // - signer1's reward → reward_dest1
        // - signer2's reward → reward_dest2
        // - signer3's reward → proof_signer3.address()

        // Sort by reward destination address for deterministic ordering
        let reward_destinations = BTreeMap::from([
            (proof_signer1.address(), reward_dest1),
            (proof_signer2.address(), reward_dest2),
            (proof_signer3.address(), proof_signer3.address()),
        ]);
        let mut signer_rewards = BTreeMap::<IrysAddress, U256>::new();
        let credited_bytes = proof_signers
            .iter()
            .map(|signer| {
                if *signer == proof_signer2.address() {
                    config.chunk_size
                } else {
                    publish_tx.data_size
                }
            })
            .collect::<Vec<_>>();
        let denominator = U256::from(3 * publish_tx.data_size);
        let mut proof_rewards = credited_bytes
            .iter()
            .map(|credited| {
                publish_charges.ingress_proof_reward * U256::from(*credited) / denominator
            })
            .collect::<Vec<_>>();
        let allocated = proof_rewards
            .iter()
            .copied()
            .fold(U256::zero(), |sum, reward| sum + reward);
        proof_rewards[0] += publish_charges.ingress_proof_reward - allocated;
        for (signer, reward) in proof_signers.iter().zip(proof_rewards) {
            *signer_rewards.entry(*signer).or_default() += reward;
        }
        let mut signer_rewards = signer_rewards
            .into_iter()
            .map(|(signer, reward)| (reward_destinations[&signer], reward))
            .collect::<Vec<_>>();
        signer_rewards.sort_by_key(|(address, _)| *address);

        // Create expected shadow transactions directly
        let expected_shadow_txs: Vec<ShadowMetadata> = vec![
            // Block reward
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::BlockReward(BlockRewardIncrement {
                        amount: reward_amount.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
            // Storage fee for the publish transaction (treasury amount + perm_fee)
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::StorageFees(BalanceDecrement {
                        amount: (term_charges.term_fee_treasury + perm_fee).into(),
                        target: publish_tx.signer.into(),
                        irys_ref: publish_tx.id.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: term_charges
                    .block_producer_reward
                    .try_into()
                    .expect("Block producer reward should fit in u128"),
            },
            // Ingress proof rewards (aggregated by reward_address, sorted by address)
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::IngressProofReward(BalanceIncrement {
                        amount: signer_rewards[0].1.into(),
                        target: signer_rewards[0].0.into(),
                        irys_ref: H256::from(publish_tx.id.0).into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::IngressProofReward(BalanceIncrement {
                        amount: signer_rewards[1].1.into(),
                        target: signer_rewards[1].0.into(),
                        irys_ref: H256::from(publish_tx.id.0).into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::IngressProofReward(BalanceIncrement {
                        amount: signer_rewards[2].1.into(),
                        target: signer_rewards[2].0.into(),
                        irys_ref: H256::from(publish_tx.id.0).into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
        ];

        let empty_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };
        let solution_hash = H256::zero();
        let generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &submit_txs,
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &empty_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });
    }

    #[test]
    fn test_expired_ledger_miner_rewards() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(10_000_000);

        // Create miners and their rewards
        let miner1 = IrysAddress::from([10_u8; 20]);
        let miner2 = IrysAddress::from([11_u8; 20]);
        let miner3 = IrysAddress::from([12_u8; 20]);

        let miner1_reward = U256::from(1000);
        let miner2_reward = U256::from(2000);
        let miner3_reward = U256::from(1500);
        let total_miner_rewards = miner1_reward + miner2_reward + miner3_reward;

        // Create rolling hashes for each miner (simulating aggregated tx IDs)
        let miner1_hash = RollingHash(U256::from_be_bytes([1_u8; 32]));
        let miner2_hash = RollingHash(U256::from_be_bytes([2_u8; 32]));
        let miner3_hash = RollingHash(U256::from_be_bytes([3_u8; 32]));

        let mut reward_balance_increment = BTreeMap::new();
        reward_balance_increment.insert(miner1, (miner1_reward, miner1_hash));
        reward_balance_increment.insert(miner2, (miner2_reward, miner2_hash));
        reward_balance_increment.insert(miner3, (miner3_reward, miner3_hash));

        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment,
            user_perm_fee_refunds: Vec::new(),
        };

        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        // Create expected shadow transactions (sorted by miner address)
        let mut expected_shadow_txs = vec![
            // Block reward
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::BlockReward(BlockRewardIncrement {
                        amount: reward_amount.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
        ];

        // Add miner rewards in sorted order (BTreeMap guarantees this)
        for (miner, (reward, hash)) in expired_fees.reward_balance_increment.iter() {
            expected_shadow_txs.push(ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::TermFeeReward(BalanceIncrement {
                        amount: Uint::from_le_bytes(reward.to_le_bytes()),
                        target: (*miner).into(),
                        irys_ref: H256::from(hash.to_bytes()).into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            });
        }

        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .by_ref()
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });

        // Treasury should decrease by total miner rewards
        let expected_treasury = initial_treasury - total_miner_rewards;
        assert_eq!(generator.treasury_balance(), expected_treasury);
    }

    #[test]
    fn test_user_perm_fee_refunds() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(10_000_000);

        // Create users and their refunds
        let user1 = IrysAddress::from([30_u8; 20]);
        let user2 = IrysAddress::from([31_u8; 20]);

        let tx1_id = H256::from([40_u8; 32]);
        let tx2_id = H256::from([41_u8; 32]);
        let tx3_id = H256::from([42_u8; 32]);

        let refund1 = U256::from(500);
        let refund2 = U256::from(700);
        let refund3 = U256::from(300);
        let total_refunds = refund1 + refund2 + refund3;

        // Create refunds sorted by tx_id
        let mut user_perm_fee_refunds = vec![
            (tx1_id, refund1, user1), // User1's first refund
            (tx2_id, refund2, user1), // User1's second refund
            (tx3_id, refund3, user2), // User2's refund
        ];
        user_perm_fee_refunds.sort_by_key(|(tx_id, _, _)| *tx_id);

        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds,
        };

        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        // Create expected shadow transactions
        let mut expected_shadow_txs = vec![
            // Block reward
            ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::BlockReward(BlockRewardIncrement {
                        amount: reward_amount.into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            },
        ];

        // Add user refunds in sorted order (already sorted by tx_id)
        for (tx_id, refund_amount, user) in expired_fees.user_perm_fee_refunds.iter() {
            expected_shadow_txs.push(ShadowMetadata {
                shadow_tx: ShadowTransaction::new_v1(
                    TransactionPacket::PermFeeRefund(BalanceIncrement {
                        amount: Uint::from_le_bytes(refund_amount.to_le_bytes()),
                        target: (*user).into(),
                        irys_ref: (*tx_id).into(),
                    }),
                    H256::zero().into(),
                ),
                transaction_fee: 0,
            });
        }

        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .by_ref()
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });

        // Treasury should decrease by total refunds
        let expected_treasury = initial_treasury - total_refunds;
        assert_eq!(generator.treasury_balance(), expected_treasury);
    }

    #[test]
    fn test_empty_expired_ledger_fees() {
        let config = ConsensusConfig::testing();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let block_height = 101;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000);
        let initial_treasury = U256::from(10_000_000);

        // Empty expired fees
        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };

        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![],
            proofs: None,
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        // Only expect block reward
        let expected_shadow_txs = vec![ShadowMetadata {
            shadow_tx: ShadowTransaction::new_v1(
                TransactionPacket::BlockReward(BlockRewardIncrement {
                    amount: reward_amount.into(),
                }),
                H256::zero().into(),
            ),
            transaction_fee: 0,
        }];

        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();
        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("Should create generator");

        // Compare actual with expected
        generator
            .by_ref()
            .zip_eq(expected_shadow_txs)
            .for_each(|(actual, expected)| {
                let actual = actual.expect("Should be Ok");
                assert_eq!(actual, expected);
            });

        // Treasury should remain unchanged (no expired fees to pay)
        assert_eq!(generator.treasury_balance(), initial_treasury);
    }

    /// DoS-vector regression: when a prior snapshot-derived expired-ledger
    /// payout drains the treasury below the level required for the next
    /// ingress-proof reward deduction, the underflow MUST surface as
    /// `TreasuryArithmetic` (peer-attributable, consensus rejection) —
    /// NOT `SnapshotTreasuryUnderflow` (node fault, panic+restart).
    ///
    /// Rationale: every honest validator with the same canonical parent
    /// computes the same `expired_ledger_fees` and `treasury_balance` at
    /// the publish-ledger site (those inputs are deterministic from
    /// canonical state). So if WE underflow on this peer's block, every
    /// honest validator with the same snapshot underflows the same way —
    /// the block IS invalid, not our state. Classifying as node fault
    /// would let a single crafted epoch block crash every honest
    /// validator simultaneously, a network-wide DoS. Snapshot drift, if
    /// it exists, is caught by the final `block.treasury != expected`
    /// comparison on every block (not just rare underflowing ones), so
    /// the loud-restart signal is not lost by reclassifying this path.
    #[test]
    fn publish_ingress_underflow_after_expired_ledger_payout_is_peer_attributable() {
        let mut config = ConsensusConfig::testing();
        // Pin to 1 proof for arithmetic simplicity.
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);

        // Build a single publish tx whose ingress-proof reward we can
        // bound. With 1 proof the total ingress reward equals
        // per_proof_reward = term_fee * inclusion_reward_pct / 10000.
        let term_fee = U256::from(100_000_u64);
        let inclusion_pct = config.immediate_tx_inclusion_reward_percent.amount;
        let ingress_proof_reward_total = (term_fee * inclusion_pct) / U256::from(10_000_u64);
        assert!(
            ingress_proof_reward_total > U256::zero(),
            "test pre-condition: ingress reward must be non-zero",
        );
        // perm_fee must be at least ingress reward + 1 (base storage cost).
        let perm_fee = ingress_proof_reward_total + U256::from(1_u64);

        let tx_signer = IrysSigner::random_signer(&config);
        let publish_tx = create_data_tx_header(&tx_signer, term_fee, Some(perm_fee));

        let proof_signer = IrysSigner::random_signer(&config);
        let proof =
            create_test_ingress_proof(&proof_signer, &publish_tx, 0, 1, H256::from([22_u8; 32]));

        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![proof]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };

        // Snapshot-derived expired-ledger miner reward that drains the
        // treasury before the publish phase runs. Set `initial_treasury`
        // so that AFTER the expired-ledger deduction, the balance is
        // strictly less than the ingress-proof reward total — guaranteed
        // underflow at the publish-ledger site.
        //
        // post_expired_balance = initial - miner_reward
        // We want post_expired_balance < ingress_proof_reward_total.
        // Pick miner_reward = initial - 1 to leave balance = 1 (well
        // below ingress_proof_reward_total which is >= 5_000 for
        // term_fee=100_000 at any reasonable inclusion %).
        let initial_treasury = U256::from(1_000_u64);
        let miner_reward = initial_treasury - U256::from(1_u64);
        let miner = IrysAddress::from([42_u8; 20]);
        let miner_hash = RollingHash(U256::from_be_bytes([7_u8; 32]));
        let mut reward_balance_increment = BTreeMap::new();
        reward_balance_increment.insert(miner, (miner_reward, miner_hash));
        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment,
            user_perm_fee_refunds: Vec::new(),
        };

        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000_u64);
        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();

        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("constructor must succeed; the underflow happens during iteration");

        // Drive the iterator until either an error surfaces or we run
        // out of items. The expected outcome is the publish-ledger
        // ingress-reward subtraction surfacing as `TreasuryArithmetic`
        // (peer-attributable consensus rejection) — even though
        // expired-ledger payouts ran first and drained the treasury.
        let mut last_err: Option<ShadowTxGenError> = None;
        for item in generator.by_ref() {
            match item {
                Ok(_) => continue,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }

        let err = last_err.expect("publish-ledger phase must surface the underflow");
        assert!(
            matches!(err, ShadowTxGenError::TreasuryArithmetic(_)),
            "underflow at publish-ledger ingress-proof site must classify as \
             TreasuryArithmetic (peer-attributable) regardless of whether \
             prior snapshot-derived payouts mutated the treasury — \
             misclassifying as node fault enables a network-wide \
             panic+restart DoS via a single crafted epoch block; got: {err:?}",
        );
        // The error message must carry diagnostic context — block height
        // and the irys_ref (rolling hash) — so operator logs distinguish
        // this site from other snapshot-underflow paths.
        let msg = err.to_string();
        assert!(
            msg.contains("ingress proof reward underflow"),
            "diagnostic prefix missing: {msg}",
        );
        assert!(
            msg.contains(&block_height.to_string()),
            "block height context missing: {msg}",
        );
    }

    /// Companion to `publish_ingress_underflow_after_expired_ledger_payout_is_peer_attributable`:
    /// covers the same classification on the non-epoch-block path. No
    /// expired-ledger payouts and no commitment refunds have run, so the
    /// publish-ledger ingress-reward underflow fires against a treasury
    /// balance untouched by snapshot-derived deductions. Must still
    /// surface as `TreasuryArithmetic` (consensus rejection); a uniform
    /// classification across epoch- and non-epoch-block paths is the
    /// load-bearing invariant — the bug this regression-guards was a
    /// path-dependent split that promoted the epoch case to node fault.
    #[test]
    fn publish_ingress_underflow_with_no_snapshot_taint_is_peer_attributable() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);

        let term_fee = U256::from(100_000_u64);
        let inclusion_pct = config.immediate_tx_inclusion_reward_percent.amount;
        let ingress_proof_reward_total = (term_fee * inclusion_pct) / U256::from(10_000_u64);
        let perm_fee = ingress_proof_reward_total + U256::from(1_u64);

        let tx_signer = IrysSigner::random_signer(&config);
        let publish_tx = create_data_tx_header(&tx_signer, term_fee, Some(perm_fee));

        let proof_signer = IrysSigner::random_signer(&config);
        let proof =
            create_test_ingress_proof(&proof_signer, &publish_tx, 0, 1, H256::from([22_u8; 32]));

        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![proof]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };

        // Initial treasury is below the ingress reward. No expired-ledger
        // payouts and no commitment refunds — the publish-ledger underflow
        // fires against a treasury balance untouched by snapshot-derived
        // deductions. Covers the non-epoch-block path; the
        // `..._after_expired_ledger_payout_is_peer_attributable` test
        // covers the epoch-block path (where prior snapshot-derived
        // payouts have run first).
        let initial_treasury = U256::from(1_u64);
        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };

        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000_u64);
        let solution_hash = H256::zero();
        let epoch_snapshot = test_epoch_snapshot();

        let mut generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("constructor must succeed; the underflow happens during iteration");

        let mut last_err: Option<ShadowTxGenError> = None;
        for item in generator.by_ref() {
            match item {
                Ok(_) => continue,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }

        let err = last_err.expect("publish-ledger phase must surface the underflow");
        assert!(
            matches!(err, ShadowTxGenError::TreasuryArithmetic(_)),
            "publish-ledger underflow with NO snapshot-derived taint must classify as \
             TreasuryArithmetic (peer-attributable) — got: {err:?}",
        );
    }

    #[test]
    fn range_proofs_are_paid_by_credited_bytes() {
        let mut config = ConsensusConfig::testing();
        config.chunk_size = 16;
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let perm_fee = U256::from(10_000_000_u64);
        let mut publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(perm_fee),
        );
        publish_tx.id = H256::from([1_u8; 32]);
        publish_tx.data_size = 24;
        assert_ne!(publish_tx.id, H256::zero());

        let first_signer = IrysSigner::random_signer(&config);
        let second_signer = IrysSigner::random_signer(&config);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![
                create_test_ingress_proof(
                    &first_signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([41_u8; 32]),
                ),
                create_test_ingress_proof(
                    &second_signer,
                    &publish_tx,
                    1,
                    2,
                    H256::from([42_u8; 32]),
                ),
            ]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &test_epoch_snapshot(),
            &publish_ledger.recovered_signers,
        )
        .expect("range proofs form one complete copy");
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        let second_reward = pool * U256::from(8) / U256::from(24);
        assert_eq!(
            rewards
                .get(&first_signer.address())
                .expect("first proof reward")
                .0
                .into_inner(),
            pool - second_reward,
        );
        assert_eq!(
            rewards
                .get(&second_signer.address())
                .expect("second proof reward")
                .0
                .into_inner(),
            second_reward,
        );
    }

    #[test]
    fn ingress_rewards_follow_each_submit_placement_and_assignee() {
        let mut node_config = irys_types::NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.chunk_size = 32;
        consensus.num_chunks_in_partition = 2;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let snapshot_config = irys_types::Config::new_with_random_peer_id(node_config);
        let config = snapshot_config.consensus.clone();
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let mut first_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(U256::from(10_000_000_u64)),
        );
        first_tx.id = H256::repeat_byte(71);
        first_tx.data_size = 64;
        let mut second_tx = first_tx.clone();
        second_tx.id = H256::repeat_byte(72);

        let first_assignee = IrysSigner::random_signer(&config);
        let second_assignee = IrysSigner::random_signer(&config);
        let proofs = [
            create_test_ingress_proof(&first_assignee, &first_tx, 0, 2, H256::repeat_byte(73)),
            create_test_ingress_proof(&first_assignee, &second_tx, 0, 1, H256::repeat_byte(74)),
            create_test_ingress_proof(&second_assignee, &second_tx, 1, 2, H256::repeat_byte(75)),
        ];
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![first_tx.clone(), second_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[
                vec![proofs[0].clone()],
                proofs[1..].to_vec(),
            ])),
            // The first placement touches slot 0 only; the second touches slots 0 and 1.
            submit_start_offsets: vec![0, 1],
            recovered_signers: vec![
                vec![first_assignee.address()],
                vec![first_assignee.address(), second_assignee.address()],
            ],
        };

        let mut epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[
            (first_assignee.address(), first_assignee.address()),
            (second_assignee.address(), second_assignee.address()),
        ]);
        epoch_snapshot.config = snapshot_config;
        for (slot_index, miner_address) in [
            (0, first_assignee.address()),
            (1, second_assignee.address()),
        ] {
            let assignment = irys_types::partition::PartitionAssignment {
                partition_hash: H256::random(),
                miner_address,
                ledger_id: Some(irys_types::DataLedger::Submit.into()),
                slot_index: Some(slot_index),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            epoch_snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
        }

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &publish_ledger.recovered_signers,
        )
        .expect("placement-specific assignees cover both transactions");
        let first = rewards
            .get(&first_assignee.address())
            .expect("slot-zero assignee is credited for both placements");
        let second = rewards
            .get(&second_assignee.address())
            .expect("slot-one assignee is credited only for the crossing placement");
        assert_eq!(
            first.1.0,
            U256::from_be_bytes(first_tx.id.0) ^ U256::from_be_bytes(second_tx.id.0)
        );
        assert_eq!(second.1.0, U256::from_be_bytes(second_tx.id.0));
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        assert_eq!(
            first.0.into_inner() + second.0.into_inner(),
            pool * U256::from(2)
        );
        assert!(first.0.into_inner() > second.0.into_inner());

        let mut invalid_signatures = publish_ledger;
        for proof in invalid_signatures
            .proofs
            .as_mut()
            .expect("fixture proofs")
            .0
            .iter_mut()
            .flatten()
        {
            proof.signature = Default::default();
        }
        let from_artifact = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &invalid_signatures,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &invalid_signatures.recovered_signers,
        )
        .expect("shadow generation consumes recovered signer artifacts");
        let reward_values = |values: &BTreeMap<IrysAddress, (RewardAmount, RollingHash)>| {
            values
                .iter()
                .map(|(address, (amount, hash))| (*address, amount.into_inner(), hash.0))
                .collect::<Vec<_>>()
        };
        assert_eq!(reward_values(&from_artifact), reward_values(&rewards));
    }

    /// A signer paid by two proofs for one tx puts the tx id into its rolling
    /// hash once, with or without Fission.
    #[rstest::rstest]
    #[case::before_fission(false)]
    #[case::fission_active(true)]
    fn two_proofs_of_one_signer_hash_the_tx_once(#[case] fission_active: bool) {
        let mut config = ConsensusConfig::testing();
        config.chunk_size = 16;
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let mut publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(U256::from(10_000_000_u64)),
        );
        publish_tx.id = H256::from([2_u8; 32]);
        publish_tx.data_size = 32;
        assert_ne!(publish_tx.id, H256::zero());

        let proof_signer = IrysSigner::random_signer(&config);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![
                create_test_ingress_proof(
                    &proof_signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([43_u8; 32]),
                ),
                create_test_ingress_proof(
                    &proof_signer,
                    &publish_tx,
                    1,
                    2,
                    H256::from([44_u8; 32]),
                ),
            ]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };
        let mut epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[(
            proof_signer.address(),
            proof_signer.address(),
        )]);
        if fission_active {
            epoch_snapshot = crate::test_helpers::with_fission_activated(epoch_snapshot);
        }

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &publish_ledger.recovered_signers,
        )
        .expect("two ranges cover the transaction");
        let (reward, rolling_hash) = rewards
            .get(&proof_signer.address())
            .expect("proof signer reward");
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        assert_eq!(reward.into_inner(), pool);
        assert_eq!(rolling_hash.0, U256::from_be_bytes(publish_tx.id.0));
    }

    #[test]
    fn rewards_follow_credit_not_list_order() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 2;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let mut publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(U256::from(10_000_000_u64)),
        );
        publish_tx.id = H256::from([61_u8; 32]);

        let mut proof_signers = (0..3)
            .map(|_| IrysSigner::random_signer(&config))
            .collect::<Vec<_>>();
        proof_signers.sort_unstable_by_key(IrysSigner::address);
        let proofs = proof_signers
            .iter()
            .enumerate()
            .map(|(index, signer)| {
                create_test_ingress_proof(
                    signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([62 + u8::try_from(index).unwrap(); 32]),
                )
            })
            .collect::<Vec<_>>();
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[proofs])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };
        let epoch_snapshot = test_epoch_snapshot_with_reward_addresses(
            &proof_signers
                .iter()
                .map(|signer| (signer.address(), signer.address()))
                .collect::<Vec<_>>(),
        );

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &publish_ledger.recovered_signers,
        )
        .expect("one group with extra coverage is valid");
        let mut credit_order = (0..proof_signers.len()).collect::<Vec<_>>();
        credit_order.sort_unstable_by_key(|&index| {
            ingress_proof_credit_order_key(proof_signers[index].address(), publish_tx.id)
        });
        let uncredited = proof_signers[credit_order[2]].address();
        assert!(!rewards.contains_key(&uncredited));
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        assert_eq!(
            rewards
                .values()
                .map(|(amount, _)| amount.into_inner())
                .fold(U256::zero(), |sum, amount| sum + amount),
            pool
        );
    }

    #[test]
    fn missing_offsets_is_structural_error() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            U256::from(100_000_u64),
            Some(U256::from(10_000_000_u64)),
        );
        let proof_signer = IrysSigner::random_signer(&config);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![
                create_test_ingress_proof(
                    &proof_signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([65_u8; 32]),
                ),
            ]])),
            submit_start_offsets: vec![],
            recovered_signers: Vec::new(),
        };

        let error = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &test_epoch_snapshot(),
            &publish_ledger.recovered_signers,
        )
        .expect_err("a missing Submit offset must be rejected");
        assert!(matches!(error, ShadowTxGenError::Structural(_)));
    }

    #[test]
    fn zero_amount_credited_proof_still_participates() {
        let mut config = ConsensusConfig::testing();
        config.chunk_size = 16;
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(20_u64);
        let mut publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(U256::from(10_000_000_u64)),
        );
        publish_tx.id = H256::from([66_u8; 32]);
        publish_tx.data_size = 32;
        let first_signer = IrysSigner::random_signer(&config);
        let second_signer = IrysSigner::random_signer(&config);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![
                create_test_ingress_proof(
                    &first_signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([67_u8; 32]),
                ),
                create_test_ingress_proof(
                    &second_signer,
                    &publish_tx,
                    1,
                    2,
                    H256::from([68_u8; 32]),
                ),
            ]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };
        let epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[
            (first_signer.address(), first_signer.address()),
            (second_signer.address(), second_signer.address()),
        ]);

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &publish_ledger.recovered_signers,
        )
        .expect("both credited proofs participate");
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        assert_eq!(pool, U256::one());
        assert_eq!(rewards.len(), 2);
        assert!(
            rewards
                .values()
                .any(|(amount, _)| amount.into_inner().is_zero())
        );
        for (_, rolling_hash) in rewards.values() {
            assert_eq!(rolling_hash.0, U256::from_be_bytes(publish_tx.id.0));
        }
    }

    #[rstest::rstest]
    #[case::fission_inactive(false)]
    #[case::fission_active(true)]
    fn two_signers_with_one_reward_address_hash_the_tx_once(#[case] fission_active: bool) {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 2;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let mut publish_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(U256::from(10_000_000_u64)),
        );
        publish_tx.id = H256::from([3_u8; 32]);
        assert_ne!(publish_tx.id, H256::zero());

        let first_signer = IrysSigner::random_signer(&config);
        let second_signer = IrysSigner::random_signer(&config);
        let reward_address = IrysAddress::random();
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![
                create_test_ingress_proof(
                    &first_signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([45_u8; 32]),
                ),
                create_test_ingress_proof(
                    &second_signer,
                    &publish_tx,
                    0,
                    1,
                    H256::from([46_u8; 32]),
                ),
            ]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };
        let mut epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[
            (first_signer.address(), reward_address),
            (second_signer.address(), reward_address),
        ]);
        if fission_active {
            epoch_snapshot = crate::test_helpers::with_fission_activated(epoch_snapshot);
        }

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &publish_ledger.recovered_signers,
        )
        .expect("two whole-tx copies decode");
        let (reward, rolling_hash) = rewards.get(&reward_address).expect("redirected reward");
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        let reward_per_proof = pool / U256::from(2);
        let first_proof_reward = reward_per_proof + pool % U256::from(2);
        assert_eq!(reward.into_inner(), first_proof_reward + reward_per_proof);
        assert_eq!(rolling_hash.0, U256::from_be_bytes(publish_tx.id.0));
    }

    #[test]
    fn one_group_per_tx_pays_from_each_tx_pool() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let mut first_tx = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            term_fee,
            Some(U256::from(10_000_000_u64)),
        );
        first_tx.id = H256::from([4_u8; 32]);
        let mut second_tx = first_tx.clone();
        second_tx.id = H256::from([5_u8; 32]);
        assert_ne!(first_tx.id, H256::zero());
        assert_ne!(second_tx.id, H256::zero());
        assert_eq!(first_tx.data_root, second_tx.data_root);
        assert_eq!(first_tx.data_size, second_tx.data_size);

        let proof_signer = IrysSigner::random_signer(&config);
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![first_tx.clone(), second_tx.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(&[
                vec![create_test_ingress_proof(
                    &proof_signer,
                    &first_tx,
                    0,
                    1,
                    H256::from([47_u8; 32]),
                )],
                vec![create_test_ingress_proof(
                    &proof_signer,
                    &second_tx,
                    0,
                    1,
                    H256::from([47_u8; 32]),
                )],
            ])),
            submit_start_offsets: vec![0, 0],
            recovered_signers: Vec::new(),
        };

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &test_epoch_snapshot(),
            &publish_ledger.recovered_signers,
        )
        .expect("each transaction has a proof group");
        let (reward, rolling_hash) = rewards
            .get(&proof_signer.address())
            .expect("proof signer reward");
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("reward pool");
        assert_eq!(reward.into_inner(), pool * U256::from(2));
        assert_eq!(
            rolling_hash.0,
            U256::from_be_bytes(first_tx.id.0) ^ U256::from_be_bytes(second_tx.id.0),
        );
    }

    #[test]
    fn interleaved_commitments_reward() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 1;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let terms = [100_000_u64, 200_000, 300_000, 400_000].map(U256::from);

        let mut first_a = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            terms[0],
            Some(U256::from(10_000_000_u64)),
        );
        let mut second_a = first_a.clone();
        second_a.term_fee = terms[2].into();
        let mut b = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            terms[1],
            Some(U256::from(10_000_000_u64)),
        );
        let mut c = create_data_tx_header(
            &IrysSigner::random_signer(&config),
            terms[3],
            Some(U256::from(10_000_000_u64)),
        );
        b.data_root = irys_types::DataRoot(H256::from([81_u8; 32]));
        c.data_root = irys_types::DataRoot(H256::from([82_u8; 32]));
        assert_ne!(first_a.data_root, b.data_root);
        assert_ne!(first_a.data_root, c.data_root);
        assert_ne!(b.data_root, c.data_root);

        let mut a_signers = [
            IrysSigner::random_signer(&config),
            IrysSigner::random_signer(&config),
        ];
        a_signers.sort_unstable_by_key(IrysSigner::address);
        let mut ids_by_winner = [None, None];
        for byte in 1_u8..=u8::MAX {
            let tx_id = H256::from([byte; 32]);
            let winner = usize::from(
                ingress_proof_credit_order_key(a_signers[1].address(), tx_id)
                    < ingress_proof_credit_order_key(a_signers[0].address(), tx_id),
            );
            ids_by_winner[winner].get_or_insert(tx_id);
            if ids_by_winner.iter().all(Option::is_some) {
                break;
            }
        }
        first_a.id = ids_by_winner[0].expect("a tx id must credit the first signer");
        second_a.id = ids_by_winner[1].expect("a tx id must credit the second signer");
        b.id = H256::from([251_u8; 32]);
        c.id = H256::from([252_u8; 32]);

        let b_signer = IrysSigner::random_signer(&config);
        let c_signer = IrysSigner::random_signer(&config);
        let proofs = vec![
            create_test_ingress_proof(&a_signers[0], &first_a, 0, 1, H256::from([71_u8; 32])),
            create_test_ingress_proof(&b_signer, &b, 0, 1, H256::from([73_u8; 32])),
            create_test_ingress_proof(&a_signers[1], &second_a, 0, 1, H256::from([72_u8; 32])),
            create_test_ingress_proof(&c_signer, &c, 0, 1, H256::from([74_u8; 32])),
        ];
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![first_a.clone(), b.clone(), second_a.clone(), c.clone()],
            proofs: Some(IngressProofsList::from_full_proofs(
                &proofs
                    .into_iter()
                    .map(|proof| vec![proof])
                    .collect::<Vec<_>>(),
            )),
            submit_start_offsets: vec![0, 0, 0, 0],
            recovered_signers: Vec::new(),
        };
        let epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[
            (a_signers[0].address(), a_signers[0].address()),
            (a_signers[1].address(), a_signers[1].address()),
            (b_signer.address(), b_signer.address()),
            (c_signer.address(), c_signer.address()),
        ]);

        let rewards = ShadowTxGenerator::accumulate_ingress_rewards_for_init(
            &publish_ledger,
            &config,
            block_timestamp_secs,
            &epoch_snapshot,
            &publish_ledger.recovered_signers,
        )
        .expect("interleaved commitments decode as four transaction groups");
        let pools = terms.map(|term_fee| {
            config
                .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
                .expect("reward pool")
        });
        for (address, pool, tx_id) in [
            (a_signers[0].address(), pools[0], first_a.id),
            (b_signer.address(), pools[1], b.id),
            (a_signers[1].address(), pools[2], second_a.id),
            (c_signer.address(), pools[3], c.id),
        ] {
            let (amount, rolling_hash) = rewards.get(&address).expect("credited proof reward");
            assert_eq!(amount.into_inner(), pool);
            assert_eq!(rolling_hash.0, U256::from_be_bytes(tx_id.0));
        }
    }

    /// Remote-panic DoS regression: a peer block whose ingress-proof group
    /// contains fewer covering proofs than the stake-clamped required total
    /// must surface as a peer-attributable `Structural` consensus rejection —
    /// never a panic. The decoder walks the peer-controlled proof groups,
    /// so a missing copy must remain an ordinary consensus error.
    #[test]
    fn publish_ingress_short_proof_list_is_structural_not_panic() {
        let mut config = ConsensusConfig::testing();
        // N = 3, but the block will carry only 1 proof for its 1 tx.
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);

        let term_fee = U256::from(100_000_u64);
        // Ample perm_fee so `PublishFeeCharges::new` succeeds and execution
        // reaches the ingress-proof slice (the panic site pre-fix).
        let perm_fee = U256::from(10_000_000_u64);

        let tx_signer = IrysSigner::random_signer(&config);
        let publish_tx = create_data_tx_header(&tx_signer, term_fee, Some(perm_fee));

        let proof_signer = IrysSigner::random_signer(&config);
        let proof =
            create_test_ingress_proof(&proof_signer, &publish_tx, 0, 1, H256::from([22_u8; 32]));

        // One tx, one proof — needs 3, has 1.
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![proof]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };

        let initial_treasury = U256::from(100_000_000_u64);
        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };

        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000_u64);
        let solution_hash = H256::zero();
        // Three stakes, so N stays 3 and one proof is short.
        let epoch_snapshot = with_bystander_stakes(test_epoch_snapshot(), 3);

        // `accumulate_ingress_rewards_for_init` runs inside `new`, so coverage
        // validation must return a clean error here.
        let result = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            initial_treasury,
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        );

        let err = match result {
            Ok(_) => panic!("a short ingress-proof list must be a Structural rejection, not Ok"),
            Err(e) => e,
        };
        assert!(
            matches!(err, ShadowTxGenError::Structural(_)),
            "short ingress-proof list must classify as Structural (peer-attributable \
             consensus rejection) — a panic here is a network-wide DoS; got: {err:?}",
        );
        // Pin the failure to coverage validation so a future earlier `Structural`
        // cannot silently shadow this coverage.
        assert!(
            err.to_string().contains("covering proofs"),
            "Structural error must originate at ingress-proof coverage; got: {err:?}",
        );
    }

    /// The proof list is decoded with the total clamped to the active stakes.
    /// Configured 3, one active stake: one whole-tx copy is a complete list,
    /// and that proof gets the whole reward pool.
    #[test]
    fn publish_ingress_slice_uses_the_stake_clamped_total() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let perm_fee = U256::from(10_000_000_u64);

        let tx_signer = IrysSigner::random_signer(&config);
        let publish_tx = create_data_tx_header(&tx_signer, term_fee, Some(perm_fee));
        let proof_signer = IrysSigner::random_signer(&config);
        let proof =
            create_test_ingress_proof(&proof_signer, &publish_tx, 0, 1, H256::from([32_u8; 32]));
        let publish_ledger = PublishLedgerWithTxs {
            txs: vec![publish_tx],
            proofs: Some(IngressProofsList::from_full_proofs(&[vec![proof]])),
            submit_start_offsets: vec![0],
            recovered_signers: Vec::new(),
        };
        let expired_fees = LedgerExpiryBalanceDelta {
            reward_balance_increment: BTreeMap::new(),
            user_perm_fee_refunds: Vec::new(),
        };
        let epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[(
            proof_signer.address(),
            proof_signer.address(),
        )]);

        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000_u64);
        let solution_hash = H256::zero();
        let generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            U256::from(100_000_000_u64),
            &expired_fees,
            &[],
            &[],
            &epoch_snapshot,
        )
        .expect("one proof is the full clamped list");
        let pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("pool");
        let rewarded: Vec<_> = generator
            .filter_map(Result::ok)
            .filter_map(|meta| match meta.shadow_tx {
                ShadowTransaction::V1 {
                    packet: TransactionPacket::IngressProofReward(increment),
                    ..
                } => Some(increment),
                _ => None,
            })
            .collect();
        assert_eq!(rewarded.len(), 1);
        let target: reth::revm::primitives::Address = proof_signer.address().into();
        let amount: reth::revm::primitives::U256 = pool.into();
        assert_eq!(rewarded[0].target, target);
        assert_eq!(rewarded[0].amount, amount);
    }

    /// Runs the generator over one publish tx per byte offset in `tx_id_offsets`,
    /// all with one data commitment and one proof group per transaction.
    fn ingress_proof_reward_increments_for_txs(
        mut config: ConsensusConfig,
        proof_signers: &[&IrysSigner],
        epoch_snapshot: &EpochSnapshot,
        tx_id_offsets: &[usize],
    ) -> (Vec<DataTransactionHeader>, U256, Vec<BalanceIncrement>) {
        config.hardforks.frontier.number_of_ingress_proofs_total =
            u8::try_from(proof_signers.len()).expect("few signers");
        let block_timestamp_secs = UnixTimestamp::from_secs(0);
        let term_fee = U256::from(100_000_u64);
        let perm_fee = U256::from(10_000_000_u64);

        let tx_signer = IrysSigner::random_signer(&config);
        let mut txs = Vec::with_capacity(tx_id_offsets.len());
        for &offset in tx_id_offsets {
            let mut publish_tx = create_data_tx_header(&tx_signer, term_fee, Some(perm_fee));
            publish_tx.id = H256(std::array::from_fn(|index| {
                u8::try_from(index + offset).expect("32 bytes")
            }));
            txs.push(publish_tx);
        }
        let chunk_count = config
            .data_tree_geometry()
            .expect("geometry")
            .chunk_count(txs[0].data_size)
            .expect("chunk count");
        let mut sorted_signers = proof_signers.to_vec();
        sorted_signers.sort_unstable_by_key(|signer| signer.address());
        let proof_groups = txs
            .iter()
            .map(|tx| {
                sorted_signers
                    .iter()
                    .enumerate()
                    .map(move |(signer_idx, signer)| {
                        create_test_ingress_proof(
                            signer,
                            tx,
                            0,
                            chunk_count,
                            H256::repeat_byte(60 + u8::try_from(signer_idx).expect("few proofs")),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let publish_ledger = PublishLedgerWithTxs {
            txs: txs.clone(),
            proofs: Some(IngressProofsList::from_full_proofs(&proof_groups)),
            submit_start_offsets: (0..txs.len())
                .map(|index| u64::try_from(index).expect("few txs") * u64::from(chunk_count))
                .collect(),
            recovered_signers: Vec::new(),
        };
        let expired_fees = LedgerExpiryBalanceDelta::default();

        let block_height = 101_u64;
        let reward_address = IrysAddress::from([20_u8; 20]);
        let reward_amount = U256::from(5000_u64);
        let solution_hash = H256::zero();
        let generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &reward_amount,
            U256::zero(),
            block_timestamp_secs,
            &solution_hash,
            &config,
            &[],
            &[],
            &[],
            &[],
            &publish_ledger,
            U256::from(100_000_000_u64),
            &expired_fees,
            &[],
            &[],
            epoch_snapshot,
        )
        .expect("generator");
        let reward_pool = config
            .ingress_proof_reward_pool_at(block_timestamp_secs, term_fee)
            .expect("pool");
        let increments = generator
            .map(|result| result.expect("shadow tx"))
            .filter_map(|meta| match meta.shadow_tx {
                ShadowTransaction::V1 {
                    packet: TransactionPacket::IngressProofReward(increment),
                    ..
                } => Some(increment),
                _ => None,
            })
            .collect();
        (txs, reward_pool, increments)
    }

    fn ingress_proof_reward_increments(
        config: ConsensusConfig,
        proof_signers: &[&IrysSigner],
        epoch_snapshot: &EpochSnapshot,
    ) -> (DataTransactionHeader, U256, Vec<BalanceIncrement>) {
        let (txs, reward_pool, increments) =
            ingress_proof_reward_increments_for_txs(config, proof_signers, epoch_snapshot, &[1]);
        (txs[0].clone(), reward_pool, increments)
    }

    /// After Fission, two signers that share one reward address and a third
    /// independent signer all paid for one tx each put the tx id once into
    /// their respective reward address's rolling hash.
    #[test]
    fn fission_hashes_each_tx_once_per_shared_reward_address() {
        let config = ConsensusConfig::testing();
        let first_signer = IrysSigner::random_signer(&config);
        let second_signer = IrysSigner::random_signer(&config);
        let independent_signer = IrysSigner::random_signer(&config);
        let shared_reward_address = IrysAddress::random();
        let independent_reward_address = IrysAddress::random();
        let epoch_snapshot = crate::test_helpers::with_fission_activated(
            test_epoch_snapshot_with_reward_addresses(&[
                (first_signer.address(), shared_reward_address),
                (second_signer.address(), shared_reward_address),
                (independent_signer.address(), independent_reward_address),
            ]),
        );

        let (publish_tx, reward_pool, increments) = ingress_proof_reward_increments(
            config,
            &[&first_signer, &second_signer, &independent_signer],
            &epoch_snapshot,
        );

        assert_eq!(increments.len(), 2);
        let shared_target: reth::revm::primitives::Address = shared_reward_address.into();
        let ind_target: reth::revm::primitives::Address = independent_reward_address.into();
        let tx_id_ref: reth::revm::primitives::B256 = publish_tx.id.into();

        let shared_inc = increments
            .iter()
            .find(|inc| inc.target == shared_target)
            .expect("shared reward increment");
        let ind_inc = increments
            .iter()
            .find(|inc| inc.target == ind_target)
            .expect("independent reward increment");
        assert_eq!(shared_inc.irys_ref, tx_id_ref);
        assert_eq!(ind_inc.irys_ref, tx_id_ref);

        let total: reth::revm::primitives::U256 = reward_pool.into();
        assert_eq!(shared_inc.amount + ind_inc.amount, total);
        assert!(shared_inc.amount > ind_inc.amount);
    }

    /// Before Fission (unscheduled, or scheduled but not activated on the
    /// branch of the parent epoch), two charges to one reward address for one
    /// tx put the tx id into its rolling hash once.
    #[rstest::rstest]
    #[case::fission_unscheduled(false)]
    #[case::fission_pending(true)]
    fn before_fission_shared_reward_address_hashes_the_tx_once(#[case] fission_scheduled: bool) {
        let mut config = ConsensusConfig::testing();
        if fission_scheduled {
            config.hardforks.fission =
                Some(crate::test_helpers::fission_params_for_testing(&config));
        } else {
            // Unscheduled control case: the testing preset now schedules Fission.
            config.hardforks.fission = None;
        }
        let first_signer = IrysSigner::random_signer(&config);
        let second_signer = IrysSigner::random_signer(&config);
        let shared_reward_address = IrysAddress::random();
        let mut epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[
            (first_signer.address(), shared_reward_address),
            (second_signer.address(), shared_reward_address),
        ]);
        let mut node_config = irys_types::NodeConfig::testing();
        *node_config.consensus.get_mut() = config.clone();
        epoch_snapshot.config = irys_types::Config::new_with_random_peer_id(node_config);
        assert_eq!(
            epoch_snapshot.consensus_context().pending_activation(),
            fission_scheduled,
            "epoch snapshot must mirror whether Fission is pending activation"
        );
        assert!(matches!(
            epoch_snapshot.consensus_context().fission(),
            Activation::Inactive
        ));

        let (publish_tx, reward_pool, increments) = ingress_proof_reward_increments(
            config,
            &[&first_signer, &second_signer],
            &epoch_snapshot,
        );

        assert_eq!(increments.len(), 1);
        let amount: reth::revm::primitives::U256 = reward_pool.into();
        assert_eq!(increments[0].amount, amount);
        let tx_id_ref: reth::revm::primitives::B256 = publish_tx.id.into();
        assert_eq!(increments[0].irys_ref, tx_id_ref);
    }

    /// One signer paid once for one tx: Fission does not change the packet.
    #[test]
    fn fission_keeps_the_single_signer_reward_packet() {
        let config = ConsensusConfig::testing();
        let proof_signer = IrysSigner::random_signer(&config);
        let epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[(
            proof_signer.address(),
            proof_signer.address(),
        )]);

        let (publish_tx, _, before_fission) =
            ingress_proof_reward_increments(config.clone(), &[&proof_signer], &epoch_snapshot);
        let (_, _, after_fission) = ingress_proof_reward_increments(
            config,
            &[&proof_signer],
            &crate::test_helpers::with_fission_activated(epoch_snapshot),
        );

        assert_eq!(before_fission.len(), 1);
        let tx_id_ref: reth::revm::primitives::B256 = publish_tx.id.into();
        assert_eq!(before_fission[0].irys_ref, tx_id_ref);
        assert_eq!(after_fission, before_fission);
    }

    #[rstest::rstest]
    #[case::fission_inactive(false)]
    #[case::fission_active(true)]
    fn shared_reward_address_hashes_each_of_several_txs_once(#[case] fission_active: bool) {
        let config = ConsensusConfig::testing();
        let first_signer = IrysSigner::random_signer(&config);
        let second_signer = IrysSigner::random_signer(&config);
        let shared_reward_address = IrysAddress::random();
        let mut epoch_snapshot = test_epoch_snapshot_with_reward_addresses(&[
            (first_signer.address(), shared_reward_address),
            (second_signer.address(), shared_reward_address),
        ]);
        if fission_active {
            epoch_snapshot = crate::test_helpers::with_fission_activated(epoch_snapshot);
        }

        let (txs, _, increments) = ingress_proof_reward_increments_for_txs(
            config,
            &[&first_signer, &second_signer],
            &epoch_snapshot,
            &[1, 101],
        );

        assert_eq!(increments.len(), 1);
        let expected_hash = U256::from_be_bytes(txs[0].id.0) ^ U256::from_be_bytes(txs[1].id.0);
        let expected_ref: reth::revm::primitives::B256 = H256(expected_hash.to_be_bytes()).into();
        assert_eq!(increments[0].irys_ref, expected_ref);
    }

    /// An ingress proof reward sum that overflows is a `TreasuryArithmetic`
    /// error (consensus rejection), not a panic, and leaves the sum unchanged.
    #[test]
    fn ingress_reward_sum_overflow_is_treasury_arithmetic() {
        let mut reward_sum = RewardAmount(U256::MAX);

        let err = reward_sum
            .checked_add_assign(U256::one())
            .expect_err("sum overflows");

        assert!(
            matches!(err, ShadowTxGenError::TreasuryArithmetic(_)),
            "got: {err:?}"
        );
        assert!(
            err.to_string()
                .contains("ingress proof reward sum overflow"),
            "overflow error must identify the reward aggregation site: {err}",
        );
        assert_eq!(reward_sum.into_inner(), U256::MAX);
    }

    /// `ShadowTxGenError::Display` carries the message verbatim with the
    /// variant-specific prefix. Round-trip through `eyre::Report` preserves
    /// the message so producer-side `?` lift keeps the failure debuggable.
    #[test]
    fn shadow_tx_gen_error_display_and_eyre_roundtrip() {
        let cases: Vec<(ShadowTxGenError, &str)> = vec![
            (
                ShadowTxGenError::SnapshotInvariant("bad snapshot".into()),
                "snapshot invariant violation: bad snapshot",
            ),
            (
                ShadowTxGenError::TreasuryArithmetic("overflow".into()),
                "treasury arithmetic: overflow",
            ),
            (
                ShadowTxGenError::SnapshotTreasuryUnderflow("cannot pay 10 from balance 5".into()),
                "snapshot treasury underflow: cannot pay 10 from balance 5",
            ),
            (
                ShadowTxGenError::Structural("missing perm_fee".into()),
                "structural: missing perm_fee",
            ),
        ];
        for (err, expected_msg) in cases {
            let s = err.to_string();
            assert_eq!(s, expected_msg, "Display mismatch for {err:?}");
            // `eyre::Report` has a blanket `From<E: std::error::Error + Send + Sync + 'static>`,
            // so `?` lift works for call sites that return `eyre::Result`.
            let report: eyre::Report = err.into();
            assert_eq!(report.to_string(), expected_msg);
        }
    }
}
