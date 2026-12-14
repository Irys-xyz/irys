//! Transaction inclusion receipts.
//!
//! A receipt binds one data transaction to one block data ledger. Verification
//! uses either a signed block header or values from a block index that the
//! caller trusts. The verifier does not need the PoA chunk data after it
//! authenticates a header. A version 1 header must contain its signed PoA
//! chunk. A version 2 header can have `poa.chunk = None`.

use crate::{
    Base64, DataTreeRoot, H256, IrysBlockHeader, TxRootError, string_u64, verify_tx_root_proof,
};
use irys_data_tree::{
    DataCommitment, Geometry, NotedError, NotedProof, NotedRoot, TxRootDomain, TxRootEntry,
    VerifyError, data_commitment, verify_segment_range,
};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use thiserror::Error;

/// The protocol geometry for transaction receipts.
///
/// Mainnet and testnet use this geometry. Test-only geometries are not receipt
/// protocol geometries.
pub const TX_RECEIPT_GEOMETRY: Geometry = Geometry::MAINNET;

/// Proof that one data transaction is in one block data ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxReceipt {
    pub block_hash: H256,
    pub ledger_id: u32,
    pub tx_id: H256,
    /// Transaction position in the block ledger entry.
    pub leaf_index: u32,
    /// Transaction count in the block ledger entry.
    pub leaf_count: u32,
    #[serde(rename = "dataRoot")]
    pub data_tree_root: DataTreeRoot,
    #[serde(with = "string_u64")]
    pub data_size: u64,
    #[serde(with = "string_u64")]
    pub prefix_size: u64,
    pub metadata_format: u8,
    /// Transaction start in chunks within this block ledger entry.
    #[serde(with = "string_u64")]
    pub block_chunk_offset: u64,
    /// Ledger chunk total immediately before this block.
    #[serde(with = "string_u64")]
    pub previous_total_chunks: u64,
    pub tx_path: Base64,
    /// Complete segments from data offset 0. This is absent for an empty request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<Base64>,
    /// Segment range proof for `bytes`. This is absent for an empty request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_proof: Option<Base64>,
}

/// Trusted block-index values for one block data ledger.
///
/// Every field must come from a block index that the caller trusts, for
/// example the caller's own synced node. The receipt is not a source for any
/// anchor field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxRootAnchor {
    pub block_hash: H256,
    pub ledger_id: u32,
    pub tx_root: H256,
    pub total_chunks: u64,
    pub previous_total_chunks: u64,
}

/// Receipt values that were bound to trusted header or block-index values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedTxReceipt {
    pub block_hash: H256,
    pub ledger_id: u32,
    pub tx_id: H256,
    pub data_tree_root: DataTreeRoot,
    pub data_size: u64,
    pub prefix_size: u64,
    pub metadata_format: u8,
    pub block_chunk_range: Range<u64>,
    pub ledger_chunk_offset: u64,
    pub prefix_bytes: Vec<u8>,
    pub covered_bytes: Vec<u8>,
}

/// A receipt did not bind to the supplied trusted values.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TxReceiptError {
    #[error("block header signature is invalid")]
    InvalidBlockSignature,
    #[error("receipt block hash does not match the trusted block hash")]
    BlockHashMismatch,
    #[error("receipt ledger id {receipt} does not match anchor ledger id {anchor}")]
    LedgerIdMismatch { receipt: u32, anchor: u32 },
    #[error("block header has no data ledger {ledger_id}")]
    LedgerNotFound { ledger_id: u32 },
    #[error("transaction {tx_id} is not in data ledger {ledger_id}")]
    TransactionNotFound { ledger_id: u32, tx_id: H256 },
    #[error("trusted transaction count {leaf_count} exceeds the u32 receipt limit")]
    LeafCountTooLarge { leaf_count: u64 },
    #[error(
        "receipt leaf hints ({receipt_leaf_index}, {receipt_leaf_count}) do not match trusted header values ({trusted_leaf_index}, {trusted_leaf_count})"
    )]
    LeafHintsMismatch {
        receipt_leaf_index: u32,
        receipt_leaf_count: u32,
        trusted_leaf_index: u32,
        trusted_leaf_count: u32,
    },
    #[error("receipt leaf index {leaf_index} is outside leaf count {leaf_count}")]
    InvalidLeafHints { leaf_index: u32, leaf_count: u32 },
    #[error("transaction path is invalid: {0}")]
    InvalidTransactionPath(#[from] NotedError),
    #[error("transaction path opens a different leaf")]
    LeafMismatch,
    #[error("transaction path chunk width {actual} does not match chunk count {expected}")]
    RangeWidthMismatch { expected: u64, actual: u64 },
    #[error("transaction path chunk range {actual:?} does not match {expected:?}")]
    ChunkRangeMismatch {
        expected: Range<u64>,
        actual: Range<u64>,
    },
    #[error(
        "receipt previous_total_chunks {receipt} does not match trusted ledger total {trusted}"
    )]
    PreviousTotalChunksMismatch { receipt: u64, trusted: u64 },
    #[error("absolute ledger chunk offset overflows u64")]
    LedgerChunkOffsetOverflow,
    #[error("transaction chunk range overflows u64")]
    ChunkRangeOverflow,
    #[error("receipt chunk size must be greater than zero")]
    ChunkSizeZero,
    #[error(
        "last transaction ends at ledger chunk {actual}, but the trusted ledger total is {expected}"
    )]
    LastLeafTotalMismatch { expected: u64, actual: u64 },
    #[error("receipt bytes and range proof must both be present or both be absent")]
    IncompleteDataProof,
    #[error("receipt has no data proof but prefix_size is {prefix_size}")]
    MissingPrefixBytes { prefix_size: u64 },
    #[error("data range proof is invalid: {0}")]
    InvalidDataProof(#[from] VerifyError),
    #[error("covered byte length {covered} is less than prefix_size {prefix_size}")]
    PrefixTooShort { prefix_size: u64, covered: u64 },
    #[error("prefix_size does not fit this verifier")]
    PrefixSizeTooLarge,
}

/// Verify a transaction receipt against a signed block header.
///
/// This function does no I/O. The caller must make sure that `block_header` is
/// on a chain that the caller trusts. Signature verification does not prove
/// chain membership. A version 1 header must contain its signed PoA chunk. A
/// version 2 header can have `poa.chunk = None` because its signing preimage
/// does not contain the chunk. `trusted_previous_total_chunks` must come from
/// the previous block's ledger entry in a trusted chain index.
pub fn verify_tx_receipt(
    receipt: &TxReceipt,
    block_header: &IrysBlockHeader,
    trusted_previous_total_chunks: u64,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    // 1. Authenticate the supplied header before any receipt field is trusted.
    if !block_header.is_signature_valid() {
        return Err(TxReceiptError::InvalidBlockSignature);
    }
    if receipt.block_hash != block_header.block_hash() {
        return Err(TxReceiptError::BlockHashMismatch);
    }

    // 2. The signed transaction list supplies the proof position and count.
    let ledger = block_header
        .data_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == receipt.ledger_id)
        .ok_or(TxReceiptError::LedgerNotFound {
            ledger_id: receipt.ledger_id,
        })?;
    let leaf_index = ledger
        .tx_ids
        .iter()
        .position(|tx_id| *tx_id == receipt.tx_id)
        .ok_or(TxReceiptError::TransactionNotFound {
            ledger_id: receipt.ledger_id,
            tx_id: receipt.tx_id,
        })?;
    let leaf_count =
        u32::try_from(ledger.tx_ids.len()).map_err(|_| TxReceiptError::LeafCountTooLarge {
            leaf_count: u64::try_from(ledger.tx_ids.len()).unwrap_or(u64::MAX),
        })?;
    let leaf_index = u32::try_from(leaf_index).expect("a valid index fits its u32 leaf count");
    if receipt.leaf_index != leaf_index || receipt.leaf_count != leaf_count {
        return Err(TxReceiptError::LeafHintsMismatch {
            receipt_leaf_index: receipt.leaf_index,
            receipt_leaf_count: receipt.leaf_count,
            trusted_leaf_index: leaf_index,
            trusted_leaf_count: leaf_count,
        });
    }

    let tx_root = NotedRoot::<TxRootDomain>::from_header(ledger.tx_root.0);
    verify_tx_receipt_with_trusted_values(
        receipt,
        &tx_root,
        leaf_index,
        leaf_count,
        trusted_previous_total_chunks,
        ledger.total_chunks,
    )
}

/// Verify a transaction receipt against a trusted block-index anchor.
///
/// This function does no I/O. Every anchor field must come from a block index
/// that the caller trusts, for example the caller's own synced node. No anchor
/// field may come from the receipt.
pub fn verify_tx_receipt_against_anchor(
    receipt: &TxReceipt,
    anchor: &TxRootAnchor,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    if receipt.block_hash != anchor.block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    if receipt.ledger_id != anchor.ledger_id {
        return Err(TxReceiptError::LedgerIdMismatch {
            receipt: receipt.ledger_id,
            anchor: anchor.ledger_id,
        });
    }

    let tx_root = NotedRoot::<TxRootDomain>::from_anchor(anchor.tx_root.0);
    verify_tx_receipt_with_trusted_values(
        receipt,
        &tx_root,
        receipt.leaf_index,
        receipt.leaf_count,
        anchor.previous_total_chunks,
        anchor.total_chunks,
    )
}

fn verify_tx_receipt_with_trusted_values(
    receipt: &TxReceipt,
    tx_root: &NotedRoot<TxRootDomain>,
    leaf_index: u32,
    leaf_count: u32,
    trusted_previous_total_chunks: u64,
    trusted_total_chunks: u64,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    if leaf_index >= leaf_count {
        return Err(TxReceiptError::InvalidLeafHints {
            leaf_index,
            leaf_count,
        });
    }
    let leaf_index = usize::try_from(leaf_index).expect("u32 fits in usize on supported targets");
    let leaf_count = usize::try_from(leaf_count).expect("u32 fits in usize on supported targets");
    if receipt.previous_total_chunks != trusted_previous_total_chunks {
        return Err(TxReceiptError::PreviousTotalChunksMismatch {
            receipt: receipt.previous_total_chunks,
            trusted: trusted_previous_total_chunks,
        });
    }

    // Open the noted leaf and bind every receipt field and chunk position to it.
    let tx_path = NotedProof::<TxRootDomain>::from_receipt(receipt.tx_path.0.clone());
    let tx_entry = TxRootEntry {
        ledger_id: receipt.ledger_id,
        tx_id: receipt.tx_id.0,
        data_tree_root: receipt.data_tree_root.0.0,
        data_size: receipt.data_size,
        prefix_size: receipt.prefix_size,
        metadata_format: receipt.metadata_format,
        chunk_size: TX_RECEIPT_GEOMETRY.chunk_size(),
    };
    let block_chunk_range = verify_tx_root_proof(
        tx_root,
        leaf_index,
        leaf_count,
        &tx_path,
        &tx_entry,
        receipt.block_chunk_offset,
    )
    .map_err(|error| match error {
        TxRootError::Noted(error) => TxReceiptError::InvalidTransactionPath(error),
        TxRootError::LeafMismatch { .. } => TxReceiptError::LeafMismatch,
        TxRootError::RangeWidthMismatch { expected, actual } => {
            TxReceiptError::RangeWidthMismatch { expected, actual }
        }
        TxRootError::ChunkRangeMismatch {
            expected_start,
            expected_end,
            actual_start,
            actual_end,
        } => TxReceiptError::ChunkRangeMismatch {
            expected: expected_start..expected_end,
            actual: actual_start..actual_end,
        },
        TxRootError::ChunkSizeZero => TxReceiptError::ChunkSizeZero,
        TxRootError::ChunkRangeOverflow => TxReceiptError::ChunkRangeOverflow,
    })?;
    let ledger_chunk_offset = trusted_previous_total_chunks
        .checked_add(block_chunk_range.start)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    let ledger_chunk_end = trusted_previous_total_chunks
        .checked_add(block_chunk_range.end)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    if leaf_index == leaf_count - 1 && ledger_chunk_end != trusted_total_chunks {
        return Err(TxReceiptError::LastLeafTotalMismatch {
            expected: trusted_total_chunks,
            actual: ledger_chunk_end,
        });
    }
    if ledger_chunk_end > trusted_total_chunks {
        return Err(TxReceiptError::ChunkRangeMismatch {
            expected: trusted_previous_total_chunks..trusted_total_chunks,
            actual: ledger_chunk_offset..ledger_chunk_end,
        });
    }

    // The receipt proves complete segments from offset 0. A requested byte
    // length can therefore make the covered length round up to a segment end.
    let covered_bytes = match (&receipt.bytes, &receipt.range_proof) {
        (Some(bytes), Some(proof)) => {
            let commitment: DataCommitment = data_commitment(
                &TX_RECEIPT_GEOMETRY,
                &receipt.data_tree_root.into(),
                receipt.data_size,
            );
            verify_segment_range(
                &TX_RECEIPT_GEOMETRY,
                &commitment,
                receipt.data_size,
                0,
                bytes.as_ref(),
                &irys_data_tree::DataPath::from_receipt(proof.as_ref().to_vec()),
            )?;
            bytes.0.clone()
        }
        (None, None) => {
            if receipt.prefix_size > 0 {
                return Err(TxReceiptError::MissingPrefixBytes {
                    prefix_size: receipt.prefix_size,
                });
            }
            Vec::new()
        }
        _ => return Err(TxReceiptError::IncompleteDataProof),
    };
    let covered = u64::try_from(covered_bytes.len()).expect("a slice length fits u64");
    if covered < receipt.prefix_size {
        return Err(TxReceiptError::PrefixTooShort {
            prefix_size: receipt.prefix_size,
            covered,
        });
    }
    let prefix_size =
        usize::try_from(receipt.prefix_size).map_err(|_| TxReceiptError::PrefixSizeTooLarge)?;
    let prefix_bytes = covered_bytes[..prefix_size].to_vec();

    Ok(VerifiedTxReceipt {
        block_hash: receipt.block_hash,
        ledger_id: receipt.ledger_id,
        tx_id: receipt.tx_id,
        data_tree_root: receipt.data_tree_root,
        data_size: receipt.data_size,
        prefix_size: receipt.prefix_size,
        metadata_format: receipt.metadata_format,
        block_chunk_range,
        ledger_chunk_offset,
        prefix_bytes,
        covered_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConsensusConfig, DataLedger, DataTransactionHeader, DataTransactionLedger, H256List,
        irys::IrysSigner,
    };
    use irys_data_tree::{
        DataTree, NotedTree, NotedTreeDomain, TaggedHashDomain, TxRootDomain, tx_entry_hash,
    };

    const TRUSTED_PREVIOUS_TOTAL_CHUNKS: u64 = 17;

    enum WrongWidthTxRootDomain {}

    impl NotedTreeDomain for WrongWidthTxRootDomain {
        type Entry = (TxRootEntry, u64);

        fn leaf_value(entry: &Self::Entry) -> [u8; 32] {
            tx_entry_hash(&entry.0)
        }

        fn leaf_size(entry: &Self::Entry) -> Result<u64, NotedError> {
            Ok(entry.1)
        }

        fn leaf_hash_domain() -> &'static TaggedHashDomain {
            TxRootDomain::leaf_hash_domain()
        }

        fn node_hash_domain() -> &'static TaggedHashDomain {
            TxRootDomain::node_hash_domain()
        }

        fn count_hash_domain() -> &'static TaggedHashDomain {
            TxRootDomain::count_hash_domain()
        }
    }

    struct Fixture {
        receipt: TxReceipt,
        header: IrysBlockHeader,
        signer: IrysSigner,
        txs: Vec<DataTransactionHeader>,
        paths: Vec<Vec<u8>>,
        data: Vec<u8>,
        trusted_previous_total_chunks: u64,
    }

    fn fixture(prefix_size: u64) -> Fixture {
        fixture_with_tx_count(prefix_size, 2)
    }

    fn fixture_with_tx_count(prefix_size: u64, tx_count: usize) -> Fixture {
        let data: Vec<u8> = (0..8_193).map(|index| (index % 251) as u8).collect();
        let tree = DataTree::from_bytes(TX_RECEIPT_GEOMETRY, &data).unwrap();
        let mut tx = DataTransactionHeader::default();
        tx.data_tree_root = tree.data_tree_root().into();
        tx.data_size = u64::try_from(data.len()).unwrap();
        tx.prefix_size = prefix_size;
        tx.metadata_format = 1;

        let txs = (1..=tx_count)
            .map(|id| {
                let mut tx = tx.clone();
                tx.id = H256::repeat_byte(u8::try_from(id).unwrap());
                tx
            })
            .collect::<Vec<_>>();
        let ledger_id = u32::from(DataLedger::Submit);
        let (tx_root, proofs) = DataTransactionLedger::merklize_tx_root(
            ledger_id,
            &txs,
            TX_RECEIPT_GEOMETRY.chunk_size(),
        )
        .unwrap();
        let paths = proofs
            .iter()
            .map(|proof| proof.proof.clone())
            .collect::<Vec<_>>();

        let mut header = IrysBlockHeader::new_mock_header();
        header.data_ledgers = vec![DataTransactionLedger {
            ledger_id,
            tx_root,
            tx_ids: H256List(txs.iter().map(|tx| tx.id).collect()),
            total_chunks: TRUSTED_PREVIOUS_TOTAL_CHUNKS + u64::try_from(tx_count).unwrap(),
            ..Default::default()
        }];
        let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
        signer.sign_block_header(&mut header).unwrap();

        let covered = TX_RECEIPT_GEOMETRY.segment_size();
        let chunk = &data[..];
        let range_proof = tree.segment_range_proof(0, 1, chunk, chunk).unwrap();
        let receipt = TxReceipt {
            block_hash: header.block_hash(),
            ledger_id,
            tx_id: txs[0].id,
            leaf_index: 0,
            leaf_count: u32::try_from(tx_count).unwrap(),
            data_tree_root: txs[0].data_tree_root,
            data_size: txs[0].data_size,
            prefix_size: txs[0].prefix_size,
            metadata_format: txs[0].metadata_format,
            block_chunk_offset: 0,
            previous_total_chunks: TRUSTED_PREVIOUS_TOTAL_CHUNKS,
            tx_path: Base64(paths[0].clone()),
            bytes: Some(Base64(data[..usize::try_from(covered).unwrap()].to_vec())),
            range_proof: Some(Base64(range_proof.into_bytes())),
        };
        Fixture {
            receipt,
            header,
            signer,
            txs,
            paths,
            data,
            trusted_previous_total_chunks: TRUSTED_PREVIOUS_TOTAL_CHUNKS,
        }
    }

    fn resign(fixture: &Fixture, header: &mut IrysBlockHeader) {
        fixture.signer.sign_block_header(header).unwrap();
    }

    fn verify_tx_receipt(
        receipt: &TxReceipt,
        header: &IrysBlockHeader,
    ) -> Result<VerifiedTxReceipt, TxReceiptError> {
        super::verify_tx_receipt(receipt, header, TRUSTED_PREVIOUS_TOTAL_CHUNKS)
    }

    fn anchor(fixture: &Fixture) -> TxRootAnchor {
        let ledger = &fixture.header.data_ledgers[0];
        TxRootAnchor {
            block_hash: fixture.receipt.block_hash,
            ledger_id: fixture.receipt.ledger_id,
            tx_root: ledger.tx_root,
            total_chunks: ledger.total_chunks,
            previous_total_chunks: fixture.trusted_previous_total_chunks,
        }
    }

    fn receipt_for_index(fixture: &Fixture, index: usize) -> TxReceipt {
        let tx = &fixture.txs[index];
        TxReceipt {
            tx_id: tx.id,
            leaf_index: u32::try_from(index).unwrap(),
            data_tree_root: tx.data_tree_root,
            data_size: tx.data_size,
            prefix_size: tx.prefix_size,
            metadata_format: tx.metadata_format,
            block_chunk_offset: u64::try_from(index).unwrap(),
            tx_path: Base64(fixture.paths[index].clone()),
            ..fixture.receipt.clone()
        }
    }

    #[test]
    fn honest_receipt_verifies() {
        let fixture = fixture(32);
        let verified = verify_tx_receipt(&fixture.receipt, &fixture.header).unwrap();
        assert_eq!(verified.block_chunk_range, 0..1);
        assert_eq!(verified.ledger_chunk_offset, 17);
        assert_eq!(verified.prefix_bytes, fixture.data[..32]);
        assert_eq!(
            verified.covered_bytes,
            fixture.data[..TX_RECEIPT_GEOMETRY.segment_size() as usize]
        );
        assert_eq!(verified.metadata_format, 1);
    }

    #[test]
    fn honest_receipt_verifies_against_anchor() {
        let fixture = fixture(32);
        let verified =
            verify_tx_receipt_against_anchor(&fixture.receipt, &anchor(&fixture)).unwrap();
        assert_eq!(verified.block_chunk_range, 0..1);
        assert_eq!(verified.ledger_chunk_offset, 17);
        assert_eq!(verified.prefix_bytes, fixture.data[..32]);
    }

    #[test]
    fn honest_non_first_last_leaf_verifies_by_both_paths() {
        let fixture = fixture(32);
        let receipt = receipt_for_index(&fixture, 1);

        let from_header = verify_tx_receipt(&receipt, &fixture.header).unwrap();
        let from_anchor = verify_tx_receipt_against_anchor(&receipt, &anchor(&fixture)).unwrap();

        assert_eq!(from_header.block_chunk_range, 1..2);
        assert_eq!(from_header.ledger_chunk_offset, 18);
        assert_eq!(from_anchor, from_header);
    }

    #[test]
    fn last_leaf_must_end_at_trusted_total_by_both_paths() {
        let fixture = fixture(32);
        let mut receipt = receipt_for_index(&fixture, 1);

        let mut header = fixture.header.clone();
        header.data_ledgers[0].total_chunks += 1;
        resign(&fixture, &mut header);
        receipt.block_hash = header.block_hash();
        assert_eq!(
            verify_tx_receipt(&receipt, &header),
            Err(TxReceiptError::LastLeafTotalMismatch {
                expected: 20,
                actual: 19,
            })
        );

        receipt.block_hash = fixture.receipt.block_hash;
        let mut inconsistent = anchor(&fixture);
        inconsistent.total_chunks += 1;
        assert_eq!(
            verify_tx_receipt_against_anchor(&receipt, &inconsistent),
            Err(TxReceiptError::LastLeafTotalMismatch {
                expected: 20,
                actual: 19,
            })
        );
    }

    #[test]
    fn anchor_identity_must_match_receipt() {
        let fixture = fixture(32);
        let mut wrong_block = anchor(&fixture);
        wrong_block.block_hash = H256::repeat_byte(9);
        assert_eq!(
            verify_tx_receipt_against_anchor(&fixture.receipt, &wrong_block),
            Err(TxReceiptError::BlockHashMismatch)
        );

        let mut wrong_ledger = anchor(&fixture);
        wrong_ledger.ledger_id = u32::from(DataLedger::Publish);
        assert_eq!(
            verify_tx_receipt_against_anchor(&fixture.receipt, &wrong_ledger),
            Err(TxReceiptError::LedgerIdMismatch {
                receipt: u32::from(DataLedger::Submit),
                anchor: u32::from(DataLedger::Publish),
            })
        );
    }

    #[test]
    fn anchor_root_and_previous_total_are_trusted() {
        let fixture = fixture(32);
        let mut wrong_root = anchor(&fixture);
        wrong_root.tx_root = H256::repeat_byte(9);
        assert_eq!(
            verify_tx_receipt_against_anchor(&fixture.receipt, &wrong_root),
            Err(TxReceiptError::InvalidTransactionPath(
                NotedError::RootMismatch
            ))
        );

        let mut wrong_previous = anchor(&fixture);
        wrong_previous.previous_total_chunks -= 1;
        assert_eq!(
            verify_tx_receipt_against_anchor(&fixture.receipt, &wrong_previous),
            Err(TxReceiptError::PreviousTotalChunksMismatch {
                receipt: 17,
                trusted: 16,
            })
        );
    }

    #[test]
    fn anchor_total_must_cover_proved_range() {
        let fixture = fixture(32);
        let mut too_short = anchor(&fixture);
        too_short.total_chunks = fixture.receipt.previous_total_chunks;
        assert_eq!(
            verify_tx_receipt_against_anchor(&fixture.receipt, &too_short),
            Err(TxReceiptError::ChunkRangeMismatch {
                expected: 17..17,
                actual: 17..18,
            })
        );
    }

    #[test]
    fn anchor_count_root_binds_leaf_count() {
        let fixture = fixture_with_tx_count(32, 3);
        let four_leaf_fixture = fixture_with_tx_count(32, 4);
        assert_eq!(
            fixture.receipt.tx_path.0.len(),
            four_leaf_fixture.receipt.tx_path.0.len()
        );

        let mut receipt = fixture.receipt.clone();
        receipt.leaf_count += 1;
        assert_eq!(
            verify_tx_receipt_against_anchor(&receipt, &anchor(&fixture)),
            Err(TxReceiptError::InvalidTransactionPath(
                NotedError::RootMismatch
            ))
        );
    }

    #[test]
    fn anchor_leaf_index_cannot_open_another_tx_with_the_same_data() {
        let fixture = fixture(32);
        assert_eq!(fixture.txs[0].data_tree_root, fixture.txs[1].data_tree_root);
        assert_eq!(fixture.txs[0].data_size, fixture.txs[1].data_size);
        assert_ne!(fixture.txs[0].id, fixture.txs[1].id);

        let mut receipt = fixture.receipt.clone();
        receipt.leaf_index = 1;
        receipt.tx_path = Base64(fixture.paths[1].clone());
        assert_eq!(
            verify_tx_receipt_against_anchor(&receipt, &anchor(&fixture)),
            Err(TxReceiptError::LeafMismatch)
        );
    }

    #[test]
    fn anchor_rejects_leaf_index_at_or_past_count() {
        let fixture = fixture(32);
        let mut receipt = fixture.receipt.clone();
        receipt.leaf_index = receipt.leaf_count;
        assert_eq!(
            verify_tx_receipt_against_anchor(&receipt, &anchor(&fixture)),
            Err(TxReceiptError::InvalidLeafHints {
                leaf_index: 2,
                leaf_count: 2,
            })
        );

        receipt.leaf_index = u32::MAX;
        receipt.leaf_count = 0;
        let mut zero_root = anchor(&fixture);
        zero_root.tx_root = H256::zero();
        assert_eq!(
            verify_tx_receipt_against_anchor(&receipt, &zero_root),
            Err(TxReceiptError::InvalidLeafHints {
                leaf_index: u32::MAX,
                leaf_count: 0,
            })
        );
    }

    #[test]
    fn header_path_requires_matching_leaf_hints() {
        let fixture = fixture(32);
        let mut receipt = fixture.receipt.clone();
        receipt.leaf_index = 1;
        assert_eq!(
            verify_tx_receipt(&receipt, &fixture.header),
            Err(TxReceiptError::LeafHintsMismatch {
                receipt_leaf_index: 1,
                receipt_leaf_count: 2,
                trusted_leaf_index: 0,
                trusted_leaf_count: 2,
            })
        );

        receipt = fixture.receipt.clone();
        receipt.leaf_count = 1;
        assert_eq!(
            verify_tx_receipt(&receipt, &fixture.header),
            Err(TxReceiptError::LeafHintsMismatch {
                receipt_leaf_index: 0,
                receipt_leaf_count: 1,
                trusted_leaf_index: 0,
                trusted_leaf_count: 2,
            })
        );
    }

    #[test]
    fn previous_total_chunks_must_match_the_trusted_anchor() {
        let fixture = fixture(32);
        assert_eq!(
            super::verify_tx_receipt(&fixture.receipt, &fixture.header, 16),
            Err(TxReceiptError::PreviousTotalChunksMismatch {
                receipt: 17,
                trusted: 16,
            })
        );
    }

    #[test]
    fn block_chunk_offset_must_match_the_proved_range() {
        let fixture = fixture(32);
        let mut receipt = fixture.receipt.clone();
        receipt.block_chunk_offset = 1;
        assert_eq!(
            verify_tx_receipt(&receipt, &fixture.header),
            Err(TxReceiptError::ChunkRangeMismatch {
                expected: 1..2,
                actual: 0..1,
            })
        );
    }

    #[test]
    fn proved_range_must_fit_the_signed_ledger_total() {
        let fixture = fixture(32);
        let mut header = fixture.header.clone();
        header.data_ledgers[0].total_chunks = fixture.receipt.previous_total_chunks;
        resign(&fixture, &mut header);
        let mut receipt = fixture.receipt.clone();
        receipt.block_hash = header.block_hash();
        assert_eq!(
            verify_tx_receipt(&receipt, &header),
            Err(TxReceiptError::ChunkRangeMismatch {
                expected: 17..17,
                actual: 17..18,
            })
        );
    }

    #[test]
    fn version_2_receipt_verifies_without_poa_chunk() {
        let mut fixture = fixture(32);
        let inner = match fixture.header.clone() {
            IrysBlockHeader::V1(inner) => inner,
            IrysBlockHeader::V2(_) => unreachable!("the receipt fixture changed"),
        };
        let mut header = IrysBlockHeader::V2(inner);
        resign(&fixture, &mut header);
        fixture.receipt.block_hash = header.block_hash();
        header.poa.chunk = None;

        let verified = verify_tx_receipt(&fixture.receipt, &header).unwrap();
        assert_eq!(verified.block_hash, fixture.receipt.block_hash);
    }

    #[test]
    fn version_1_receipt_needs_signed_poa_chunk() {
        let fixture = fixture(32);
        let mut header = fixture.header.clone();
        header.poa.chunk = None;

        assert_eq!(
            verify_tx_receipt(&fixture.receipt, &header),
            Err(TxReceiptError::InvalidBlockSignature)
        );
    }

    #[test]
    fn every_changed_leaf_field_fails() {
        let fixture = fixture(32);
        let mut changed = fixture.receipt.clone();
        changed.data_tree_root = DataTreeRoot(H256::repeat_byte(9));
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::LeafMismatch)
        );
        changed = fixture.receipt.clone();
        changed.data_size += 1;
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::LeafMismatch)
        );
        changed = fixture.receipt.clone();
        changed.prefix_size += 1;
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::LeafMismatch)
        );
        changed = fixture.receipt.clone();
        changed.metadata_format += 1;
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::LeafMismatch)
        );
        changed = fixture.receipt.clone();
        changed.tx_id = H256::repeat_byte(9);
        assert!(matches!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::TransactionNotFound { .. })
        ));
        changed = fixture.receipt.clone();
        changed.ledger_id = u32::from(DataLedger::Publish);
        assert!(matches!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::LedgerNotFound { .. })
        ));
    }

    #[test]
    fn wrong_header_and_bad_signature_fail() {
        let fixture = fixture(32);
        let mut wrong = fixture.header.clone();
        wrong.height += 1;
        resign(&fixture, &mut wrong);
        assert_eq!(
            verify_tx_receipt(&fixture.receipt, &wrong),
            Err(TxReceiptError::BlockHashMismatch)
        );

        let mut bad_signature = fixture.header.clone();
        bad_signature.height += 1;
        assert_eq!(
            verify_tx_receipt(&fixture.receipt, &bad_signature),
            Err(TxReceiptError::InvalidBlockSignature)
        );
    }

    #[test]
    fn another_transaction_path_fails() {
        let fixture = fixture(32);
        let mut receipt = fixture.receipt.clone();
        receipt.tx_path = Base64(fixture.paths[1].clone());
        assert!(matches!(
            verify_tx_receipt(&receipt, &fixture.header),
            Err(TxReceiptError::InvalidTransactionPath(_))
        ));
    }

    #[test]
    fn noted_range_must_have_chunk_count_width() {
        let fixture = fixture(32);
        let expected_chunks = fixture
            .receipt
            .data_size
            .div_ceil(TX_RECEIPT_GEOMETRY.chunk_size());
        let leaves = fixture
            .txs
            .iter()
            .enumerate()
            .map(|(index, tx)| {
                let entry = DataTransactionLedger::tx_root_entry(
                    fixture.receipt.ledger_id,
                    tx,
                    TX_RECEIPT_GEOMETRY.chunk_size(),
                );
                let width = if index == 0 {
                    expected_chunks + 1
                } else {
                    tx.data_size.div_ceil(TX_RECEIPT_GEOMETRY.chunk_size())
                };
                (entry, width)
            })
            .collect::<Vec<_>>();
        let noted = NotedTree::<WrongWidthTxRootDomain>::from_entries(&leaves).unwrap();
        let mut header = fixture.header.clone();
        header.data_ledgers[0].tx_root = H256(*noted.root().as_bytes());
        resign(&fixture, &mut header);
        let mut receipt = fixture.receipt.clone();
        receipt.block_hash = header.block_hash();
        receipt.tx_path = Base64(noted.proof(0).unwrap().into_bytes());
        assert_eq!(
            verify_tx_receipt(&receipt, &header),
            Err(TxReceiptError::RangeWidthMismatch {
                expected: expected_chunks,
                actual: expected_chunks + 1,
            })
        );
    }

    #[test]
    fn changed_bytes_and_wrong_range_proof_fail() {
        let fixture = fixture(32);
        let mut changed_bytes = fixture.receipt.clone();
        changed_bytes.bytes.as_mut().unwrap().0[0] ^= 1;
        assert!(matches!(
            verify_tx_receipt(&changed_bytes, &fixture.header),
            Err(TxReceiptError::InvalidDataProof(_))
        ));

        let mut changed_proof = fixture.receipt.clone();
        changed_proof.range_proof.as_mut().unwrap().0[0] ^= 1;
        assert!(matches!(
            verify_tx_receipt(&changed_proof, &fixture.header),
            Err(TxReceiptError::InvalidDataProof(_))
        ));
    }

    #[test]
    fn proved_bytes_must_cover_prefix() {
        let fixture = fixture(5_000);
        assert_eq!(
            verify_tx_receipt(&fixture.receipt, &fixture.header),
            Err(TxReceiptError::PrefixTooShort {
                prefix_size: 5_000,
                covered: TX_RECEIPT_GEOMETRY.segment_size(),
            })
        );
    }

    #[test]
    fn empty_prefix_skips_data_proof() {
        let mut fixture = fixture(0);
        fixture.receipt.bytes = None;
        fixture.receipt.range_proof = None;
        let verified = verify_tx_receipt(&fixture.receipt, &fixture.header).unwrap();
        assert!(verified.prefix_bytes.is_empty());
        assert!(verified.covered_bytes.is_empty());
    }

    #[test]
    fn missing_or_unpaired_data_proof_fails() {
        let fixture = fixture(32);
        let mut missing = fixture.receipt.clone();
        missing.bytes = None;
        missing.range_proof = None;
        assert_eq!(
            verify_tx_receipt(&missing, &fixture.header),
            Err(TxReceiptError::MissingPrefixBytes { prefix_size: 32 })
        );
        let mut unpaired = fixture.receipt.clone();
        unpaired.range_proof = None;
        assert_eq!(
            verify_tx_receipt(&unpaired, &fixture.header),
            Err(TxReceiptError::IncompleteDataProof)
        );
    }

    #[test]
    fn receipt_json_uses_base58_hashes_base64_bytes_and_string_sizes() {
        let fixture = fixture(32);
        let json = serde_json::to_value(&fixture.receipt).unwrap();
        assert!(json["blockHash"].is_string());
        assert!(json["dataRoot"].is_string());
        assert!(json["txPath"].is_string());
        assert!(json["bytes"].is_string());
        assert!(json["rangeProof"].is_string());
        assert!(json["leafIndex"].is_number());
        assert!(json["leafCount"].is_number());
        assert_eq!(json["leafIndex"], 0);
        assert_eq!(json["leafCount"], 2);
        assert_eq!(json["dataSize"], fixture.receipt.data_size.to_string());
        assert_eq!(json["prefixSize"], "32");
    }

    #[test]
    fn receipt_json_rejects_leaf_values_above_u32() {
        let fixture = fixture(32);
        let mut json = serde_json::to_value(&fixture.receipt).unwrap();
        json["leafCount"] = serde_json::json!(u64::from(u32::MAX) + 1);
        assert!(serde_json::from_value::<TxReceipt>(json).is_err());
    }
}
