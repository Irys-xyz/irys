//! Migration-only decoder for V4 (legacy Compact) commitment and block-index rows.
//!
//! Used exclusively by the `V4 -> V5` migration path (and `V1 -> V2` metadata
//! backfill) to validate and rewrite untagged V1/V2 commitments and legacy
//! `IrysBlockIndexItems` into the V5 layout. Runtime `Decompress` for those
//! tables never calls this module.

use super::commitment::{read_kind_v1, read_kind_v2};
use super::error::{RowResult, err};
use super::io::{Layout, Reader, read_selector, take_len};
use irys_types::{
    CommitmentTransaction, CommitmentTransactionMetadata, CommitmentTransactionV1,
    CommitmentTransactionV2, CommitmentV1WithMetadata, CommitmentV2WithMetadata, DataLedger, H256,
    LedgerIndexItem,
};

/// Decode a legacy V1 or V2 commitment and verify its stored `id` matches `key`.
pub(crate) fn decode_legacy_commitment(
    bytes: &[u8],
    key: H256,
) -> RowResult<CommitmentTransaction> {
    let (selector, rest) = read_selector(bytes)?;
    if selector.layout.is_new() {
        return err("bad selector");
    }
    let mut reader = Reader::new(rest);
    let mut flags = reader.flags(2)?;
    let chain_len = take_len(&mut flags, 4, 8)?;
    let fee_len = take_len(&mut flags, 4, 8)?;
    let value_len = take_len(&mut flags, 6, 32)?;
    flags.expect_clear()?;

    let stored_id = reader.hash()?;
    let anchor = reader.hash()?;
    let signer = reader.addr()?;
    let tx = match selector.version {
        1 => {
            let commitment_type = read_kind_v1(&mut reader)?;
            let chain_id = reader.u64_len(chain_len, false)?;
            let fee = reader.u64_len(fee_len, false)?;
            let value = reader.word(value_len, Layout::Legacy)?;
            let signature = reader.sig()?;
            reader.finish()?;
            CommitmentTransaction::V1(CommitmentV1WithMetadata {
                tx: CommitmentTransactionV1 {
                    id: stored_id,
                    anchor,
                    signer,
                    commitment_type,
                    chain_id,
                    fee,
                    value,
                    signature,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
        2 => {
            let commitment_type = read_kind_v2(&mut reader)?;
            let chain_id = reader.u64_len(chain_len, false)?;
            let fee = reader.u64_len(fee_len, false)?;
            let value = reader.word(value_len, Layout::Legacy)?;
            let signature = reader.sig()?;
            reader.finish()?;
            CommitmentTransaction::V2(CommitmentV2WithMetadata {
                tx: CommitmentTransactionV2 {
                    id: stored_id,
                    anchor,
                    signer,
                    commitment_type,
                    chain_id,
                    fee,
                    value,
                    signature,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
        _ => return err("bad selector"),
    };
    if stored_id != key {
        return err("id mismatch");
    }
    Ok(tx)
}

/// Decode a legacy V4 `IrysBlockIndexItems` row (derived `Compact` on
/// `LedgerIndexItem`: `1B flags || 0..=8B total_chunks BE || 32B tx_root || 1B
/// DataLedger declaration index`, total 34..=42 bytes).
pub(crate) fn decode_legacy_ledger_index_item(bytes: &[u8]) -> RowResult<LedgerIndexItem> {
    let mut reader = Reader::new(bytes);
    let mut flags = reader.flags(1)?;
    let total_chunks_len = take_len(&mut flags, 4, 8)?;
    flags.expect_clear()?;
    let total_chunks = reader.u64_len(total_chunks_len, false)?;
    let tx_root = reader.hash()?;
    let variant = reader.u8()?;
    let ledger = match variant {
        0 => DataLedger::Publish,
        1 => DataLedger::Submit,
        2 => DataLedger::OneYear,
        3 => DataLedger::ThirtyDay,
        _ => return err("bad ledger variant"),
    };
    reader.finish()?;
    Ok(LedgerIndexItem {
        total_chunks,
        tx_root,
        ledger,
    })
}
