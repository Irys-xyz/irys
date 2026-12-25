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
    if !input.publish_ledger.txs.is_empty()
        && !input
            .ledger_expiry_balance_delta
            .user_perm_fee_refunds
            .is_empty()
    {
        let publish_ids: std::collections::HashSet<_> =
            input.publish_ledger.txs.iter().map(|tx| tx.id).collect();
        let has_overlap = input
            .ledger_expiry_balance_delta
            .user_perm_fee_refunds
            .iter()
            .any(|(refund_tx_id, _, _)| publish_ids.contains(refund_tx_id));
        if has_overlap {
            let refund_ids: std::collections::HashSet<_> = input
                .ledger_expiry_balance_delta
                .user_perm_fee_refunds
                .iter()
                .map(|(refund_tx_id, _, _)| *refund_tx_id)
                .collect();
            if let Some(tx) = input
                .publish_ledger
                .txs
                .iter()
                .find(|tx| refund_ids.contains(&tx.id))
            {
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
    use irys_domain::StakeEntry;
    use irys_types::ingress::{IngressProof, IngressProofV2};
    use irys_types::irys::IrysSigner;
    use irys_types::{
        CommitmentStatus, CommitmentTransactionV2, CommitmentTypeV1, IrysSignature, Signature,
    };

    const TS0: UnixTimestamp = UnixTimestamp::from_secs(0);

    struct ShadowFixture {
        config: ConsensusConfig,
        block_height: u64,
        reward_address: IrysAddress,
        reward_amount: U256,
        treasury_reward_share: U256,
        commitments: Vec<CommitmentTransaction>,
        submit_txs: Vec<DataTransactionHeader>,
        publish_ledger: PublishLedgerWithTxs,
        initial_treasury: U256,
        expired_fees: LedgerExpiryBalanceDelta,
        epoch_snapshot: EpochSnapshot,
    }

    impl ShadowFixture {
        fn new(config: ConsensusConfig) -> Self {
            Self {
                config,
                block_height: 101,
                reward_address: IrysAddress::from([20_u8; 20]),
                reward_amount: U256::from(5000),
                treasury_reward_share: U256::zero(),
                commitments: Vec::new(),
                submit_txs: Vec::new(),
                publish_ledger: PublishLedgerWithTxs::default(),
                initial_treasury: U256::from(2_000_000),
                expired_fees: LedgerExpiryBalanceDelta::default(),
                epoch_snapshot: EpochSnapshot::default(),
            }
        }

        fn generator(&self) -> Result<ShadowTxGenerator> {
            ShadowTxGenerator::new(
                &self.block_height,
                &self.reward_address,
                &self.reward_amount,
                self.treasury_reward_share,
                TS0,
                &H256::zero(),
                &self.config,
                &self.commitments,
                &self.submit_txs,
                &[],
                &[],
                &self.publish_ledger,
                self.initial_treasury,
                &self.expired_fees,
                &[],
                &[],
                &self.epoch_snapshot,
            )
        }

        fn collect_all(&self) -> Result<(Vec<ShadowMetadata>, U256)> {
            let mut generator = self.generator()?;
            let txs = generator.by_ref().collect::<Result<Vec<_>>>()?;
            Ok((txs, generator.treasury_balance()))
        }
    }

    fn cfg_n(n: u8) -> ConsensusConfig {
        let mut cfg = ConsensusConfig::testing();
        cfg.hardforks.frontier.number_of_ingress_proofs_total = n;
        cfg
    }

    fn shadow(packet: TransactionPacket, transaction_fee: u128) -> ShadowMetadata {
        ShadowMetadata {
            shadow_tx: ShadowTransaction::new_v1(packet, H256::zero().into()),
            transaction_fee,
        }
    }

    fn block_reward(amount: U256) -> ShadowMetadata {
        shadow(
            TransactionPacket::BlockReward(BlockRewardIncrement {
                amount: amount.into(),
            }),
            0,
        )
    }

    fn ingress_rewards(txs: &[ShadowMetadata]) -> Vec<BalanceIncrement> {
        txs.iter()
            .filter_map(|m| match &m.shadow_tx {
                ShadowTransaction::V1 {
                    packet: TransactionPacket::IngressProofReward(inc),
                    ..
                } => Some(inc.clone()),
                _ => None,
            })
            .collect()
    }

    fn insert_stake(snap: &mut EpochSnapshot, signer: IrysAddress, reward_address: IrysAddress) {
        snap.commitment_state.stake_commitments.insert(
            signer,
            StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer,
                amount: U256::from(1000),
                reward_address,
            },
        );
    }

    /// `snap` plus `count` active stakes that sign no proof, so a test's
    /// configured ingress-proof total is not clamped below what it exercises.
    fn with_bystanders(mut snap: EpochSnapshot, count: usize) -> EpochSnapshot {
        for _ in 0..count {
            let addr = IrysAddress::random();
            insert_stake(&mut snap, addr, addr);
        }
        snap
    }

    fn snap_rewards(pairs: &[(IrysAddress, IrysAddress)]) -> EpochSnapshot {
        let mut snap = EpochSnapshot::default();
        for &(s, r) in pairs {
            insert_stake(&mut snap, s, r);
        }
        snap
    }

    fn self_staked(signers: &[&IrysSigner]) -> EpochSnapshot {
        let mut snap = EpochSnapshot::default();
        for s in signers {
            insert_stake(&mut snap, s.address(), s.address());
        }
        snap
    }

    fn make_commitment(ty: CommitmentTypeV1, value: U256, fee: u64) -> CommitmentTransaction {
        let cfg = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&cfg);
        CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                id: H256::from([7_u8; 32]),
                commitment_type: ty.into(),
                anchor: H256::from([8_u8; 32]),
                signer: signer.address(),
                value,
                fee,
                signature: IrysSignature::new(Signature::try_from([0_u8; 65].as_slice()).unwrap()),
                chain_id: cfg.chain_id,
            },
            metadata: Default::default(),
        })
    }

    fn make_tx(
        cfg: &ConsensusConfig,
        term_fee: U256,
        perm_fee: Option<U256>,
        data_len: usize,
    ) -> DataTransactionHeader {
        let signer = IrysSigner::random_signer(cfg);
        let actual_perm = perm_fee.unwrap_or_else(|| {
            let n = cfg.hardforks.number_of_ingress_proofs_total_at(TS0);
            let per =
                (term_fee * cfg.immediate_tx_inclusion_reward_percent.amount) / U256::from(10000);
            U256::from(1_000_000) + per * U256::from(n)
        });
        let mut hdr = signer
            .create_publish_transaction(
                vec![0_u8; data_len],
                H256::from([9; 32]),
                actual_perm.into(),
                term_fee.into(),
            )
            .expect("create publish tx")
            .header;
        hdr.perm_fee = perm_fee.map(Into::into);
        hdr
    }

    fn proof(
        signer: &IrysSigner,
        tx: &DataTransactionHeader,
        chunk_start: u32,
        chunk_end: u32,
        anchor_byte: u8,
    ) -> IngressProof {
        let mut p = IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            tx_id: tx.id,
            data_root: tx.data_root,
            data_size: tx.data_size,
            chunk_start,
            chunk_end,
            ingress_root: irys_types::IngressRoot(H256::from([12_u8; 32])),
            chain_id: tx.chain_id,
            anchor: H256::from([anchor_byte; 32]),
        });
        signer.sign_ingress_proof(&mut p).expect("sign proof");
        p
    }

    fn publish_ledger(
        txs: Vec<DataTransactionHeader>,
        groups: &[Vec<IngressProof>],
        offsets: Vec<u64>,
    ) -> PublishLedgerWithTxs {
        PublishLedgerWithTxs {
            txs,
            proofs: Some(IngressProofsList::from_full_proofs(groups)),
            submit_start_offsets: offsets,
            recovered_signers: Vec::new(),
        }
    }

    fn enable_delta(config: &mut ConsensusConfig) {
        use irys_types::hardfork_config::Delta;
        config.hardforks.delta = Some(Delta {
            activation_timestamp: TS0,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
    }

    fn reward_increments_for_txs(
        mut config: ConsensusConfig,
        proof_signers: &[&IrysSigner],
        epoch_snapshot: &EpochSnapshot,
        tx_id_offsets: &[usize],
    ) -> (Vec<DataTransactionHeader>, U256, Vec<BalanceIncrement>) {
        config.hardforks.frontier.number_of_ingress_proofs_total = proof_signers.len() as u8;
        let term_fee = U256::from(100_000_u64);
        let base = make_tx(&config, term_fee, Some(U256::from(10_000_000_u64)), 32);
        let txs: Vec<_> = tx_id_offsets
            .iter()
            .map(|&off| {
                let mut tx = base.clone();
                tx.id = H256(std::array::from_fn(|i| (i + off) as u8));
                tx
            })
            .collect();
        let chunks = config
            .data_tree_geometry()
            .unwrap()
            .chunk_count(base.data_size)
            .unwrap();
        let mut sorted = proof_signers.to_vec();
        sorted.sort_unstable_by_key(|s| s.address());
        let groups: Vec<Vec<_>> = txs
            .iter()
            .map(|tx| {
                sorted
                    .iter()
                    .enumerate()
                    .map(|(i, s)| proof(s, tx, 0, chunks, 60 + i as u8))
                    .collect()
            })
            .collect();
        let offsets = (0..txs.len())
            .map(|i| i as u64 * u64::from(chunks))
            .collect();
        let mut fx = ShadowFixture::new(config.clone());
        fx.initial_treasury = U256::from(100_000_000_u64);
        fx.epoch_snapshot = epoch_snapshot.clone();
        fx.publish_ledger = publish_ledger(txs.clone(), &groups, offsets);
        let (shadow_txs, _) = fx.collect_all().expect("shadow txs");
        let pool = config.ingress_proof_reward_pool_at(TS0, term_fee).unwrap();
        (txs, pool, ingress_rewards(&shadow_txs))
    }

    #[test]
    fn header_reward_treasury_share_and_address_invariance() {
        // 1. Header-only: emits BlockReward with fee 0, treasury unchanged.
        let fx = ShadowFixture::new(ConsensusConfig::testing());
        let (txs, treasury) = fx.collect_all().expect("header only");
        assert_eq!(txs, vec![block_reward(fx.reward_amount)]);
        assert_eq!(treasury, fx.initial_treasury);

        // 2. Treasury share raises treasury by exact amount; BlockReward pays miner part only.
        let mut share_fx = ShadowFixture::new(ConsensusConfig::testing());
        share_fx.reward_amount = U256::from(50);
        share_fx.treasury_reward_share = U256::from(51);
        let (txs, treasury) = share_fx.collect_all().expect("treasury share");
        assert_eq!(txs, vec![block_reward(U256::from(50))]);
        assert_eq!(treasury, share_fx.initial_treasury + U256::from(51));

        // 3. Treasury share overflow is a peer-attributable TreasuryArithmetic error.
        let mut ov = ShadowFixture::new(ConsensusConfig::testing());
        ov.treasury_reward_share = U256::one();
        ov.initial_treasury = U256::MAX;
        assert!(matches!(
            ov.generator().unwrap().next(),
            Some(Err(ShadowTxGenError::TreasuryArithmetic(_)))
        ));

        // 4. H2 (partial): BlockReward is amount-only; changing reward_address leaves it unchanged.
        let (addr_a, addr_b) = (IrysAddress::from([0xAA; 20]), IrysAddress::from([0xBB; 20]));
        assert_ne!(addr_a, addr_b);
        let first_for = |addr| {
            let mut fx = ShadowFixture::new(ConsensusConfig::testing());
            fx.reward_address = addr;
            fx.generator().unwrap().next().unwrap().unwrap()
        };
        let (a, b) = (first_for(addr_a), first_for(addr_b));
        assert_eq!(a, b);
        assert_eq!(a, block_reward(U256::from(5000)));
    }

    #[test]
    fn commitments_and_submit_storage_fees() {
        // 1. All four v1 commitment types: Stake/Pledge debit value+fee, Unstake/Unpledge fee-only.
        let (s_val, s_fee, p_val, p_fee) =
            (U256::from(100_000), 1000_u64, U256::from(100_000), 500_u64);
        let mut fx = ShadowFixture::new(ConsensusConfig::testing());
        fx.commitments = vec![
            make_commitment(CommitmentTypeV1::Stake, s_val, s_fee),
            make_commitment(
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: 2,
                },
                p_val,
                p_fee,
            ),
            make_commitment(CommitmentTypeV1::Unstake, s_val, s_fee),
            make_commitment(
                CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing: 1,
                    partition_hash: [0_u8; 32].into(),
                },
                p_val,
                p_fee,
            ),
        ];
        let c = &fx.commitments;
        let expected = vec![
            block_reward(fx.reward_amount),
            shadow(
                TransactionPacket::Stake(BalanceDecrement {
                    amount: s_val.into(),
                    target: c[0].signer().into(),
                    irys_ref: c[0].id().into(),
                }),
                s_fee as u128,
            ),
            shadow(
                TransactionPacket::Pledge(BalanceDecrement {
                    amount: p_val.into(),
                    target: c[1].signer().into(),
                    irys_ref: c[1].id().into(),
                }),
                p_fee as u128,
            ),
            shadow(
                TransactionPacket::UnstakeDebit(UnstakeDebit {
                    target: c[2].signer().into(),
                    irys_ref: c[2].id().into(),
                }),
                s_fee as u128,
            ),
            shadow(
                TransactionPacket::Unpledge(irys_reth::shadow_tx::UnpledgeDebit {
                    target: c[3].signer().into(),
                    irys_ref: c[3].id().into(),
                }),
                p_fee as u128,
            ),
        ];
        assert_eq!(fx.collect_all().unwrap().0, expected);

        // 2. Submit tx without perm_fee: debits term_fee_treasury, priority fee = producer reward.
        let cfg = ConsensusConfig::testing();
        let term_fee = U256::from(20_000);
        let tx = make_tx(&cfg, term_fee, None, 32);
        let tc = TermFeeCharges::new(term_fee.into(), &cfg).unwrap();
        let mut sfx = ShadowFixture::new(cfg);
        sfx.submit_txs = vec![tx.clone()];
        let (actual, treasury) = sfx.collect_all().unwrap();
        assert_eq!(
            actual,
            vec![
                block_reward(sfx.reward_amount),
                shadow(
                    TransactionPacket::StorageFees(BalanceDecrement {
                        amount: tc.term_fee_treasury.into(),
                        target: tx.signer.into(),
                        irys_ref: tx.id.into(),
                    }),
                    tc.block_producer_reward.try_into().unwrap(),
                ),
            ]
        );
        assert_eq!(treasury, sfx.initial_treasury + tc.term_fee_treasury);
    }

    /// Pre-Delta vs Delta treasury accounting for Publish inclusion, promotion,
    /// refund, and pre-Delta-priced txs promoted under Delta.
    #[rstest::rstest]
    #[case::pre_delta_inclusion(false, false, false)]
    #[case::delta_inclusion(true, false, false)]
    #[case::delta_promotion(true, true, false)]
    #[case::delta_refund(true, false, true)]
    fn publish_delta_treasury_accounting(
        #[case] delta_active: bool,
        #[case] promote: bool,
        #[case] refund: bool,
    ) {
        let mut cfg = cfg_n(1);
        if delta_active {
            enable_delta(&mut cfg);
        } else {
            cfg.hardforks.delta = None;
        }
        let (term_fee, perm_fee) = (U256::from(30_000), U256::from(1_000_000));
        let tx = make_tx(&cfg, term_fee, Some(perm_fee), 32);
        let term_t = TermFeeCharges::new(term_fee.into(), &cfg)
            .unwrap()
            .term_fee_treasury;
        let reward = PublishFeeCharges::new(
            perm_fee.into(),
            cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap(),
        )
        .unwrap()
        .ingress_proof_reward;
        assert!(reward > U256::zero());

        let mut fx = ShadowFixture::new(cfg.clone());
        fx.initial_treasury = U256::from(20_000_000);
        fx.submit_txs = vec![tx.clone()];
        if promote {
            let ps = IrysSigner::random_signer(&cfg);
            fx.publish_ledger = publish_ledger(
                vec![tx.clone()],
                &[vec![proof(&ps, &tx, 0, 1, 14)]],
                vec![0],
            );
        }
        if refund {
            fx.expired_fees.user_perm_fee_refunds = vec![(tx.id, perm_fee, tx.signer)];
        }
        let (_, after) = fx.collect_all().unwrap();
        let expected = match (delta_active, promote, refund) {
            (false, false, false) | (true, true, false) => {
                fx.initial_treasury + term_t + perm_fee - reward
            }
            (true, false, false) => fx.initial_treasury + term_t + perm_fee,
            (true, false, true) => fx.initial_treasury + term_t,
            _ => unreachable!(),
        };
        assert_eq!(after, expected);
    }

    #[test]
    fn publish_promotion_pays_one_pool_from_delta_for_tx_priced_before_delta() {
        let mut cfg = cfg_n(3);
        enable_delta(&mut cfg);
        let term_fee = U256::from(30_000);
        let share = TermFeeCharges::new(term_fee.into(), &cfg)
            .unwrap()
            .block_producer_reward;
        let tx = make_tx(
            &cfg,
            term_fee,
            Some(U256::from(1_000_000) + share * U256::from(3)),
            32,
        );
        let proofs: Vec<_> = (0_u8..3)
            .map(|i| proof(&IrysSigner::random_signer(&cfg), &tx, 0, 1, 14 + i))
            .collect();
        let mut fx = ShadowFixture::new(cfg);
        fx.initial_treasury = U256::from(20_000_000);
        fx.epoch_snapshot = with_bystanders(EpochSnapshot::default(), 3);
        fx.publish_ledger = publish_ledger(vec![tx], &[proofs], vec![0]);
        let (txs, treasury) = fx
            .collect_all()
            .expect("N-share perm fee covers Delta pool");
        let paid = ingress_rewards(&txs)
            .into_iter()
            .fold(U256::zero(), |a, inc| {
                a + U256::from_le_bytes(inc.amount.to_le_bytes())
            });
        assert_eq!(paid, share);
        assert_eq!(treasury, fx.initial_treasury - share);
    }

    #[test]
    fn expired_ledger_fees_and_refunds() {
        // 1. Miner rewards sorted by address + deducted from treasury.
        let mut fx = ShadowFixture::new(ConsensusConfig::testing());
        fx.initial_treasury = U256::from(10_000_000);
        for (b, amt, hb) in [(10_u8, 1000_u64, 1_u8), (11, 2000, 2), (12, 1500, 3)] {
            fx.expired_fees.reward_balance_increment.insert(
                IrysAddress::from([b; 20]),
                (U256::from(amt), RollingHash(U256::from_be_bytes([hb; 32]))),
            );
        }
        let mut exp = vec![block_reward(fx.reward_amount)];
        for (m, (amt, h)) in &fx.expired_fees.reward_balance_increment {
            exp.push(shadow(
                TransactionPacket::TermFeeReward(BalanceIncrement {
                    amount: Uint::from_le_bytes(amt.to_le_bytes()),
                    target: (*m).into(),
                    irys_ref: H256::from(h.to_bytes()).into(),
                }),
                0,
            ));
        }
        let (actual, treasury) = fx.collect_all().unwrap();
        assert_eq!(actual, exp);
        assert_eq!(treasury, fx.initial_treasury - U256::from(4500));

        // 2. User perm fee refunds in tx_id order + deducted from treasury.
        let mut rfx = ShadowFixture::new(ConsensusConfig::testing());
        rfx.initial_treasury = U256::from(10_000_000);
        let (u1, u2) = (IrysAddress::from([30; 20]), IrysAddress::from([31; 20]));
        rfx.expired_fees.user_perm_fee_refunds = vec![
            (H256::from([40; 32]), U256::from(500), u1),
            (H256::from([41; 32]), U256::from(700), u1),
            (H256::from([42; 32]), U256::from(300), u2),
        ];
        let mut exp = vec![block_reward(rfx.reward_amount)];
        for (id, amt, u) in &rfx.expired_fees.user_perm_fee_refunds {
            exp.push(shadow(
                TransactionPacket::PermFeeRefund(BalanceIncrement {
                    amount: Uint::from_le_bytes(amt.to_le_bytes()),
                    target: (*u).into(),
                    irys_ref: (*id).into(),
                }),
                0,
            ));
        }
        let (actual, treasury) = rfx.collect_all().unwrap();
        assert_eq!(actual, exp);
        assert_eq!(treasury, rfx.initial_treasury - U256::from(1500));

        // 3. Empty expired fees: only BlockReward, treasury unchanged.
        let mut efx = ShadowFixture::new(ConsensusConfig::testing());
        efx.initial_treasury = U256::from(10_000_000);
        let (actual, treasury) = efx.collect_all().unwrap();
        assert_eq!(actual, vec![block_reward(efx.reward_amount)]);
        assert_eq!(treasury, efx.initial_treasury);
    }

    /// DoS-vector regression: publish-ledger ingress-proof reward underflow MUST
    /// classify as `TreasuryArithmetic` (peer-attributable consensus rejection)
    /// — never `SnapshotTreasuryUnderflow` (node fault) — both when prior
    /// snapshot-derived expired-ledger payouts drained the treasury (epoch path)
    /// and when the treasury started below the reward (non-epoch path).
    #[rstest::rstest]
    #[case::after_expired_ledger_payout(true)]
    #[case::without_snapshot_taint(false)]
    fn publish_ingress_underflow_is_peer_attributable(#[case] with_expired_payout: bool) {
        let cfg = cfg_n(1);
        let term_fee = U256::from(100_000_u64);
        let reward_total =
            (term_fee * cfg.immediate_tx_inclusion_reward_percent.amount) / U256::from(10_000);
        assert!(reward_total > U256::zero());
        let tx = make_tx(&cfg, term_fee, Some(reward_total + U256::one()), 32);
        let p = proof(&IrysSigner::random_signer(&cfg), &tx, 0, 1, 22);
        let mut fx = ShadowFixture::new(cfg);
        fx.publish_ledger = publish_ledger(vec![tx], &[vec![p]], vec![0]);
        if with_expired_payout {
            fx.initial_treasury = U256::from(1_000_u64);
            fx.expired_fees.reward_balance_increment.insert(
                IrysAddress::from([42; 20]),
                (
                    fx.initial_treasury - U256::one(),
                    RollingHash(U256::from_be_bytes([7; 32])),
                ),
            );
        } else {
            fx.initial_treasury = U256::one();
        }
        let err = fx
            .generator()
            .expect("underflow occurs during iteration")
            .find_map(Result::err)
            .expect("publish phase must surface underflow");
        assert!(
            matches!(err, ShadowTxGenError::TreasuryArithmetic(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("ingress proof reward underflow"), "{msg}");
        assert!(msg.contains(&fx.block_height.to_string()), "{msg}");
    }

    #[test]
    fn publish_reward_redirection_and_range_payout_rules() {
        // 1. Reward redirection + disjoint proof aggregation per signer + deterministic sorting.
        {
            let cfg = cfg_n(3);
            let term_fee = U256::from(30_000);
            let per =
                (term_fee * cfg.immediate_tx_inclusion_reward_percent.amount) / U256::from(10000);
            let perm_fee = U256::from(1_000_000) + per * U256::from(3);
            let tx = make_tx(
                &cfg,
                term_fee,
                Some(perm_fee),
                (cfg.chunk_size * 2) as usize,
            );
            let (s1, s2, s3) = (
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
            );
            let mut signed = vec![
                (proof(&s1, &tx, 0, 2, 14), s1.address()),
                (proof(&s2, &tx, 0, 1, 15), s2.address()),
                (proof(&s3, &tx, 0, 2, 16), s3.address()),
                (proof(&s2, &tx, 1, 2, 17), s2.address()),
            ];
            signed.sort_by_key(|(p, s)| (p.chunk_start, *s));
            let (proofs, signers): (Vec<_>, Vec<_>) = signed.into_iter().unzip();
            check_group_order(
                0,
                &IngressProofGroup {
                    tx_id: tx.id,
                    tx_index: 0,
                    data_root: tx.data_root,
                    data_size: tx.data_size,
                    proofs: proofs.as_slice().into(),
                },
                &signers,
                cfg.hardforks
                    .max_ingress_proofs_per_signer_per_tx_at(TS0)
                    .into(),
            )
            .expect("valid production proof group");

            let (dest1, dest2) = (IrysAddress::random(), IrysAddress::random());
            let dests = BTreeMap::from([
                (s1.address(), dest1),
                (s2.address(), dest2),
                (s3.address(), s3.address()),
            ]);
            let tc = TermFeeCharges::new(term_fee.into(), &cfg).unwrap();
            let pool = PublishFeeCharges::new(
                perm_fee.into(),
                cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap(),
            )
            .unwrap()
            .ingress_proof_reward;
            let denom = U256::from(3 * tx.data_size);
            let mut amts: Vec<_> = signers
                .iter()
                .map(|s| {
                    let bytes = if *s == s2.address() {
                        cfg.chunk_size
                    } else {
                        tx.data_size
                    };
                    pool * U256::from(bytes) / denom
                })
                .collect();
            let alloc = amts.iter().copied().fold(U256::zero(), |a, b| a + b);
            amts[0] += pool - alloc;
            let mut by_dest = BTreeMap::<IrysAddress, U256>::new();
            for (s, amt) in signers.iter().zip(amts) {
                *by_dest.entry(dests[s]).or_default() += amt;
            }

            let mut fx = ShadowFixture::new(cfg);
            fx.initial_treasury = U256::from(20_000_000);
            fx.submit_txs = vec![tx.clone()];
            fx.publish_ledger = PublishLedgerWithTxs {
                txs: vec![tx.clone()],
                proofs: Some(IngressProofsList::from_full_proofs(&[proofs])),
                submit_start_offsets: vec![0],
                recovered_signers: vec![signers],
            };
            fx.epoch_snapshot = with_bystanders(
                snap_rewards(&[
                    (s1.address(), dest1),
                    (s2.address(), dest2),
                    (s3.address(), s3.address()),
                ]),
                1,
            );
            let mut expected = vec![
                block_reward(fx.reward_amount),
                shadow(
                    TransactionPacket::StorageFees(BalanceDecrement {
                        amount: (tc.term_fee_treasury + perm_fee).into(),
                        target: tx.signer.into(),
                        irys_ref: tx.id.into(),
                    }),
                    tc.block_producer_reward.try_into().unwrap(),
                ),
            ];
            for (dest, amt) in by_dest {
                expected.push(shadow(
                    TransactionPacket::IngressProofReward(BalanceIncrement {
                        amount: amt.into(),
                        target: dest.into(),
                        irys_ref: H256::from(tx.id.0).into(),
                    }),
                    0,
                ));
            }
            assert_eq!(fx.collect_all().unwrap().0, expected);
        }

        // 2. Range proofs are paid proportionally to credited bytes (partial tail chunk).
        {
            let mut cfg = cfg_n(1);
            cfg.chunk_size = 16;
            let term_fee = U256::from(100_000_u64);
            let mut tx = make_tx(&cfg, term_fee, Some(U256::from(10_000_000_u64)), 32);
            tx.id = H256::from([1; 32]);
            tx.data_size = 24;
            let (s1, s2) = (
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
            );
            let ledger = publish_ledger(
                vec![tx.clone()],
                &[vec![proof(&s1, &tx, 0, 1, 41), proof(&s2, &tx, 1, 2, 42)]],
                vec![0],
            );
            let rewards =
                accumulate_ingress_rewards(&ledger, &cfg, TS0, &EpochSnapshot::default(), &[])
                    .unwrap();
            let pool = cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap();
            let r2 = pool * U256::from(8) / U256::from(24);
            assert_eq!(rewards[&s1.address()].0.into_inner(), pool - r2);
            assert_eq!(rewards[&s2.address()].0.into_inner(), r2);
        }

        // 3. Extra coverage credits by deterministic credit-order key, not list order.
        {
            let cfg = cfg_n(2);
            let term_fee = U256::from(100_000_u64);
            let mut tx = make_tx(&cfg, term_fee, Some(U256::from(10_000_000_u64)), 32);
            tx.id = H256::from([61; 32]);
            let mut signers: Vec<_> = (0..3).map(|_| IrysSigner::random_signer(&cfg)).collect();
            signers.sort_unstable_by_key(IrysSigner::address);
            let proofs: Vec<_> = signers
                .iter()
                .enumerate()
                .map(|(i, s)| proof(s, &tx, 0, 1, 62 + i as u8))
                .collect();
            let ledger = publish_ledger(vec![tx.clone()], &[proofs], vec![0]);
            let refs: Vec<_> = signers.iter().collect();
            let rewards =
                accumulate_ingress_rewards(&ledger, &cfg, TS0, &self_staked(&refs), &[]).unwrap();
            let mut order = [0, 1, 2];
            order.sort_unstable_by_key(|&i| {
                ingress_proof_credit_order_key(signers[i].address(), tx.id)
            });
            assert!(!rewards.contains_key(&signers[order[2]].address()));
            let sum = rewards
                .values()
                .fold(U256::zero(), |a, (r, _)| a + r.into_inner());
            assert_eq!(
                sum,
                cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap()
            );
        }

        // 4. Zero-amount credited proof still participates and records tx id in rolling hash.
        {
            let mut cfg = cfg_n(1);
            cfg.chunk_size = 16;
            let term_fee = U256::from(20_u64);
            let mut tx = make_tx(&cfg, term_fee, Some(U256::from(10_000_000_u64)), 32);
            tx.id = H256::from([66; 32]);
            tx.data_size = 32;
            let (s1, s2) = (
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
            );
            let ledger = publish_ledger(
                vec![tx.clone()],
                &[vec![proof(&s1, &tx, 0, 1, 67), proof(&s2, &tx, 1, 2, 68)]],
                vec![0],
            );
            let rewards =
                accumulate_ingress_rewards(&ledger, &cfg, TS0, &self_staked(&[&s1, &s2]), &[])
                    .unwrap();
            assert_eq!(
                cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap(),
                U256::one()
            );
            assert_eq!(rewards.len(), 2);
            assert!(rewards.values().any(|(a, _)| a.into_inner().is_zero()));
            for (_, hash) in rewards.values() {
                assert_eq!(hash.0, U256::from_be_bytes(tx.id.0));
            }
        }
    }

    #[test]
    fn publish_placement_assignees_and_multi_tx_groups() {
        // 1. Placement-specific Submit assignees + recovered_signers artifact consumption.
        {
            let mut nc = irys_types::NodeConfig::testing();
            let c = nc.consensus.get_mut();
            c.chunk_size = 32;
            c.num_chunks_in_partition = 2;
            c.hardforks.frontier.number_of_ingress_proofs_total = 1;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 1;
            let snap_cfg = irys_types::Config::new_with_random_peer_id(nc);
            let cfg = snap_cfg.consensus.clone();
            let term_fee = U256::from(100_000_u64);
            let mut tx1 = make_tx(&cfg, term_fee, Some(U256::from(10_000_000_u64)), 32);
            tx1.id = H256::repeat_byte(71);
            tx1.data_size = 64;
            let mut tx2 = tx1.clone();
            tx2.id = H256::repeat_byte(72);
            let (a1, a2) = (
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
            );
            let mut ledger = publish_ledger(
                vec![tx1.clone(), tx2.clone()],
                &[
                    vec![proof(&a1, &tx1, 0, 2, 73)],
                    vec![proof(&a1, &tx2, 0, 1, 74), proof(&a2, &tx2, 1, 2, 75)],
                ],
                vec![0, 1],
            );
            ledger.recovered_signers = vec![vec![a1.address()], vec![a1.address(), a2.address()]];
            let mut snap = self_staked(&[&a1, &a2]);
            snap.config = snap_cfg;
            for (slot, miner) in [(0, a1.address()), (1, a2.address())] {
                let pa = irys_types::partition::PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: miner,
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(slot),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &ConsensusConfig::testing(),
                    ),
                };
                snap.partition_assignments
                    .data_partitions
                    .insert(pa.partition_hash, pa);
            }
            let rewards =
                accumulate_ingress_rewards(&ledger, &cfg, TS0, &snap, &ledger.recovered_signers)
                    .unwrap();
            let (r1, r2) = (&rewards[&a1.address()], &rewards[&a2.address()]);
            assert_eq!(
                r1.1.0,
                U256::from_be_bytes(tx1.id.0) ^ U256::from_be_bytes(tx2.id.0)
            );
            assert_eq!(r2.1.0, U256::from_be_bytes(tx2.id.0));
            let pool = cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap();
            assert_eq!(r1.0.into_inner() + r2.0.into_inner(), pool * U256::from(2));
            assert!(r1.0.into_inner() > r2.0.into_inner());

            // Zeroed signatures still succeed identically when recovered_signers is supplied.
            for p in ledger.proofs.as_mut().unwrap().0.iter_mut().flatten() {
                p.signature = Default::default();
            }
            let from_art =
                accumulate_ingress_rewards(&ledger, &cfg, TS0, &snap, &ledger.recovered_signers)
                    .unwrap();
            let flat = |m: &BTreeMap<IrysAddress, (RewardAmount, RollingHash)>| {
                m.iter()
                    .map(|(a, (r, h))| (*a, r.into_inner(), h.0))
                    .collect::<Vec<_>>()
            };
            assert_eq!(flat(&from_art), flat(&rewards));
        }

        // 2. One group per tx pays from each tx's pool even when data_root/data_size match.
        {
            let cfg = cfg_n(1);
            let term_fee = U256::from(100_000_u64);
            let mut tx1 = make_tx(&cfg, term_fee, Some(U256::from(10_000_000_u64)), 32);
            tx1.id = H256::from([4; 32]);
            let mut tx2 = tx1.clone();
            tx2.id = H256::from([5; 32]);
            let s = IrysSigner::random_signer(&cfg);
            let ledger = publish_ledger(
                vec![tx1.clone(), tx2.clone()],
                &[
                    vec![proof(&s, &tx1, 0, 1, 47)],
                    vec![proof(&s, &tx2, 0, 1, 47)],
                ],
                vec![0, 0],
            );
            let rewards =
                accumulate_ingress_rewards(&ledger, &cfg, TS0, &EpochSnapshot::default(), &[])
                    .unwrap();
            let (amt, hash) = rewards[&s.address()];
            assert_eq!(
                amt.into_inner(),
                cfg.ingress_proof_reward_pool_at(TS0, term_fee).unwrap() * U256::from(2)
            );
            assert_eq!(
                hash.0,
                U256::from_be_bytes(tx1.id.0) ^ U256::from_be_bytes(tx2.id.0)
            );
        }

        // 3. Interleaved commitments with shared data_root pick distinct winning signers per tx.
        {
            let cfg = cfg_n(1);
            let terms = [100_000_u64, 200_000, 300_000, 400_000].map(U256::from);
            let (mut a1, mut b, mut c) = (
                make_tx(&cfg, terms[0], Some(U256::from(10_000_000_u64)), 32),
                make_tx(&cfg, terms[1], Some(U256::from(10_000_000_u64)), 32),
                make_tx(&cfg, terms[3], Some(U256::from(10_000_000_u64)), 32),
            );
            let mut a2 = a1.clone();
            a2.term_fee = terms[2].into();
            b.data_root = irys_types::DataRoot(H256::from([81; 32]));
            c.data_root = irys_types::DataRoot(H256::from([82; 32]));

            let mut a_sig = [
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
            ];
            a_sig.sort_unstable_by_key(IrysSigner::address);
            let mut by_w = [None, None];
            for byte in 1_u8..=u8::MAX {
                let id = H256::from([byte; 32]);
                let w = usize::from(
                    ingress_proof_credit_order_key(a_sig[1].address(), id)
                        < ingress_proof_credit_order_key(a_sig[0].address(), id),
                );
                by_w[w].get_or_insert(id);
                if by_w.iter().all(Option::is_some) {
                    break;
                }
            }
            a1.id = by_w[0].unwrap();
            a2.id = by_w[1].unwrap();
            b.id = H256::from([251; 32]);
            c.id = H256::from([252; 32]);
            let (bs, cs) = (
                IrysSigner::random_signer(&cfg),
                IrysSigner::random_signer(&cfg),
            );
            let ledger = publish_ledger(
                vec![a1.clone(), b.clone(), a2.clone(), c.clone()],
                &[
                    vec![proof(&a_sig[0], &a1, 0, 1, 71)],
                    vec![proof(&bs, &b, 0, 1, 73)],
                    vec![proof(&a_sig[1], &a2, 0, 1, 72)],
                    vec![proof(&cs, &c, 0, 1, 74)],
                ],
                vec![0, 0, 0, 0],
            );
            let snap = self_staked(&[&a_sig[0], &a_sig[1], &bs, &cs]);
            let rewards = accumulate_ingress_rewards(&ledger, &cfg, TS0, &snap, &[]).unwrap();
            let pools = terms.map(|tf| cfg.ingress_proof_reward_pool_at(TS0, tf).unwrap());
            for (addr, pool, id) in [
                (a_sig[0].address(), pools[0], a1.id),
                (bs.address(), pools[1], b.id),
                (a_sig[1].address(), pools[2], a2.id),
                (cs.address(), pools[3], c.id),
            ] {
                let (amt, hash) = rewards[&addr];
                assert_eq!(amt.into_inner(), pool);
                assert_eq!(hash.0, U256::from_be_bytes(id.0));
            }
        }
    }

    #[derive(Clone, Copy)]
    enum FissionMode {
        Unscheduled,
        Pending,
        Active,
    }

    /// Rolling-hash deduplication across Fission lifecycle (unscheduled, pending,
    /// active): one signer with two range proofs, two signers sharing one reward
    /// address (alone, with an independent signer, and across multiple txs), and
    /// single-signer packet invariance.
    #[rstest::rstest]
    #[case::unscheduled(FissionMode::Unscheduled)]
    #[case::pending(FissionMode::Pending)]
    #[case::active(FissionMode::Active)]
    fn fission_and_shared_reward_rolling_hash_matrix(#[case] mode: FissionMode) {
        let mut base_cfg = ConsensusConfig::testing();
        match mode {
            FissionMode::Unscheduled => base_cfg.hardforks.fission = None,
            FissionMode::Pending => {
                base_cfg.hardforks.fission =
                    Some(crate::test_helpers::fission_params_for_testing(&base_cfg));
            }
            FissionMode::Active => {}
        }
        let apply_mode = |mut snap: EpochSnapshot, cfg: &ConsensusConfig| -> EpochSnapshot {
            if matches!(mode, FissionMode::Active) {
                return crate::test_helpers::with_fission_activated(snap);
            }
            let mut nc = irys_types::NodeConfig::testing();
            *nc.consensus.get_mut() = cfg.clone();
            snap.config = irys_types::Config::new_with_random_peer_id(nc);
            assert_eq!(
                snap.consensus_context().pending_activation(),
                matches!(mode, FissionMode::Pending)
            );
            assert!(matches!(
                snap.consensus_context().fission(),
                Activation::Inactive
            ));
            snap
        };

        // 1. Two signers sharing one reward address: single increment, tx hashed once (1 tx & 2 txs).
        let (s1, s2, s3) = (
            IrysSigner::random_signer(&base_cfg),
            IrysSigner::random_signer(&base_cfg),
            IrysSigner::random_signer(&base_cfg),
        );
        let (shared, ind) = (IrysAddress::random(), IrysAddress::random());
        let shared_snap = apply_mode(
            snap_rewards(&[(s1.address(), shared), (s2.address(), shared)]),
            &base_cfg,
        );
        let (txs1, pool, inc1) =
            reward_increments_for_txs(base_cfg.clone(), &[&s1, &s2], &shared_snap, &[1]);
        assert_eq!(inc1.len(), 1);
        assert_eq!(inc1[0].amount, Uint::from_le_bytes(pool.to_le_bytes()));
        assert_eq!(
            inc1[0].irys_ref,
            reth::revm::primitives::B256::from(txs1[0].id)
        );

        let (txs2, _, inc2) =
            reward_increments_for_txs(base_cfg.clone(), &[&s1, &s2], &shared_snap, &[1, 101]);
        assert_eq!(inc2.len(), 1);
        let xor_ref = U256::from_be_bytes(txs2[0].id.0) ^ U256::from_be_bytes(txs2[1].id.0);
        assert_eq!(
            inc2[0].irys_ref,
            reth::revm::primitives::B256::from(H256(xor_ref.to_be_bytes()))
        );

        // 2. Shared reward address + independent signer: both hash tx once, sum == pool, shared > ind.
        let mix_snap = apply_mode(
            snap_rewards(&[
                (s1.address(), shared),
                (s2.address(), shared),
                (s3.address(), ind),
            ]),
            &base_cfg,
        );
        let (txs_m, m_pool, inc_m) =
            reward_increments_for_txs(base_cfg.clone(), &[&s1, &s2, &s3], &mix_snap, &[1]);
        assert_eq!(inc_m.len(), 2);
        let tx_ref: reth::revm::primitives::B256 = txs_m[0].id.into();
        let sh = inc_m
            .iter()
            .find(|i| i.target == reth::revm::primitives::Address::from(shared))
            .unwrap();
        let solo = inc_m
            .iter()
            .find(|i| i.target == reth::revm::primitives::Address::from(ind))
            .unwrap();
        assert_eq!((sh.irys_ref, solo.irys_ref), (tx_ref, tx_ref));
        assert_eq!(
            sh.amount + solo.amount,
            Uint::from_le_bytes(m_pool.to_le_bytes())
        );
        assert!(sh.amount > solo.amount);

        // 3. One signer paid by two disjoint range proofs hashes tx id once.
        {
            base_cfg.chunk_size = 16;
            base_cfg.hardforks.frontier.number_of_ingress_proofs_total = 1;
            let term_fee = U256::from(100_000_u64);
            let mut tx = make_tx(&base_cfg, term_fee, Some(U256::from(10_000_000_u64)), 32);
            tx.id = H256::from([2; 32]);
            tx.data_size = 32;
            let s = IrysSigner::random_signer(&base_cfg);
            let ledger = publish_ledger(
                vec![tx.clone()],
                &[vec![proof(&s, &tx, 0, 1, 43), proof(&s, &tx, 1, 2, 44)]],
                vec![0],
            );
            let snap = apply_mode(self_staked(&[&s]), &base_cfg);
            let (amt, hash) = accumulate_ingress_rewards(&ledger, &base_cfg, TS0, &snap, &[])
                .unwrap()[&s.address()];
            assert_eq!(
                amt.into_inner(),
                base_cfg
                    .ingress_proof_reward_pool_at(TS0, term_fee)
                    .unwrap()
            );
            assert_eq!(hash.0, U256::from_be_bytes(tx.id.0));
        }

        // 4. Single-signer reward packet is identical before and after Fission.
        if matches!(mode, FissionMode::Active) {
            let cfg = ConsensusConfig::testing();
            let snap = self_staked(&[&s1]);
            let (txs_b, _, before) = reward_increments_for_txs(cfg.clone(), &[&s1], &snap, &[1]);
            let (_, _, after) = reward_increments_for_txs(
                cfg,
                &[&s1],
                &crate::test_helpers::with_fission_activated(snap),
                &[1],
            );
            assert_eq!(before.len(), 1);
            assert_eq!(
                before[0].irys_ref,
                reth::revm::primitives::B256::from(txs_b[0].id)
            );
            assert_eq!(after, before);
        }
    }

    #[test]
    fn ingress_structural_errors_stake_clamping_and_error_types() {
        let (term_fee, perm_fee) = (U256::from(100_000_u64), U256::from(10_000_000_u64));

        // 1. Missing submit_start_offsets -> Structural error.
        let cfg1 = cfg_n(1);
        let tx = make_tx(&cfg1, term_fee, Some(perm_fee), 32);
        let p = proof(&IrysSigner::random_signer(&cfg1), &tx, 0, 1, 65);
        let err = accumulate_ingress_rewards(
            &publish_ledger(vec![tx], &[vec![p]], vec![]),
            &cfg1,
            TS0,
            &EpochSnapshot::default(),
            &[],
        )
        .expect_err("missing Submit offset must be rejected");
        assert!(matches!(err, ShadowTxGenError::Structural(_)));

        // 2. Short proof list (N=3, 3 stakes, 1 proof) -> Structural ("covering proofs"), no panic.
        // 3. Same N=3 with 1 active stake -> clamped to 1, succeeds with full pool to signer.
        let cfg3 = cfg_n(3);
        let tx3 = make_tx(&cfg3, term_fee, Some(perm_fee), 32);
        let ps = IrysSigner::random_signer(&cfg3);
        let p3 = proof(&ps, &tx3, 0, 1, 22);
        let ledger = publish_ledger(vec![tx3], &[vec![p3]], vec![0]);

        let mut short_fx = ShadowFixture::new(cfg3.clone());
        short_fx.initial_treasury = U256::from(100_000_000_u64);
        short_fx.publish_ledger = ledger.clone();
        short_fx.epoch_snapshot = with_bystanders(EpochSnapshot::default(), 3);
        let err = short_fx
            .generator()
            .err()
            .expect("short proof list must fail");
        assert!(
            matches!(err, ShadowTxGenError::Structural(_))
                && err.to_string().contains("covering proofs"),
            "{err:?}"
        );

        let mut clamped_fx = ShadowFixture::new(cfg3.clone());
        clamped_fx.initial_treasury = U256::from(100_000_000_u64);
        clamped_fx.publish_ledger = ledger;
        clamped_fx.epoch_snapshot = self_staked(&[&ps]);
        let rewarded = ingress_rewards(&clamped_fx.collect_all().expect("clamped list").0);
        assert_eq!(rewarded.len(), 1);
        assert_eq!(
            rewarded[0].target,
            reth::revm::primitives::Address::from(ps.address())
        );
        assert_eq!(
            rewarded[0].amount,
            Uint::from_le_bytes(
                cfg3.ingress_proof_reward_pool_at(TS0, term_fee)
                    .unwrap()
                    .to_le_bytes()
            )
        );

        // 4. RewardAmount overflow -> TreasuryArithmetic, sum stays unchanged.
        let mut reward_sum = RewardAmount(U256::MAX);
        let err = reward_sum
            .checked_add_assign(U256::one())
            .expect_err("overflow");
        assert!(
            matches!(err, ShadowTxGenError::TreasuryArithmetic(_)),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .contains("ingress proof reward sum overflow"),
            "{err}"
        );
        assert_eq!(reward_sum.into_inner(), U256::MAX);

        // 5. ShadowTxGenError Display & eyre::Report roundtrip across all 4 variants.
        for (err, expected) in [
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
        ] {
            assert_eq!(err.to_string(), expected);
            assert_eq!(eyre::Report::from(err).to_string(), expected);
        }
    }
}
