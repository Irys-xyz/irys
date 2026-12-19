//! Transaction inclusion receipts.
//!
//! A receipt binds one data transaction to one block data ledger. Verification
//! uses either a signed block header or values from a block index that the
//! caller trusts, plus the consensus geometry of that chain. The geometry must
//! come from trusted config. It must not come from the receipt or from the
//! node that served the receipt. The verifier does not need the PoA chunk data
//! after it authenticates a header. A version 1 header must contain its signed
//! PoA chunk. A version 2 header can have `poa.chunk = None`.

use crate::{
    Base64, DataLedger, DataRoot, H256, IrysBlockHeader, TxRootError, string_u64,
    verify_tx_root_proof,
};
use irys_data_tree::{Geometry, TxRootEntry, VerifyError};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use thiserror::Error;

/// The serving node's view of whether the inclusion block is final.
///
/// This value is not part of the proof. The verifiers do not read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TxReceiptStatus {
    Final,
    Pending,
}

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
    pub data_root: DataRoot,
    #[serde(with = "string_u64")]
    pub data_size: u64,
    #[serde(with = "string_u64")]
    pub prefix_size: u64,
    pub metadata_format: u8,
    pub tx_path: Base64,
    /// Chunk-range proof. Absent when the caller did not ask for chunks.
    ///
    /// Omitted from JSON when `None`, so a receipt with no chunk query keeps
    /// its previous encoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_range: Option<ChunkRangeProof>,
    /// The serving node's view. Not part of the proof.
    pub status: TxReceiptStatus,
}

/// Proof that `[chunk_start, chunk_end)` belongs to the receipt's transaction.
///
/// `proof` is the chunk-range proof: `be32(k) ‖ R_k` for each covered chunk,
/// then the chunk-level boundary hashes. `chunk_end` is exclusive. The
/// receipt's transaction fields supply the commitment. This proof does not
/// repeat them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkRangeProof {
    /// First chunk index in the transaction.
    pub chunk_start: u32,
    /// Exclusive end chunk index.
    pub chunk_end: u32,
    /// Chunk-range proof bytes.
    pub proof: Base64,
}

/// Chunk roots opened from a chunk-range proof.
///
/// Only [`verify_chunk_range_proof`] builds this. The proof is not usable
/// until a [`VerifiedTxReceipt`] has bound the data root and the data size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedChunkRoots {
    roots: Vec<H256>,
}

impl VerifiedChunkRoots {
    /// Chunk roots from `chunk_start`, in order.
    pub fn roots(&self) -> &[H256] {
        &self.roots
    }
}

/// A chunk-range proof did not open for the requested range.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ChunkRangeProofError {
    /// The proof describes a different half-open range from the one requested.
    #[error("chunk range proof covers {start}..{end}, not {requested_start}..{requested_end}")]
    RangeMismatch {
        start: u32,
        end: u32,
        requested_start: u32,
        requested_end: u32,
    },
    /// The requested range has no chunks. `end` is less than or equal to `start`.
    #[error("chunk range {start}..{end} is empty")]
    EmptyRange { start: u32, end: u32 },
    /// The proof does not open under the verified transaction and geometry.
    #[error("chunk range proof failed to open: {0}")]
    InvalidProof(#[from] VerifyError),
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
    /// Cumulative chunk total of the previous block's entry for this ledger.
    /// The predecessor comes from a trusted chain index. A missing predecessor
    /// ledger entry has cumulative total 0.
    pub previous_total_chunks: u64,
}

/// Receipt values that were bound to trusted header or block-index values.
///
/// The fields stay private. A caller reads them through the getters and cannot
/// replace a value the verifier bound. `#[non_exhaustive]` stops another crate
/// from building a value that skipped
/// [`verify_tx_receipt`] or [`verify_tx_receipt_against_anchor`].
///
/// ```compile_fail
/// use irys_types::{H256, VerifiedTxReceipt};
/// fn peek(receipt: &VerifiedTxReceipt) -> H256 {
///     receipt.tx_id
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifiedTxReceipt {
    block_hash: H256,
    ledger_id: u32,
    tx_id: H256,
    data_root: DataRoot,
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
    block_chunk_range: Range<u64>,
    ledger_chunk_offset: u64,
}

impl VerifiedTxReceipt {
    pub fn block_hash(&self) -> H256 {
        self.block_hash
    }

    pub fn ledger_id(&self) -> u32 {
        self.ledger_id
    }

    pub fn tx_id(&self) -> H256 {
        self.tx_id
    }

    pub fn data_root(&self) -> DataRoot {
        self.data_root
    }

    pub fn data_size(&self) -> u64 {
        self.data_size
    }

    pub fn prefix_size(&self) -> u64 {
        self.prefix_size
    }

    pub fn metadata_format(&self) -> u8 {
        self.metadata_format
    }

    pub fn block_chunk_range(&self) -> Range<u64> {
        self.block_chunk_range.clone()
    }

    pub fn ledger_chunk_offset(&self) -> u64 {
        self.ledger_chunk_offset
    }
}

/// A receipt did not bind to the supplied trusted values.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TxReceiptError {
    #[error("block header signature is invalid")]
    InvalidBlockSignature,
    #[error("receipt block hash does not match the trusted block hash")]
    BlockHashMismatch,
    #[error(
        "receipt transaction id {actual} does not match the requested transaction id {expected}"
    )]
    TxIdMismatch { expected: H256, actual: H256 },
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
    /// Defensive: `previous_total + range` must not wrap. Current checks keep
    /// that sum at or below the trusted ledger total.
    #[error("absolute ledger chunk offset overflows u64")]
    LedgerChunkOffsetOverflow,
    #[error("transaction path verification failed: {0}")]
    TransactionPath(TxRootError),
    #[error(
        "trusted total_chunks {total_chunks} is below previous_total_chunks {previous_total_chunks}"
    )]
    TotalChunksUnderflow {
        total_chunks: u64,
        previous_total_chunks: u64,
    },
    #[error("transaction path block total {actual} does not match trusted block total {expected}")]
    BlockTotalMismatch { expected: u64, actual: u64 },
}

/// Verify a transaction receipt against a signed block header.
///
/// `expected_tx_id` and `expected_ledger` are the transaction and ledger the
/// caller asked for. `geometry` is the consensus geometry of the chain the
/// caller trusts. It must not come from the receipt or from the node that
/// served the receipt. This function does not check `chunk_range`. Use
/// [`verify_chunk_range_proof`] for that. This function does no I/O and does
/// not read `receipt.status`. Status is the serving node's view of finality.
/// It is not part of the proof. The caller must make sure that `block_header`
/// is on a chain that the caller trusts. Signature verification does not prove
/// chain membership. A version 1 header must contain its signed PoA chunk. A
/// version 2 header can have `poa.chunk = None` because its signing preimage
/// does not contain the chunk. `trusted_previous_total_chunks` must come from
/// the previous block's ledger entry in a trusted chain index. A missing
/// predecessor ledger entry has cumulative total 0.
pub fn verify_tx_receipt(
    expected_tx_id: H256,
    expected_ledger: DataLedger,
    receipt: &TxReceipt,
    block_header: &IrysBlockHeader,
    trusted_previous_total_chunks: u64,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    // The caller names the transaction and ledger it requested. A valid receipt
    // for another transaction in the same block must not verify.
    if receipt.tx_id != expected_tx_id {
        return Err(TxReceiptError::TxIdMismatch {
            expected: expected_tx_id,
            actual: receipt.tx_id,
        });
    }
    if receipt.ledger_id != expected_ledger.get_id() {
        return Err(TxReceiptError::LedgerIdMismatch {
            receipt: receipt.ledger_id,
            anchor: expected_ledger.get_id(),
        });
    }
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

    verify_tx_receipt_with_trusted_values(
        receipt,
        &ledger.tx_root,
        leaf_index,
        leaf_count,
        trusted_previous_total_chunks,
        ledger.total_chunks,
        geometry,
    )
}

/// Verify a transaction receipt against a trusted block-index anchor.
///
/// `expected_tx_id` is the transaction the caller asked for. The anchor fixes
/// the ledger. `geometry` is the consensus geometry of the chain the caller
/// trusts. It must not come from the receipt or from the node that served the
/// receipt. This function does not check `chunk_range`. Use
/// [`verify_chunk_range_proof`] for that. This function does no I/O and does
/// not read `receipt.status`. Status is the serving node's view of finality.
/// It is not part of the proof. Every anchor field must come from a block
/// index that the caller trusts, for example the caller's own synced node. No
/// anchor field may come from the receipt.
pub fn verify_tx_receipt_against_anchor(
    expected_tx_id: H256,
    receipt: &TxReceipt,
    anchor: &TxRootAnchor,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    if receipt.tx_id != expected_tx_id {
        return Err(TxReceiptError::TxIdMismatch {
            expected: expected_tx_id,
            actual: receipt.tx_id,
        });
    }
    if receipt.block_hash != anchor.block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    if receipt.ledger_id != anchor.ledger_id {
        return Err(TxReceiptError::LedgerIdMismatch {
            receipt: receipt.ledger_id,
            anchor: anchor.ledger_id,
        });
    }

    verify_tx_receipt_with_trusted_values(
        receipt,
        &anchor.tx_root,
        receipt.leaf_index,
        receipt.leaf_count,
        anchor.previous_total_chunks,
        anchor.total_chunks,
        geometry,
    )
}

/// Open the chunk roots in `proof` for `[chunk_start, chunk_end)`.
///
/// This function does no I/O. `verified` must come from
/// [`verify_tx_receipt`] or [`verify_tx_receipt_against_anchor`]. Those
/// functions do not check `chunk_range`. The commitment is derived from this
/// receipt's data root and data size under `geometry`. The proof's
/// `chunk_start` and `chunk_end` are compared with the requested range. An
/// empty or inverted range is rejected before the proof is opened.
pub fn verify_chunk_range_proof(
    verified: &VerifiedTxReceipt,
    proof: &ChunkRangeProof,
    chunk_start: u32,
    chunk_end: u32,
    geometry: &Geometry,
) -> Result<VerifiedChunkRoots, ChunkRangeProofError> {
    // An empty request is its own error. Equal inverted bounds would otherwise
    // subtract and panic in a debug build.
    if chunk_end <= chunk_start {
        return Err(ChunkRangeProofError::EmptyRange {
            start: chunk_start,
            end: chunk_end,
        });
    }
    if proof.chunk_start != chunk_start || proof.chunk_end != chunk_end {
        return Err(ChunkRangeProofError::RangeMismatch {
            start: proof.chunk_start,
            end: proof.chunk_end,
            requested_start: chunk_start,
            requested_end: chunk_end,
        });
    }
    let count = chunk_end - chunk_start;
    let commitment =
        crate::data_tree::data_commitment(geometry, verified.data_root, verified.data_size);
    let roots = irys_data_tree::verify_chunk_root_range(
        geometry,
        &commitment.into(),
        verified.data_size,
        chunk_start,
        count,
        &proof.proof.0,
    )?;
    Ok(VerifiedChunkRoots {
        roots: roots
            .into_iter()
            .map(|root| H256(*root.as_bytes()))
            .collect(),
    })
}

/// Build the chunk-range proof for `[chunk_start, chunk_end)`.
///
/// `paths` holds one stored chunk path per chunk in that range, in order. This
/// function does no I/O. `data_root` and `data_size` are the transaction
/// commitment. The caller stores the returned proof on the receipt.
/// [`irys_data_tree::chunk_root_range_proof`] already verifies the bytes it
/// returns, so this function does not open them again. An empty or inverted
/// range is rejected before the path count is checked. A path count that is
/// not `chunk_end - chunk_start` is rejected before the proof is built.
pub fn build_chunk_range_proof<P: AsRef<[u8]>>(
    data_root: DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    paths: &[P],
    geometry: &Geometry,
) -> Result<ChunkRangeProof, ChunkRangeProofError> {
    if chunk_end <= chunk_start {
        return Err(ChunkRangeProofError::EmptyRange {
            start: chunk_start,
            end: chunk_end,
        });
    }
    let expected = chunk_end - chunk_start;
    if usize::try_from(expected) != Ok(paths.len()) {
        return Err(VerifyError::ChunkPathCountMismatch {
            expected,
            actual: paths.len(),
        }
        .into());
    }
    let commitment = crate::data_tree::data_commitment(geometry, data_root, data_size);
    let proof = irys_data_tree::chunk_root_range_proof(
        geometry,
        &commitment.into(),
        data_size,
        chunk_start,
        paths,
    )?;
    Ok(ChunkRangeProof {
        chunk_start,
        chunk_end,
        proof: Base64(proof.into_bytes()),
    })
}

fn verify_tx_receipt_with_trusted_values(
    receipt: &TxReceipt,
    tx_root: &H256,
    leaf_index: u32,
    leaf_count: u32,
    trusted_previous_total_chunks: u64,
    trusted_total_chunks: u64,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    if leaf_index >= leaf_count {
        return Err(TxReceiptError::InvalidLeafHints {
            leaf_index,
            leaf_count,
        });
    }
    let leaf_index = usize::try_from(leaf_index).expect("u32 fits in usize on supported targets");
    let leaf_count = usize::try_from(leaf_count).expect("u32 fits in usize on supported targets");
    let trusted_block_total = trusted_total_chunks
        .checked_sub(trusted_previous_total_chunks)
        .ok_or(TxReceiptError::TotalChunksUnderflow {
            total_chunks: trusted_total_chunks,
            previous_total_chunks: trusted_previous_total_chunks,
        })?;
    // Open the leaf and bind every receipt field and chunk position to it.
    let tx_entry = TxRootEntry {
        ledger_id: receipt.ledger_id,
        tx_id: receipt.tx_id.0,
        data_root: receipt.data_root.0.0,
        data_size: receipt.data_size,
        prefix_size: receipt.prefix_size,
        metadata_format: receipt.metadata_format,
        chunk_size: geometry.chunk_size(),
    };
    let (block_chunk_range, proved_block_total) = verify_tx_root_proof(
        tx_root,
        leaf_index,
        leaf_count,
        &receipt.tx_path.0,
        &tx_entry,
    )
    .map_err(TxReceiptError::TransactionPath)?;
    if proved_block_total != trusted_block_total {
        return Err(TxReceiptError::BlockTotalMismatch {
            expected: trusted_block_total,
            actual: proved_block_total,
        });
    }
    // A range past the proved block total must not wrap the absolute offset.
    let ledger_chunk_offset = trusted_previous_total_chunks
        .checked_add(block_chunk_range.start)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    let ledger_chunk_end = trusted_previous_total_chunks
        .checked_add(block_chunk_range.end)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    debug_assert!(ledger_chunk_end <= trusted_total_chunks);

    Ok(VerifiedTxReceipt {
        block_hash: receipt.block_hash,
        ledger_id: receipt.ledger_id,
        tx_id: receipt.tx_id,
        data_root: receipt.data_root,
        data_size: receipt.data_size,
        prefix_size: receipt.prefix_size,
        metadata_format: receipt.metadata_format,
        block_chunk_range,
        ledger_chunk_offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConsensusConfig, DataLedger, DataTransactionHeader, DataTransactionLedger, H256List,
        ToBase58 as _, irys::IrysSigner,
    };
    use irys_data_tree::{Geometry, TxRootTree};

    const TRUSTED_PREVIOUS_TOTAL_CHUNKS: u64 = 17;

    struct Fixture {
        receipt: TxReceipt,
        header: IrysBlockHeader,
        signer: IrysSigner,
        txs: Vec<DataTransactionHeader>,
        paths: Vec<Vec<u8>>,
        trusted_previous_total_chunks: u64,
    }

    fn fixture(prefix_size: u64) -> Fixture {
        fixture_with_tx_count(prefix_size, 2)
    }

    fn fixture_with_tx_count(prefix_size: u64, tx_count: usize) -> Fixture {
        let chunk_widths = vec![1; tx_count];
        fixture_with_chunk_widths(prefix_size, &chunk_widths)
    }

    fn fixture_with_chunk_widths(prefix_size: u64, chunk_widths: &[u64]) -> Fixture {
        fixture_on_ledger(prefix_size, chunk_widths, DataLedger::Submit)
    }

    fn fixture_on_ledger(prefix_size: u64, chunk_widths: &[u64], ledger: DataLedger) -> Fixture {
        fixture_on_ledger_with_geometry(prefix_size, chunk_widths, ledger, &Geometry::MAINNET)
    }

    fn fixture_on_ledger_with_geometry(
        prefix_size: u64,
        chunk_widths: &[u64],
        ledger: DataLedger,
        geometry: &Geometry,
    ) -> Fixture {
        let mut tx = DataTransactionHeader::default();
        tx.data_root = DataRoot(H256::repeat_byte(7));
        tx.prefix_size = prefix_size;
        tx.metadata_format = 1;

        let txs = chunk_widths
            .iter()
            .copied()
            .enumerate()
            .map(|(index, width)| {
                let mut tx = tx.clone();
                tx.id = H256::repeat_byte(u8::try_from(index + 1).unwrap());
                tx.data_size = width.checked_mul(geometry.chunk_size()).unwrap();
                tx
            })
            .collect::<Vec<_>>();
        let ledger_id = u32::from(ledger);
        let (tx_root, proofs) =
            DataTransactionLedger::merklize_tx_root(ledger_id, &txs, geometry.chunk_size())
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
            total_chunks: TRUSTED_PREVIOUS_TOTAL_CHUNKS + chunk_widths.iter().sum::<u64>(),
            ..Default::default()
        }];
        let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
        signer.sign_block_header(&mut header).unwrap();

        let receipt = TxReceipt {
            block_hash: header.block_hash(),
            ledger_id,
            tx_id: txs[0].id,
            leaf_index: 0,
            leaf_count: u32::try_from(txs.len()).unwrap(),
            data_root: txs[0].data_root,
            data_size: txs[0].data_size,
            prefix_size: txs[0].prefix_size,
            metadata_format: txs[0].metadata_format,
            tx_path: Base64(paths[0].clone()),
            chunk_range: None,
            status: TxReceiptStatus::Pending,
        };
        Fixture {
            receipt,
            header,
            signer,
            txs,
            paths,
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
        super::verify_tx_receipt(
            receipt.tx_id,
            DataLedger::try_from(receipt.ledger_id).expect("fixture ledger id"),
            receipt,
            header,
            TRUSTED_PREVIOUS_TOTAL_CHUNKS,
            &Geometry::MAINNET,
        )
    }

    fn verify_against_anchor(
        receipt: &TxReceipt,
        anchor: &TxRootAnchor,
    ) -> Result<VerifiedTxReceipt, TxReceiptError> {
        super::verify_tx_receipt_against_anchor(receipt.tx_id, receipt, anchor, &Geometry::MAINNET)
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
            data_root: tx.data_root,
            data_size: tx.data_size,
            prefix_size: tx.prefix_size,
            metadata_format: tx.metadata_format,
            tx_path: Base64(fixture.paths[index].clone()),
            ..fixture.receipt.clone()
        }
    }

    #[test]
    fn honest_first_middle_and_last_receipts_verify_by_both_paths() {
        let fixture = fixture_with_chunk_widths(32, &[1, 3, 2]);
        let expected_ranges = [0..1, 1..4, 4..6];
        for (index, expected_range) in expected_ranges.into_iter().enumerate() {
            let receipt = receipt_for_index(&fixture, index);
            let from_header = verify_tx_receipt(&receipt, &fixture.header).unwrap();
            let from_anchor = verify_against_anchor(&receipt, &anchor(&fixture)).unwrap();

            assert_eq!(from_header.block_chunk_range, expected_range.clone());
            assert_eq!(
                from_header.ledger_chunk_offset,
                TRUSTED_PREVIOUS_TOTAL_CHUNKS + expected_range.start
            );
            assert_eq!(from_header.metadata_format, 1);
            assert_eq!(from_anchor, from_header);
        }
    }

    #[test]
    fn receipt_binds_the_geometry_of_the_caller() {
        let testing = Geometry::TESTING;
        let txs = [{
            let mut tx = DataTransactionHeader::default();
            tx.data_root = DataRoot(H256::repeat_byte(7));
            tx.data_size = testing.chunk_size() * 3;
            tx
        }];
        let mut fixture = fixture_with_tx_count(32, 1);
        let (tx_root, proofs) = DataTransactionLedger::merklize_tx_root(
            fixture.receipt.ledger_id,
            &txs,
            testing.chunk_size(),
        )
        .unwrap();
        fixture.receipt = TxReceipt {
            tx_id: txs[0].id,
            data_root: txs[0].data_root,
            data_size: txs[0].data_size,
            prefix_size: txs[0].prefix_size,
            metadata_format: txs[0].metadata_format,
            tx_path: Base64(proofs[0].proof.clone()),
            ..fixture.receipt
        };
        let ledger = &mut fixture.header.data_ledgers[0];
        ledger.tx_root = tx_root;
        ledger.tx_ids = H256List(vec![txs[0].id]);
        ledger.total_chunks = TRUSTED_PREVIOUS_TOTAL_CHUNKS + 3;
        fixture
            .signer
            .sign_block_header(&mut fixture.header)
            .unwrap();
        fixture.receipt.block_hash = fixture.header.block_hash();

        for (geometry, accepted) in [(testing, true), (Geometry::MAINNET, false)] {
            assert_eq!(
                super::verify_tx_receipt(
                    fixture.receipt.tx_id,
                    DataLedger::Submit,
                    &fixture.receipt,
                    &fixture.header,
                    TRUSTED_PREVIOUS_TOTAL_CHUNKS,
                    &geometry,
                )
                .is_ok(),
                accepted
            );
            assert_eq!(
                super::verify_tx_receipt_against_anchor(
                    fixture.receipt.tx_id,
                    &fixture.receipt,
                    &anchor(&fixture),
                    &geometry,
                )
                .is_ok(),
                accepted
            );
        }
    }

    #[test]
    fn verified_receipt_range_proves_boundary_offset_ownership() {
        let fixture = fixture_with_chunk_widths(32, &[1, 3, 2]);
        // Widths 1, 3, 2. The ranges follow from those widths, not from the verifier output.
        let expected_ranges = [0..1, 1..4, 4..6];
        for (index, expected_range) in expected_ranges.into_iter().enumerate() {
            let receipt = receipt_for_index(&fixture, index);
            let verified = verify_tx_receipt(&receipt, &fixture.header).unwrap();
            assert_eq!(verified.block_chunk_range, expected_range.clone());
            assert_eq!(
                verified.ledger_chunk_offset,
                TRUSTED_PREVIOUS_TOTAL_CHUNKS + expected_range.start
            );
        }
    }

    #[test]
    fn sibling_receipt_fails_with_tx_id_mismatch() {
        let fixture = fixture(32);
        let sibling = receipt_for_index(&fixture, 1);
        let mismatch = TxReceiptError::TxIdMismatch {
            expected: fixture.txs[0].id,
            actual: fixture.txs[1].id,
        };
        assert_eq!(
            super::verify_tx_receipt(
                fixture.txs[0].id,
                DataLedger::Submit,
                &sibling,
                &fixture.header,
                TRUSTED_PREVIOUS_TOTAL_CHUNKS,
                &Geometry::MAINNET,
            ),
            Err(mismatch.clone())
        );
        assert_eq!(
            super::verify_tx_receipt_against_anchor(
                fixture.txs[0].id,
                &sibling,
                &anchor(&fixture),
                &Geometry::MAINNET,
            ),
            Err(mismatch)
        );
    }

    #[test]
    fn publish_receipt_checked_as_submit_fails_with_ledger_mismatch() {
        let fixture = fixture_on_ledger(32, &[1, 1], DataLedger::Publish);
        super::verify_tx_receipt(
            fixture.receipt.tx_id,
            DataLedger::Publish,
            &fixture.receipt,
            &fixture.header,
            TRUSTED_PREVIOUS_TOTAL_CHUNKS,
            &Geometry::MAINNET,
        )
        .expect("the Publish receipt is valid for Publish");
        assert_eq!(
            super::verify_tx_receipt(
                fixture.receipt.tx_id,
                DataLedger::Submit,
                &fixture.receipt,
                &fixture.header,
                TRUSTED_PREVIOUS_TOTAL_CHUNKS,
                &Geometry::MAINNET,
            ),
            Err(TxReceiptError::LedgerIdMismatch {
                receipt: u32::from(DataLedger::Publish),
                anchor: u32::from(DataLedger::Submit),
            })
        );
    }

    #[test]
    fn trusted_totals_must_not_underflow_by_both_paths() {
        let fixture = fixture(32);

        assert_eq!(
            super::verify_tx_receipt(
                fixture.receipt.tx_id,
                DataLedger::Submit,
                &fixture.receipt,
                &fixture.header,
                u64::MAX,
                &Geometry::MAINNET,
            ),
            Err(TxReceiptError::TotalChunksUnderflow {
                total_chunks: 19,
                previous_total_chunks: u64::MAX,
            })
        );

        let mut overflowing = anchor(&fixture);
        overflowing.previous_total_chunks = u64::MAX;
        assert_eq!(
            verify_against_anchor(&fixture.receipt, &overflowing),
            Err(TxReceiptError::TotalChunksUnderflow {
                total_chunks: 19,
                previous_total_chunks: u64::MAX,
            })
        );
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
            Err(TxReceiptError::BlockTotalMismatch {
                expected: 3,
                actual: 2,
            })
        );

        receipt.block_hash = fixture.receipt.block_hash;
        let mut inconsistent = anchor(&fixture);
        inconsistent.total_chunks += 1;
        assert_eq!(
            verify_against_anchor(&receipt, &inconsistent),
            Err(TxReceiptError::BlockTotalMismatch {
                expected: 3,
                actual: 2,
            })
        );
    }

    #[test]
    fn anchor_identity_must_match_receipt() {
        let fixture = fixture(32);
        let mut wrong_block = anchor(&fixture);
        wrong_block.block_hash = H256::repeat_byte(9);
        assert_eq!(
            verify_against_anchor(&fixture.receipt, &wrong_block),
            Err(TxReceiptError::BlockHashMismatch)
        );

        let mut wrong_ledger = anchor(&fixture);
        wrong_ledger.ledger_id = u32::from(DataLedger::Publish);
        assert_eq!(
            verify_against_anchor(&fixture.receipt, &wrong_ledger),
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
            verify_against_anchor(&fixture.receipt, &wrong_root),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );

        let receipt = receipt_for_index(&fixture, 1);
        let mut wrong_previous = anchor(&fixture);
        wrong_previous.previous_total_chunks -= 1;
        assert_eq!(
            verify_against_anchor(&receipt, &wrong_previous),
            Err(TxReceiptError::BlockTotalMismatch {
                expected: 3,
                actual: 2,
            })
        );
    }

    #[test]
    fn anchor_total_must_cover_proved_range() {
        let fixture = fixture(32);
        let mut too_short = anchor(&fixture);
        too_short.total_chunks = fixture.trusted_previous_total_chunks;
        assert_eq!(
            verify_against_anchor(&fixture.receipt, &too_short),
            Err(TxReceiptError::BlockTotalMismatch {
                expected: 0,
                actual: 2,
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
            verify_against_anchor(&receipt, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
    }

    #[test]
    fn anchor_leaf_index_cannot_open_another_tx_with_the_same_data() {
        let fixture = fixture(32);
        assert_eq!(fixture.txs[0].data_root, fixture.txs[1].data_root);
        assert_eq!(fixture.txs[0].data_size, fixture.txs[1].data_size);
        assert_ne!(fixture.txs[0].id, fixture.txs[1].id);

        let mut receipt = fixture.receipt.clone();
        receipt.leaf_index = 1;
        receipt.tx_path = Base64(fixture.paths[1].clone());
        assert_eq!(
            verify_against_anchor(&receipt, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
    }

    #[test]
    fn anchor_rejects_leaf_index_at_or_past_count() {
        let fixture = fixture(32);
        let mut receipt = fixture.receipt.clone();
        receipt.leaf_index = receipt.leaf_count;
        assert_eq!(
            verify_against_anchor(&receipt, &anchor(&fixture)),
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
            verify_against_anchor(&receipt, &zero_root),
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
    fn wrong_trusted_previous_total_is_rejected() {
        let fixture = fixture(32);
        let receipt = receipt_for_index(&fixture, 1);
        assert_eq!(
            super::verify_tx_receipt(
                receipt.tx_id,
                DataLedger::Submit,
                &receipt,
                &fixture.header,
                16,
                &Geometry::MAINNET,
            ),
            Err(TxReceiptError::BlockTotalMismatch {
                expected: 3,
                actual: 2,
            })
        );
    }

    #[test]
    fn proved_range_must_fit_the_signed_ledger_total() {
        let fixture = fixture(32);
        let mut header = fixture.header.clone();
        header.data_ledgers[0].total_chunks = fixture.trusted_previous_total_chunks;
        resign(&fixture, &mut header);
        let mut receipt = fixture.receipt.clone();
        receipt.block_hash = header.block_hash();
        assert_eq!(
            verify_tx_receipt(&receipt, &header),
            Err(TxReceiptError::BlockTotalMismatch {
                expected: 0,
                actual: 2,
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
        changed.data_root = DataRoot(H256::repeat_byte(9));
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        assert_eq!(
            verify_against_anchor(&changed, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        changed = fixture.receipt.clone();
        changed.data_size += 1;
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        assert_eq!(
            verify_against_anchor(&changed, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        changed = fixture.receipt.clone();
        changed.prefix_size += 1;
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        assert_eq!(
            verify_against_anchor(&changed, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        changed = fixture.receipt.clone();
        changed.metadata_format += 1;
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        assert_eq!(
            verify_against_anchor(&changed, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        changed = fixture.receipt.clone();
        changed.tx_id = H256::repeat_byte(9);
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::TransactionNotFound {
                ledger_id: u32::from(DataLedger::Submit),
                tx_id: H256::repeat_byte(9),
            })
        );
        assert_eq!(
            verify_against_anchor(&changed, &anchor(&fixture)),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
        changed = fixture.receipt.clone();
        changed.ledger_id = u32::from(DataLedger::Publish);
        assert_eq!(
            verify_tx_receipt(&changed, &fixture.header),
            Err(TxReceiptError::LedgerNotFound {
                ledger_id: u32::from(DataLedger::Publish),
            })
        );
        assert_eq!(
            verify_against_anchor(&changed, &anchor(&fixture)),
            Err(TxReceiptError::LedgerIdMismatch {
                receipt: u32::from(DataLedger::Publish),
                anchor: u32::from(DataLedger::Submit),
            })
        );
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
        assert_eq!(
            verify_tx_receipt(&receipt, &fixture.header),
            Err(TxReceiptError::TransactionPath(
                TxRootError::FirstLeafStartMismatch { actual: 1 }
            ))
        );
    }

    #[test]
    fn receipt_rejects_a_root_built_with_the_wrong_chunk_size() {
        let fixture = fixture(32);
        let entries = fixture
            .txs
            .iter()
            .map(|tx| {
                DataTransactionLedger::tx_root_entry(
                    fixture.receipt.ledger_id,
                    tx,
                    Geometry::MAINNET.chunk_size() / 2,
                )
            })
            .collect::<Vec<_>>();
        let tree = TxRootTree::from_entries(&entries).unwrap();
        let mut header = fixture.header.clone();
        header.data_ledgers[0].tx_root = H256(*tree.root().as_bytes());
        resign(&fixture, &mut header);
        let mut receipt = fixture.receipt.clone();
        receipt.block_hash = header.block_hash();
        receipt.tx_path = Base64(tree.proof(0).unwrap());
        assert_eq!(
            verify_tx_receipt(&receipt, &header),
            Err(TxReceiptError::TransactionPath(TxRootError::RootMismatch))
        );
    }

    #[test]
    fn receipt_json_has_only_the_minimal_fields_and_encodings() {
        let fixture = fixture(32);
        let json = serde_json::to_value(&fixture.receipt).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 11);
        assert_eq!(json["status"], "pending");
        // RPC: blockHash and dataRoot are base58. txPath is unpadded base64url.
        assert_eq!(
            json["blockHash"],
            fixture.receipt.block_hash.as_bytes().to_base58()
        );
        assert_eq!(
            json["dataRoot"],
            fixture.receipt.data_root.0.as_bytes().to_base58()
        );
        assert_eq!(
            json["txPath"],
            base64_url::encode(fixture.receipt.tx_path.as_slice())
        );
        assert!(json["leafIndex"].is_number());
        assert!(json["leafCount"].is_number());
        assert_eq!(json["leafIndex"], 0);
        assert_eq!(json["leafCount"], 2);
        assert_eq!(json["dataSize"], fixture.receipt.data_size.to_string());
        assert_eq!(json["prefixSize"], "32");
    }

    #[test]
    fn verifiers_ignore_receipt_status() {
        let fixture = fixture(32);
        let mut final_receipt = fixture.receipt.clone();
        final_receipt.status = TxReceiptStatus::Final;
        assert_eq!(
            serde_json::to_value(&final_receipt).unwrap()["status"],
            "final"
        );
        assert_ne!(fixture.receipt.status, final_receipt.status);
        assert_eq!(
            verify_tx_receipt(&fixture.receipt, &fixture.header).unwrap(),
            verify_tx_receipt(&final_receipt, &fixture.header).unwrap()
        );
        let trusted = anchor(&fixture);
        assert_eq!(
            verify_against_anchor(&fixture.receipt, &trusted).unwrap(),
            verify_against_anchor(&final_receipt, &trusted).unwrap()
        );
    }

    #[test]
    fn receipt_json_rejects_leaf_values_above_u32() {
        let fixture = fixture(32);
        let mut json = serde_json::to_value(&fixture.receipt).unwrap();
        json["leafCount"] = serde_json::json!(u64::from(u32::MAX) + 1);
        assert!(serde_json::from_value::<TxReceipt>(json).is_err());
    }

    fn tree_bytes(chunks: usize, partial_last: bool) -> Vec<u8> {
        let chunk = Geometry::TESTING.chunk_size() as usize;
        let len = if partial_last {
            chunks.saturating_sub(1) * chunk + chunk / 2
        } else {
            chunks * chunk
        };
        (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
    }

    fn testing_tree(bytes: &[u8]) -> irys_data_tree::DataTree {
        irys_data_tree::DataTree::from_bytes(Geometry::TESTING, bytes).unwrap()
    }

    fn verified_for(tree: &irys_data_tree::DataTree) -> VerifiedTxReceipt {
        VerifiedTxReceipt {
            block_hash: H256::zero(),
            ledger_id: 0,
            tx_id: H256::repeat_byte(3),
            data_root: DataRoot(H256(*tree.data_root().as_bytes())),
            data_size: tree.data_size(),
            prefix_size: 0,
            metadata_format: 0,
            block_chunk_range: 0..u64::from(tree.chunk_count()),
            ledger_chunk_offset: 0,
        }
    }

    fn chunk_proof(tree: &irys_data_tree::DataTree, start: u32, end: u32) -> ChunkRangeProof {
        ChunkRangeProof {
            chunk_start: start,
            chunk_end: end,
            proof: Base64(
                tree.chunk_root_range_proof(start, end - start)
                    .unwrap()
                    .into_bytes(),
            ),
        }
    }

    fn opened_roots(
        verified: &VerifiedTxReceipt,
        proof: &ChunkRangeProof,
        start: u32,
        end: u32,
        geometry: &Geometry,
    ) -> Vec<H256> {
        verify_chunk_range_proof(verified, proof, start, end, geometry)
            .unwrap()
            .roots()
            .to_vec()
    }

    fn tree_roots(tree: &irys_data_tree::DataTree, start: u32, end: u32) -> Vec<H256> {
        (start..end)
            .map(|index| H256(*tree.chunk_root(index).unwrap().as_bytes()))
            .collect()
    }

    #[test]
    fn receipt_json_omits_an_absent_chunk_range() {
        let fixture = fixture(32);
        assert!(fixture.receipt.chunk_range.is_none());
        let json = serde_json::to_value(&fixture.receipt).unwrap();
        assert!(json.get("chunkRange").is_none());
        assert_eq!(json.as_object().unwrap().len(), 11);
        let parsed: TxReceipt = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, fixture.receipt);
    }

    #[test]
    fn receipt_json_encodes_a_chunk_range_proof() {
        let mut receipt = fixture(32).receipt;
        receipt.chunk_range = Some(ChunkRangeProof {
            chunk_start: 1,
            chunk_end: 3,
            proof: Base64(b"proof".to_vec()),
        });
        let json = serde_json::to_value(&receipt).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 12);
        assert_eq!(json["chunkRange"]["chunkStart"], 1);
        assert_eq!(json["chunkRange"]["chunkEnd"], 3);
        assert!(json["chunkRange"]["proof"].is_string());
        let parsed: TxReceipt = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, receipt);
    }

    #[test]
    fn chunk_range_receipt_opens_first_middle_last_and_partial_chunks() {
        let tree = testing_tree(&tree_bytes(3, true));
        assert_eq!(tree.chunk_count(), 3);
        let verified = verified_for(&tree);
        let geometry = Geometry::TESTING;
        for (start, end) in [(0, 1), (1, 2), (2, 3), (0, 2), (1, 3)] {
            let proof = chunk_proof(&tree, start, end);
            assert_eq!(
                opened_roots(&verified, &proof, start, end, &geometry),
                tree_roots(&tree, start, end)
            );
        }
    }

    #[test]
    fn chunk_range_receipt_opens_the_whole_transaction() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let proof = chunk_proof(&tree, 0, 3);
        assert_eq!(
            opened_roots(&verified, &proof, 0, 3, &Geometry::TESTING),
            tree_roots(&tree, 0, 3)
        );
    }

    #[test]
    fn chunk_range_receipt_for_one_chunk_matches_the_chunk_path() {
        let tree = testing_tree(&tree_bytes(1, false));
        let verified = verified_for(&tree);
        let proof = chunk_proof(&tree, 0, 1);
        assert_eq!(proof.proof.0, tree.chunk_proof(0).unwrap().into_bytes());
        assert_eq!(
            opened_roots(&verified, &proof, 0, 1, &Geometry::TESTING),
            tree_roots(&tree, 0, 1)
        );
    }

    #[test]
    fn chunk_range_receipt_rejects_a_changed_root() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let mut proof = chunk_proof(&tree, 0, 2);
        proof.proof.0[4] ^= 0xff;
        let error = verify_chunk_range_proof(&verified, &proof, 0, 2, &Geometry::TESTING)
            .expect_err("changed root");
        assert!(matches!(error, ChunkRangeProofError::InvalidProof(_)));
    }

    #[test]
    fn chunk_range_receipt_rejects_a_changed_sibling() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let mut proof = chunk_proof(&tree, 0, 2);
        let last = proof.proof.0.len() - 1;
        proof.proof.0[last] ^= 0xff;
        let error = verify_chunk_range_proof(&verified, &proof, 0, 2, &Geometry::TESTING)
            .expect_err("changed sibling");
        assert!(matches!(error, ChunkRangeProofError::InvalidProof(_)));
    }

    #[test]
    fn chunk_range_receipt_rejects_a_different_range() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let proof = chunk_proof(&tree, 0, 1);
        let error = verify_chunk_range_proof(&verified, &proof, 1, 2, &Geometry::TESTING)
            .expect_err("proof is for another range");
        assert_eq!(
            error,
            ChunkRangeProofError::RangeMismatch {
                start: 0,
                end: 1,
                requested_start: 1,
                requested_end: 2,
            }
        );
    }

    #[test]
    fn chunk_range_receipt_rejects_a_proof_whose_start_differs() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let mut proof = chunk_proof(&tree, 0, 2);
        proof.chunk_start = 1;
        assert_eq!(
            verify_chunk_range_proof(&verified, &proof, 0, 2, &Geometry::TESTING)
                .expect_err("proof start differs"),
            ChunkRangeProofError::RangeMismatch {
                start: 1,
                end: 2,
                requested_start: 0,
                requested_end: 2,
            }
        );
    }

    #[test]
    fn chunk_range_receipt_rejects_a_proof_whose_end_differs() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let mut proof = chunk_proof(&tree, 0, 2);
        proof.chunk_end = 1;
        assert_eq!(
            verify_chunk_range_proof(&verified, &proof, 0, 2, &Geometry::TESTING)
                .expect_err("proof end differs"),
            ChunkRangeProofError::RangeMismatch {
                start: 0,
                end: 1,
                requested_start: 0,
                requested_end: 2,
            }
        );
    }

    #[test]
    fn chunk_range_receipt_rejects_a_different_data_size() {
        let tree = testing_tree(&tree_bytes(3, true));
        let mut verified = verified_for(&tree);
        // This tree has 3 chunks. One chunk changes the depth, so the proof
        // does not open. A path alone need not fix the chunk count: chunk 0
        // has the same right siblings for 3 chunks and for 4. The verified
        // transaction receipt fixes the exact size.
        verified.data_size = Geometry::TESTING.chunk_size();
        let proof = chunk_proof(&tree, 0, 1);
        assert!(matches!(
            verify_chunk_range_proof(&verified, &proof, 0, 1, &Geometry::TESTING),
            Err(ChunkRangeProofError::InvalidProof(_))
        ));
    }

    #[test]
    fn chunk_range_receipt_rejects_a_different_data_root() {
        let tree = testing_tree(&tree_bytes(3, true));
        let mut verified = verified_for(&tree);
        verified.data_root = DataRoot(H256::repeat_byte(9));
        let proof = chunk_proof(&tree, 0, 1);
        assert!(matches!(
            verify_chunk_range_proof(&verified, &proof, 0, 1, &Geometry::TESTING),
            Err(ChunkRangeProofError::InvalidProof(_))
        ));
    }

    #[test]
    fn chunk_range_receipt_rejects_a_different_geometry() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let proof = chunk_proof(&tree, 0, 1);
        assert!(matches!(
            verify_chunk_range_proof(&verified, &proof, 0, 1, &Geometry::MAINNET),
            Err(ChunkRangeProofError::InvalidProof(_))
        ));
    }

    #[test]
    fn chunk_range_receipt_rejects_a_part_from_another_transaction() {
        let tree = testing_tree(&tree_bytes(3, true));
        let other = testing_tree(&tree_bytes(3, false));
        let verified = verified_for(&tree);
        let proof = chunk_proof(&other, 0, 2);
        assert!(matches!(
            verify_chunk_range_proof(&verified, &proof, 0, 2, &Geometry::TESTING),
            Err(ChunkRangeProofError::InvalidProof(_))
        ));
    }

    fn stored_paths(tree: &irys_data_tree::DataTree, start: u32, end: u32) -> Vec<Vec<u8>> {
        (start..end)
            .map(|index| tree.chunk_proof(index).unwrap().into_bytes())
            .collect()
    }

    #[test]
    fn chunk_range_proof_from_paths_matches_the_tree_proof() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let paths = stored_paths(&tree, 1, 3);
        let proof = build_chunk_range_proof(
            verified.data_root,
            verified.data_size,
            1,
            3,
            &paths,
            &Geometry::TESTING,
        )
        .unwrap();
        assert_eq!(proof.chunk_start, 1);
        assert_eq!(proof.chunk_end, 3);
        assert_eq!(
            proof.proof.0,
            tree.chunk_root_range_proof(1, 2).unwrap().into_bytes()
        );
        assert_eq!(
            opened_roots(&verified, &proof, 1, 3, &Geometry::TESTING),
            tree_roots(&tree, 1, 3)
        );
    }

    #[test]
    fn chunk_range_proof_from_paths_opens_256_chunks() {
        let tree = testing_tree(&tree_bytes(256, false));
        let verified = verified_for(&tree);
        let paths = stored_paths(&tree, 0, 256);
        let proof = build_chunk_range_proof(
            verified.data_root,
            verified.data_size,
            0,
            256,
            &paths,
            &Geometry::TESTING,
        )
        .unwrap();
        assert_eq!(proof.chunk_end - proof.chunk_start, 256);
        let roots = opened_roots(&verified, &proof, 0, 256, &Geometry::TESTING);
        assert_eq!(roots.len(), 256);
        assert_eq!(roots[0], tree_roots(&tree, 0, 1)[0]);
        assert_eq!(roots[255], tree_roots(&tree, 255, 256)[0]);
    }

    #[test]
    fn chunk_range_proof_from_paths_rejects_a_damaged_path() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let mut paths = stored_paths(&tree, 0, 2);
        paths[0][4] ^= 0xff;
        let error = build_chunk_range_proof(
            verified.data_root,
            verified.data_size,
            0,
            2,
            &paths,
            &Geometry::TESTING,
        )
        .expect_err("damaged path");
        assert!(matches!(error, ChunkRangeProofError::InvalidProof(_)));
    }

    /// The last chunk of a max-sized upload has exclusive end `u32::MAX`.
    #[test]
    fn chunk_range_proof_opens_when_chunk_end_is_u32_max() {
        let sample = testing_tree(&tree_bytes(3, false));
        let sample_path = sample.chunk_proof(1).unwrap().into_bytes();
        let sample_root = irys_data_tree::NodeHash::from(
            <[u8; irys_data_tree::HASH_SIZE]>::try_from(&sample_path[4..36]).unwrap(),
        );
        let climbed = climb_chunk_path(1, sample.chunk_count(), &sample_root, &sample_path[36..]);
        assert_eq!(
            climbed.as_bytes(),
            sample.data_root().as_bytes(),
            "the test climb must match a real chunk path"
        );

        let chunk_index = u32::MAX - 1;
        let chunk_count = u32::MAX;
        let siblings = irys_data_tree::depth(chunk_index, chunk_count).expect("last chunk depth");
        let chunk_root = irys_data_tree::NodeHash::from([0xAB; irys_data_tree::HASH_SIZE]);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk_index.to_be_bytes());
        bytes.extend_from_slice(chunk_root.as_bytes());
        for _ in 0..siblings {
            bytes.extend_from_slice(&[0x11; irys_data_tree::HASH_SIZE]);
        }
        let data_root = climb_chunk_path(
            chunk_index,
            chunk_count,
            &chunk_root,
            &bytes[irys_data_tree::CHUNK_ROOT_ITEM_SIZE..],
        );
        let geometry = Geometry::MAINNET;
        let verified = VerifiedTxReceipt {
            block_hash: H256::zero(),
            ledger_id: 0,
            tx_id: H256::zero(),
            data_root: DataRoot(H256(*data_root.as_bytes())),
            data_size: geometry.max_data_size(),
            prefix_size: 0,
            metadata_format: 0,
            block_chunk_range: 0..u64::from(chunk_count),
            ledger_chunk_offset: 0,
        };
        let proof = ChunkRangeProof {
            chunk_start: chunk_index,
            chunk_end: u32::MAX,
            proof: Base64(bytes),
        };
        let roots = verify_chunk_range_proof(&verified, &proof, chunk_index, u32::MAX, &geometry)
            .expect("exclusive end u32::MAX opens");
        assert_eq!(roots.roots(), &[H256(*chunk_root.as_bytes())]);
    }

    #[test]
    fn chunk_range_proof_rejects_an_inverted_range() {
        let tree = testing_tree(&tree_bytes(1, false));
        let verified = verified_for(&tree);
        let inverted = ChunkRangeProof {
            chunk_start: u32::MAX,
            chunk_end: 0,
            proof: Base64(vec![]),
        };
        assert_eq!(
            verify_chunk_range_proof(&verified, &inverted, 0, 1, &Geometry::TESTING)
                .expect_err("inverted proof"),
            ChunkRangeProofError::RangeMismatch {
                start: u32::MAX,
                end: 0,
                requested_start: 0,
                requested_end: 1,
            }
        );
        let proof = chunk_proof(&tree, 0, 1);
        assert_eq!(
            verify_chunk_range_proof(&verified, &proof, 2, 1, &Geometry::TESTING)
                .expect_err("inverted request"),
            ChunkRangeProofError::EmptyRange { start: 2, end: 1 }
        );
    }

    #[test]
    fn chunk_range_proof_rejects_an_empty_range_with_matching_bounds() {
        let tree = testing_tree(&tree_bytes(1, false));
        let verified = verified_for(&tree);
        let bytes = chunk_proof(&tree, 0, 1).proof;
        let proof = ChunkRangeProof {
            chunk_start: 5,
            chunk_end: 5,
            proof: bytes,
        };
        assert_eq!(
            verify_chunk_range_proof(&verified, &proof, 5, 5, &Geometry::TESTING)
                .expect_err("empty range"),
            ChunkRangeProofError::EmptyRange { start: 5, end: 5 }
        );
    }

    #[test]
    fn chunk_range_proof_rejects_equal_inverted_bounds() {
        let tree = testing_tree(&tree_bytes(1, false));
        let verified = verified_for(&tree);
        let bytes = chunk_proof(&tree, 0, 1).proof;
        let proof = ChunkRangeProof {
            chunk_start: 2,
            chunk_end: 1,
            proof: bytes,
        };
        assert_eq!(
            verify_chunk_range_proof(&verified, &proof, 2, 1, &Geometry::TESTING)
                .expect_err("equal inverted bounds"),
            ChunkRangeProofError::EmptyRange { start: 2, end: 1 }
        );
    }

    #[test]
    fn chunk_range_proof_from_paths_rejects_a_path_count_that_is_not_the_range() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let paths = stored_paths(&tree, 0, 1);
        let error = build_chunk_range_proof(
            verified.data_root,
            verified.data_size,
            0,
            2,
            &paths,
            &Geometry::TESTING,
        )
        .expect_err("one path is not a two-chunk range");
        assert_eq!(
            error,
            ChunkRangeProofError::InvalidProof(VerifyError::ChunkPathCountMismatch {
                expected: 2,
                actual: 1
            })
        );
    }

    /// An inverted range is empty. The builder reports the caller's bounds.
    #[test]
    fn build_chunk_range_proof_rejects_an_inverted_range() {
        let tree = testing_tree(&tree_bytes(1, false));
        let verified = verified_for(&tree);
        let paths = stored_paths(&tree, 0, 1);
        let with_paths = build_chunk_range_proof(
            verified.data_root,
            verified.data_size,
            5,
            2,
            &paths,
            &Geometry::TESTING,
        )
        .expect_err("inverted range");
        assert_eq!(
            with_paths,
            ChunkRangeProofError::EmptyRange { start: 5, end: 2 }
        );
        let with_no_paths = build_chunk_range_proof(
            verified.data_root,
            verified.data_size,
            5,
            5,
            &[] as &[Vec<u8>],
            &Geometry::TESTING,
        )
        .expect_err("empty range");
        assert_eq!(
            with_no_paths,
            ChunkRangeProofError::EmptyRange { start: 5, end: 5 }
        );
    }

    /// RFC 9162 side of the next sibling. `true` means the sibling is on the left.
    fn proof_sibling_is_left(node_index: &mut usize, last_index: &mut usize) -> Option<bool> {
        if *last_index == 0 {
            return None;
        }
        let left = if *node_index & 1 == 1 || *node_index == *last_index {
            while *node_index & 1 == 0 && *node_index != 0 {
                *node_index >>= 1;
                *last_index >>= 1;
            }
            true
        } else {
            false
        };
        *node_index >>= 1;
        *last_index >>= 1;
        Some(left)
    }

    fn climb_chunk_path(
        chunk_index: u32,
        chunk_count: u32,
        chunk_root: &irys_data_tree::NodeHash,
        siblings: &[u8],
    ) -> irys_data_tree::NodeHash {
        let mut running = irys_data_tree::chunk_leaf(chunk_index, chunk_root);
        let mut node_index = usize::try_from(chunk_index).expect("chunk index fits usize");
        let mut last_index = usize::try_from(chunk_count).expect("chunk count fits usize") - 1;
        for sibling in siblings.chunks_exact(irys_data_tree::HASH_SIZE) {
            let left = proof_sibling_is_left(&mut node_index, &mut last_index).expect("sibling");
            let bytes = <[u8; irys_data_tree::HASH_SIZE]>::try_from(sibling).expect("hash");
            let sibling = irys_data_tree::NodeHash::from(bytes);
            running = if left {
                irys_data_tree::node(&sibling, &running)
            } else {
                irys_data_tree::node(&running, &sibling)
            };
        }
        assert!(
            proof_sibling_is_left(&mut node_index, &mut last_index).is_none(),
            "the path did not consume every sibling"
        );
        running
    }

    /// Counts allocations of at least 1 MiB on this thread while the flag is set.
    struct BigAllocCounter;

    thread_local! {
        static COUNT_BIG_ALLOCS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static BIG_ALLOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    unsafe impl std::alloc::GlobalAlloc for BigAllocCounter {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let counting = COUNT_BIG_ALLOCS
                .try_with(std::cell::Cell::get)
                .unwrap_or(false);
            if counting && layout.size() >= 1_048_576 {
                let _ = BIG_ALLOCS.try_with(|cell| cell.set(cell.get().saturating_add(1)));
            }
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static BIG_ALLOC_COUNTER: BigAllocCounter = BigAllocCounter;

    /// A one-chunk proof is 36 bytes (`be32` plus one chunk root). A 1 MiB proof
    /// is rejected for that length, and the verifier does not copy it first.
    #[test]
    fn chunk_range_receipt_rejects_an_oversized_proof_without_copying_it() {
        let tree = testing_tree(&tree_bytes(1, false));
        let verified = verified_for(&tree);
        let mut proof = chunk_proof(&tree, 0, 1);
        assert_eq!(proof.proof.0.len(), 36);
        proof.proof.0 = vec![0_u8; 1_048_576];
        BIG_ALLOCS.with(|cell| cell.set(0));
        COUNT_BIG_ALLOCS.with(|cell| cell.set(true));
        let error = verify_chunk_range_proof(&verified, &proof, 0, 1, &Geometry::TESTING);
        COUNT_BIG_ALLOCS.with(|cell| cell.set(false));
        assert_eq!(
            BIG_ALLOCS.with(std::cell::Cell::get),
            0,
            "the oversized proof was copied"
        );
        assert_eq!(
            error,
            Err(ChunkRangeProofError::InvalidProof(
                VerifyError::InvalidProofLength {
                    expected: 36,
                    actual: 1_048_576,
                }
            ))
        );
    }

    #[test]
    fn testing_geometry_receipt_verifies_and_mainnet_geometry_rejects_it() {
        // Two testing chunks. Mainnet's chunk is larger, so the width is 1.
        let geometry = Geometry::TESTING;
        let fixture = fixture_on_ledger_with_geometry(32, &[2], DataLedger::Submit, &geometry);
        let verified = super::verify_tx_receipt(
            fixture.receipt.tx_id,
            DataLedger::Submit,
            &fixture.receipt,
            &fixture.header,
            TRUSTED_PREVIOUS_TOTAL_CHUNKS,
            &geometry,
        )
        .expect("a receipt verifies under the geometry that built it");
        assert_eq!(verified.block_chunk_range, 0..2);
        assert_eq!(verified.ledger_chunk_offset, TRUSTED_PREVIOUS_TOTAL_CHUNKS);
        let from_anchor = super::verify_tx_receipt_against_anchor(
            fixture.receipt.tx_id,
            &fixture.receipt,
            &anchor(&fixture),
            &geometry,
        )
        .expect("the anchor path uses the same geometry");
        assert_eq!(from_anchor, verified);

        let wrong = Err(TxReceiptError::TransactionPath(
            TxRootError::LastLeafEndMismatch {
                expected: 2,
                actual: 1,
            },
        ));
        assert_eq!(
            super::verify_tx_receipt(
                fixture.receipt.tx_id,
                DataLedger::Submit,
                &fixture.receipt,
                &fixture.header,
                TRUSTED_PREVIOUS_TOTAL_CHUNKS,
                &Geometry::MAINNET,
            ),
            wrong
        );
        assert_eq!(
            super::verify_tx_receipt_against_anchor(
                fixture.receipt.tx_id,
                &fixture.receipt,
                &anchor(&fixture),
                &Geometry::MAINNET,
            ),
            wrong
        );
    }

    #[test]
    fn receipt_rejects_zero_size_a_short_path_and_an_empty_ledger() {
        let fixture = fixture(32);
        let mut zero = fixture.receipt.clone();
        zero.data_size = 0;
        assert_eq!(
            verify_tx_receipt(&zero, &fixture.header),
            Err(TxReceiptError::TransactionPath(TxRootError::DataSizeZero))
        );

        let mut empty_path = fixture.receipt.clone();
        empty_path.tx_path = Base64(Vec::new());
        assert!(matches!(
            verify_tx_receipt(&empty_path, &fixture.header),
            Err(TxReceiptError::TransactionPath(
                TxRootError::InvalidProofLength { .. }
            ))
        ));

        let mut short = fixture.receipt.clone();
        short.tx_path.0.pop();
        assert!(matches!(
            verify_tx_receipt(&short, &fixture.header),
            Err(TxReceiptError::TransactionPath(
                TxRootError::InvalidProofLength { .. }
            ))
        ));

        let mut corrupt = fixture.receipt.clone();
        let last = corrupt.tx_path.0.len() - 1;
        corrupt.tx_path.0[last] ^= 1;
        assert!(verify_tx_receipt(&corrupt, &fixture.header).is_err());

        let mut header = fixture.header.clone();
        header.data_ledgers[0].tx_ids.0.clear();
        resign(&fixture, &mut header);
        let mut missing = fixture.receipt.clone();
        missing.block_hash = header.block_hash();
        missing.leaf_count = 0;
        assert!(matches!(
            verify_tx_receipt(&missing, &header),
            Err(TxReceiptError::TransactionNotFound { .. })
        ));
    }

    #[test]
    fn receipt_accepts_a_ledger_total_of_u64_max() {
        let geometry = Geometry::new(1, 1).expect("one-byte chunks");
        let fixture = fixture_on_ledger_with_geometry(0, &[1], DataLedger::Submit, &geometry);
        let mut header = fixture.header.clone();
        header.data_ledgers[0].total_chunks = u64::MAX;
        resign(&fixture, &mut header);
        let mut receipt = fixture.receipt.clone();
        receipt.block_hash = header.block_hash();
        let verified = super::verify_tx_receipt(
            receipt.tx_id,
            DataLedger::Submit,
            &receipt,
            &header,
            u64::MAX - 1,
            &geometry,
        )
        .expect("one chunk at the last u64 offset fits");
        assert_eq!(verified.ledger_chunk_offset, u64::MAX - 1);
        assert_eq!(verified.block_chunk_range, 0..1);
    }
}
