//! Migration-only decoder for V4 (legacy Compact) commitment and block-index rows.
//!
//! Used exclusively by the `V4 -> V5` migration path (and `V1 -> V2` metadata
//! backfill) to validate and rewrite untagged V1/V2 commitments and legacy
//! `IrysBlockIndexItems` into the V5 layout. Runtime `Decompress` for those
//! tables never calls this module.

use super::commitment::decode_commitment_with_layout;
use super::error::{RowResult, err};
use super::io::{Layout, Reader, take_len};
use irys_types::{CommitmentTransaction, DataLedger, H256, LedgerIndexItem};

/// Decode a legacy V1 or V2 commitment and verify its stored `id` matches `key`.
pub(crate) fn decode_legacy_commitment(
    bytes: &[u8],
    key: H256,
) -> RowResult<CommitmentTransaction> {
    let (tx, stored_id) = decode_commitment_with_layout(bytes, Layout::Legacy)?;
    if stored_id != Some(key) {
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
