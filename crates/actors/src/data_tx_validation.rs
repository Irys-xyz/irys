//! Shared structural validation for data transactions.
//!
//! The rules below are enforced identically at mempool ingress
//! (`precheck_data_ingress_common`) and at consensus prevalidation
//! (`prevalidate_block`). Defining them once here keeps the two gates from drifting:
//! a tx ingress accepts is guaranteed to clear the same structural checks at consensus,
//! and a hand-crafted peer block can't smuggle past consensus what ingress would reject.
//!
//! Each call site maps the returned defect to its own error type — `TxIngressError` at
//! ingress, `PreValidationError` at consensus — so only the *rule* is shared, not the
//! layer-specific error.

use irys_types::storage_pricing::{
    Amount, PRECISION_SCALE,
    phantoms::{IrysPrice, Usd},
};
use irys_types::{
    BoundedFee, Config, DataLedger, DataTransactionHeader, U256, UnixTimestamp,
    hardfork_config::Activation,
    transaction::fee_distribution::{PublishFeeCharges, TermFeeCharges},
};

/// Which fee-calculation step failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeKind {
    Term,
    Perm,
}

/// Fee validation defect for a data transaction, shared across mempool ingress,
/// block-production tx selection, and consensus prevalidation so all three gates
/// enforce identical pricing and fee-structure rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataTxFeeDefect {
    InvalidLedger(u32),
    TermLedgerHasPermFee,
    CascadeNotConfigured,
    FeeCalculationFailed { kind: FeeKind, reason: String },
    MissingPermFee,
    InsufficientTermFee { expected: U256, actual: U256 },
    InsufficientPermFee { expected: U256, actual: U256 },
    InvalidTermFeeStructure(String),
    InvalidPermFeeStructure(String),
}

/// Controls check ordering between consensus prevalidation, API ingress, and tx selection:
/// - `Consensus`: treats missing `perm_fee` as `0` and checks `perm_fee` before `term_fee`.
/// - `Ingress`: checks `term_fee` before `perm_fee` and distinguishes missing `perm_fee`.
/// - `Selector`: for Publish, computes both expected fees before checking term sufficiency and
///   perm-fee presence; for term-only ledgers, checks `perm_fee` absence and term-fee structure
///   before EMA pricing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeCheckMode {
    Consensus,
    Ingress,
    Selector,
}

/// Validates that a transaction's `perm_fee` meets the minimum expected amount under consensus
/// semantics: a missing `perm_fee` is treated as zero, and strict less-than is used (so
/// `actual == expected` is accepted).
pub fn check_perm_fee_sufficient(
    actual_perm_fee: Option<BoundedFee>,
    expected: U256,
) -> Result<(), DataTxFeeDefect> {
    let actual = actual_perm_fee.unwrap_or(BoundedFee::zero());
    if actual < expected {
        return Err(DataTxFeeDefect::InsufficientPermFee {
            expected,
            actual: actual.get(),
        });
    }
    Ok(())
}

/// Validates a data transaction's `term_fee` (and `perm_fee` for Publish) against
/// EMA-derived minimum fees.
pub fn validate_data_tx_ema_fees(
    tx: &DataTransactionHeader,
    ledger: DataLedger,
    block_height: u64,
    timestamp_secs: UnixTimestamp,
    pricing_ema: Amount<(IrysPrice, Usd)>,
    config: &Config,
    mode: FeeCheckMode,
) -> Result<(), DataTxFeeDefect> {
    if ledger == DataLedger::Submit {
        return Err(DataTxFeeDefect::InvalidLedger(tx.ledger_id));
    }
    if ledger != DataLedger::Publish {
        if tx.perm_fee.is_some() && mode == FeeCheckMode::Consensus {
            return Err(DataTxFeeDefect::TermLedgerHasPermFee);
        }
        // Check missing Cascade config explicitly so consensus keeps its typed error.
        if mode == FeeCheckMode::Consensus && config.consensus.hardforks.cascade.is_none() {
            return Err(DataTxFeeDefect::CascadeNotConfigured);
        }
    }

    let expected_term_fee = config
        .required_term_fee_at(
            ledger,
            timestamp_secs,
            block_height,
            tx.data_size,
            pricing_ema,
        )
        .map_err(|e| DataTxFeeDefect::FeeCalculationFailed {
            kind: FeeKind::Term,
            reason: e.to_string(),
        })?;

    if mode == FeeCheckMode::Ingress && tx.term_fee < expected_term_fee {
        return Err(DataTxFeeDefect::InsufficientTermFee {
            expected: expected_term_fee,
            actual: tx.term_fee.get(),
        });
    }

    if ledger == DataLedger::Publish {
        // From Delta the proof reward pool is priced on the tx's own term fee. This bound keeps
        // that arithmetic in range for any pool percent <= 1, so perm fee errors have local inputs only.
        if mode == FeeCheckMode::Consensus
            && matches!(
                config.consensus.hardforks.delta_for_block(timestamp_secs),
                Activation::Active(_)
            )
            && tx.term_fee.get() > U256::MAX / PRECISION_SCALE
        {
            return Err(DataTxFeeDefect::InvalidTermFeeStructure(
                "term_fee is too large to price the ingress proof reward pool".to_string(),
            ));
        }

        if mode == FeeCheckMode::Ingress && tx.perm_fee.is_none() {
            return Err(DataTxFeeDefect::MissingPermFee);
        }

        let expected_perm_fee = config
            .required_publish_perm_fee_at(
                timestamp_secs,
                tx.data_size,
                pricing_ema,
                tx.term_fee.get(),
                expected_term_fee,
            )
            .map_err(|e| DataTxFeeDefect::FeeCalculationFailed {
                kind: FeeKind::Perm,
                reason: e.to_string(),
            })?;

        if mode == FeeCheckMode::Selector {
            if tx.term_fee < expected_term_fee {
                return Err(DataTxFeeDefect::InsufficientTermFee {
                    expected: expected_term_fee,
                    actual: tx.term_fee.get(),
                });
            }
            if tx.perm_fee.is_none() {
                return Err(DataTxFeeDefect::MissingPermFee);
            }
        }

        check_perm_fee_sufficient(tx.perm_fee, expected_perm_fee.amount)?;
    }

    if matches!(mode, FeeCheckMode::Consensus | FeeCheckMode::Selector)
        && tx.term_fee < expected_term_fee
    {
        return Err(DataTxFeeDefect::InsufficientTermFee {
            expected: expected_term_fee,
            actual: tx.term_fee.get(),
        });
    }

    Ok(())
}

/// Validates a data transaction's fee distribution structures (`TermFeeCharges` and,
/// for Publish, `PublishFeeCharges`) and rejects `perm_fee` on term-only ledgers.
pub fn validate_data_tx_fee_structure(
    tx: &DataTransactionHeader,
    ledger: DataLedger,
    timestamp_secs: UnixTimestamp,
    config: &Config,
    require_perm_fee_present: bool,
) -> Result<(), DataTxFeeDefect> {
    match ledger {
        DataLedger::Submit => Err(DataTxFeeDefect::InvalidLedger(tx.ledger_id)),
        DataLedger::OneYear | DataLedger::ThirtyDay => {
            if tx.perm_fee.is_some() {
                return Err(DataTxFeeDefect::TermLedgerHasPermFee);
            }
            TermFeeCharges::new(tx.term_fee, &config.consensus)
                .map_err(|e| DataTxFeeDefect::InvalidTermFeeStructure(e.to_string()))?;
            Ok(())
        }
        DataLedger::Publish => {
            let actual_perm_fee = match (require_perm_fee_present, tx.perm_fee) {
                (true, None) => return Err(DataTxFeeDefect::MissingPermFee),
                (_, perm_fee) => perm_fee.unwrap_or(BoundedFee::zero()),
            };
            TermFeeCharges::new(tx.term_fee, &config.consensus)
                .map_err(|e| DataTxFeeDefect::InvalidTermFeeStructure(e.to_string()))?;
            config
                .ingress_proof_reward_pool_at(timestamp_secs, tx.term_fee.get())
                .and_then(|pool| PublishFeeCharges::new(actual_perm_fee, pool))
                .map_err(|e| DataTxFeeDefect::InvalidPermFeeStructure(e.to_string()))?;
            Ok(())
        }
    }
}

/// Full fee validation (EMA pricing + fee distribution structure).
pub fn validate_data_tx_fees(
    tx: &DataTransactionHeader,
    ledger: DataLedger,
    block_height: u64,
    timestamp_secs: UnixTimestamp,
    pricing_ema: Amount<(IrysPrice, Usd)>,
    config: &Config,
    mode: FeeCheckMode,
) -> Result<(), DataTxFeeDefect> {
    // For term-only ledgers in Selector mode, reject `perm_fee` and invalid term-fee structure
    // before running EMA pricing calculation.
    if mode == FeeCheckMode::Selector && ledger != DataLedger::Publish {
        validate_data_tx_fee_structure(tx, ledger, timestamp_secs, config, false)?;
        return validate_data_tx_ema_fees(
            tx,
            ledger,
            block_height,
            timestamp_secs,
            pricing_ema,
            config,
            mode,
        );
    }

    validate_data_tx_ema_fees(
        tx,
        ledger,
        block_height,
        timestamp_secs,
        pricing_ema,
        config,
        mode,
    )?;
    validate_data_tx_fee_structure(
        tx,
        ledger,
        timestamp_secs,
        config,
        matches!(mode, FeeCheckMode::Ingress | FeeCheckMode::Selector),
    )
}

/// A structural defect in a data transaction header, in the order the checks are applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataTxStructuralDefect {
    /// `data_size == 0`: stores no data and would inject a zero-width leaf into the ledger
    /// `tx_root` tree, breaking the unique-start-offset invariant PoA owning-tx recovery
    /// relies on.
    ZeroDataSize,
    /// `prefix_size > data_size`: `prefix_hash` commits to the first `prefix_size` data
    /// bytes, so a prefix longer than the data is a structurally impossible claim.
    PrefixSizeExceedsDataSize { prefix_size: u64, data_size: u64 },
    /// The tx's signed `chain_id` differs from this node's — it was signed for another chain.
    ChainIdMismatch { expected: u64, actual: u64 },
    /// `ceil(data_size / chunk_size) > max_data_tx_chunks`: the transaction's data exceeds
    /// the consensus-enforced maximum size. `chunks` is the tx's chunk count, `max_chunks`
    /// the configured cap.
    DataSizeExceedsMax { chunks: u64, max_chunks: u64 },
}

/// The first structural defect of a data transaction (if any), given the node's
/// `expected_chain_id`. Returns `None` for a well-formed header.
///
/// Shared by mempool ingress and consensus prevalidation so the two gates enforce
/// byte-identical rules. The check order is load-bearing for which defect is reported
/// (zero-size, then oversized prefix, then foreign chain_id, then oversized data), though
/// any defect rejects the transaction either way.
pub fn data_tx_structural_defect(
    tx: &DataTransactionHeader,
    expected_chain_id: u64,
    chunk_size: u64,
    max_data_tx_chunks: u64,
) -> Option<DataTxStructuralDefect> {
    if tx.data_size == 0 {
        return Some(DataTxStructuralDefect::ZeroDataSize);
    }
    if tx.prefix_size > tx.data_size {
        return Some(DataTxStructuralDefect::PrefixSizeExceedsDataSize {
            prefix_size: tx.prefix_size,
            data_size: tx.data_size,
        });
    }
    if tx.chain_id != expected_chain_id {
        return Some(DataTxStructuralDefect::ChainIdMismatch {
            expected: expected_chain_id,
            actual: tx.chain_id,
        });
    }
    // data_size > 0 is guaranteed above, so chunks >= 1 here.
    let chunks = tx.data_size.div_ceil(chunk_size);
    if chunks > max_data_tx_chunks {
        return Some(DataTxStructuralDefect::DataSizeExceedsMax {
            chunks,
            max_chunks: max_data_tx_chunks,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::ConsensusConfig;

    fn header(
        consensus: &ConsensusConfig,
        data_size: u64,
        prefix_size: u64,
        chain_id: u64,
    ) -> DataTransactionHeader {
        let mut h = DataTransactionHeader::new(consensus);
        h.data_size = data_size;
        h.prefix_size = prefix_size;
        h.chain_id = chain_id;
        h
    }

    #[test]
    fn accepts_well_formed_tx() {
        let c = ConsensusConfig::testing();
        // prefix_size == data_size (whole-data prefix) and prefix_size == 0 are both valid.
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 100, 100, c.chain_id),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            None
        );
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 100, 0, c.chain_id),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            None
        );
    }

    #[test]
    fn flags_zero_data_size() {
        let c = ConsensusConfig::testing();
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 0, 0, c.chain_id),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            Some(DataTxStructuralDefect::ZeroDataSize),
        );
    }

    #[test]
    fn flags_prefix_size_exceeding_data_size() {
        let c = ConsensusConfig::testing();
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 100, 101, c.chain_id),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            Some(DataTxStructuralDefect::PrefixSizeExceedsDataSize {
                prefix_size: 101,
                data_size: 100,
            }),
        );
    }

    #[test]
    fn flags_foreign_chain_id() {
        let c = ConsensusConfig::testing();
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 100, 0, c.chain_id + 1),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            Some(DataTxStructuralDefect::ChainIdMismatch {
                expected: c.chain_id,
                actual: c.chain_id + 1,
            }),
        );
    }

    #[test]
    fn check_order_zero_size_then_prefix_then_chain_id() {
        let c = ConsensusConfig::testing();
        // zero data_size wins even when prefix and chain_id are also wrong
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 0, 5, c.chain_id + 1),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            Some(DataTxStructuralDefect::ZeroDataSize),
        );
        // oversized prefix wins over a foreign chain_id when data_size > 0
        assert_eq!(
            data_tx_structural_defect(
                &header(&c, 10, 11, c.chain_id + 1),
                c.chain_id,
                c.chunk_size,
                c.mempool.max_data_tx_chunks,
            ),
            Some(DataTxStructuralDefect::PrefixSizeExceedsDataSize {
                prefix_size: 11,
                data_size: 10,
            }),
        );
    }

    #[test]
    fn flags_data_size_exceeding_max() {
        let c = ConsensusConfig::testing(); // chunk_size = 32
        // 129 bytes -> ceil(129/32) = 5 chunks > max of 4 -> rejected.
        assert_eq!(
            data_tx_structural_defect(&header(&c, 129, 0, c.chain_id), c.chain_id, c.chunk_size, 4),
            Some(DataTxStructuralDefect::DataSizeExceedsMax {
                chunks: 5,
                max_chunks: 4,
            }),
        );
        // Exactly 128 bytes -> 4 chunks == max -> allowed.
        assert_eq!(
            data_tx_structural_defect(&header(&c, 128, 0, c.chain_id), c.chain_id, c.chunk_size, 4),
            None,
        );
    }

    #[test]
    fn selector_mode_checks_term_only_structure_before_ema_and_publish_calcs_before_missing_perm() {
        let mut node_config = irys_types::NodeConfig::testing();
        // Leave Cascade unconfigured so term-only EMA calculation would fail if reached first.
        node_config.consensus.get_mut().hardforks.cascade = None;
        let config = Config::new_with_random_peer_id(node_config);
        let ema = config.consensus.genesis.genesis_price;

        // Term-only with perm_fee: Selector rejects TermLedgerHasPermFee before EMA pricing.
        let mut term_tx = DataTransactionHeader::new(&config.consensus);
        term_tx.ledger_id = DataLedger::OneYear as u32;
        term_tx.data_size = config.consensus.chunk_size;
        term_tx.term_fee = BoundedFee::zero();
        term_tx.perm_fee = Some(BoundedFee::new(U256::from(1)));
        assert_eq!(
            validate_data_tx_fees(
                &term_tx,
                DataLedger::OneYear,
                1,
                UnixTimestamp::from_secs(0),
                ema,
                &config,
                FeeCheckMode::Selector,
            ),
            Err(DataTxFeeDefect::TermLedgerHasPermFee),
        );

        // Term-only without perm_fee and overflowing term_fee: Selector rejects
        // InvalidTermFeeStructure before EMA pricing (which would fail on missing Cascade).
        term_tx.perm_fee = None;
        term_tx.term_fee = BoundedFee::new(U256::MAX);
        assert!(matches!(
            validate_data_tx_fees(
                &term_tx,
                DataLedger::OneYear,
                1,
                UnixTimestamp::from_secs(0),
                ema,
                &config,
                FeeCheckMode::Selector,
            ),
            Err(DataTxFeeDefect::InvalidTermFeeStructure(_))
        ));

        // Publish with insufficient term_fee and missing perm_fee: Selector checks term_fee
        // sufficiency before missing perm_fee (after computing both expected fees).
        let mut pub_tx = DataTransactionHeader::new(&config.consensus);
        pub_tx.ledger_id = DataLedger::Publish as u32;
        pub_tx.data_size = config.consensus.chunk_size;
        pub_tx.term_fee = BoundedFee::zero();
        pub_tx.perm_fee = None;
        assert!(matches!(
            validate_data_tx_fees(
                &pub_tx,
                DataLedger::Publish,
                1,
                UnixTimestamp::from_secs(0),
                ema,
                &config,
                FeeCheckMode::Selector,
            ),
            Err(DataTxFeeDefect::InsufficientTermFee { .. })
        ));
    }
}
