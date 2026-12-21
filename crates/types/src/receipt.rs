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
    Base64, DataLedger, DataRoot, H256, IrysBlockHeader, string_u64, verify_tx_root_proof,
};
use irys_data_tree::{
    Geometry, NotedProof, NotedRoot, NotedVerifyError, TxRootDomain, TxRootEntry,
};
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
    /// The serving node's view. Not part of the proof.
    pub status: TxReceiptStatus,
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
/// replace a value the verifier bound.
///
/// ```compile_fail
/// use irys_types::{H256, VerifiedTxReceipt};
/// fn peek(receipt: &VerifiedTxReceipt) -> H256 {
///     receipt.tx_id
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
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
    TransactionPath(NotedVerifyError),
    #[error(
        "trusted total_chunks {total_chunks} is below previous_total_chunks {previous_total_chunks}"
    )]
    TotalChunksUnderflow {
        total_chunks: u64,
        previous_total_chunks: u64,
    },
    #[error("opened ledger end {end} is past the trusted block total {total}")]
    PastLedgerTotal { total: u64, end: u64 },
    #[error("last leaf end {actual} does not match the trusted block total {expected}")]
    LastLeafTotalMismatch { expected: u64, actual: u64 },
}

/// Verify a transaction receipt against a signed block header.
///
/// `expected_tx_id` and `expected_ledger` are the transaction and ledger the
/// caller asked for. `geometry` is the consensus geometry of the chain the
/// caller trusts. It must not come from the receipt or from the node that
/// served the receipt. This function does no I/O and does not read
/// `receipt.status`. Status is the serving node's view of finality. It is not
/// part of the proof. The caller must make sure that `block_header` is on a
/// chain that the caller trusts. Signature verification does not prove chain
/// membership. A version 1 header must contain its signed PoA chunk. A version
/// 2 header can have `poa.chunk = None` because its signing preimage does not
/// contain the chunk. `trusted_previous_total_chunks` must come from the
/// previous block's ledger entry in a trusted chain index. A missing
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
        &NotedRoot::<TxRootDomain>::from_header(ledger.tx_root.0),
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
/// receipt. This function does no I/O and does not read `receipt.status`.
/// Status is the serving node's view of finality. It is not part of the proof.
/// Every anchor field must come from a block index that the caller trusts, for
/// example the caller's own synced node. No anchor field may come from the
/// receipt.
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
        &NotedRoot::<TxRootDomain>::from_anchor(anchor.tx_root.0),
        receipt.leaf_index,
        receipt.leaf_count,
        anchor.previous_total_chunks,
        anchor.total_chunks,
        geometry,
    )
}

fn verify_tx_receipt_with_trusted_values(
    receipt: &TxReceipt,
    tx_root: &NotedRoot<TxRootDomain>,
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
    let block_chunk_range = verify_tx_root_proof(
        tx_root,
        leaf_index,
        leaf_count,
        &NotedProof::<TxRootDomain>::from_receipt(receipt.tx_path.0.clone()),
        &tx_entry,
    )
    .map_err(TxReceiptError::TransactionPath)?;
    if block_chunk_range.end > trusted_block_total {
        return Err(TxReceiptError::PastLedgerTotal {
            total: trusted_block_total,
            end: block_chunk_range.end,
        });
    }
    if leaf_index + 1 == leaf_count && block_chunk_range.end != trusted_block_total {
        return Err(TxReceiptError::LastLeafTotalMismatch {
            expected: trusted_block_total,
            actual: block_chunk_range.end,
        });
    }
    // A range past the trusted block total must not wrap the absolute offset.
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
    use irys_data_tree::{Geometry, NotedError, NotedTree, NotedVerifyError, TxRootDomain};
    use rstest::rstest;

    const PREV_CHUNKS: u64 = 17;

    struct Fixture {
        receipt: TxReceipt,
        header: IrysBlockHeader,
        signer: IrysSigner,
        txs: Vec<DataTransactionHeader>,
        paths: Vec<Vec<u8>>,
        prev_chunks: u64,
    }

    impl Fixture {
        fn build(
            prefix_size: u64,
            chunk_widths: &[u64],
            ledger: DataLedger,
            geometry: &Geometry,
        ) -> Self {
            let txs: Vec<_> = chunk_widths
                .iter()
                .copied()
                .enumerate()
                .map(|(i, w)| {
                    let mut tx = DataTransactionHeader::default();
                    tx.id = H256::repeat_byte(u8::try_from(i + 1).unwrap());
                    tx.data_root = DataRoot(H256::repeat_byte(7));
                    tx.data_size = w.checked_mul(geometry.chunk_size()).unwrap();
                    tx.prefix_size = prefix_size;
                    tx.metadata_format = 1;
                    tx
                })
                .collect();
            let ledger_id = u32::from(ledger);
            let (tx_root, proofs) =
                DataTransactionLedger::merklize_tx_root(ledger_id, &txs, geometry.chunk_size())
                    .unwrap();
            let paths: Vec<_> = proofs.into_iter().map(|p| p.proof).collect();

            let mut header = IrysBlockHeader::new_mock_header();
            header.data_ledgers = vec![DataTransactionLedger {
                ledger_id,
                tx_root,
                tx_ids: H256List(txs.iter().map(|tx| tx.id).collect()),
                total_chunks: PREV_CHUNKS + chunk_widths.iter().sum::<u64>(),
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
                status: TxReceiptStatus::Pending,
            };
            Self {
                receipt,
                header,
                signer,
                txs,
                paths,
                prev_chunks: PREV_CHUNKS,
            }
        }

        fn default_two() -> Self {
            Self::build(32, &[1, 1], DataLedger::Submit, &Geometry::MAINNET)
        }

        fn resign(&self, header: &mut IrysBlockHeader) {
            self.signer.sign_block_header(header).unwrap();
        }

        fn anchor(&self) -> TxRootAnchor {
            let ledger = &self.header.data_ledgers[0];
            TxRootAnchor {
                block_hash: self.receipt.block_hash,
                ledger_id: self.receipt.ledger_id,
                tx_root: ledger.tx_root,
                total_chunks: ledger.total_chunks,
                previous_total_chunks: self.prev_chunks,
            }
        }

        fn receipt_at(&self, index: usize) -> TxReceipt {
            let tx = &self.txs[index];
            TxReceipt {
                tx_id: tx.id,
                leaf_index: u32::try_from(index).unwrap(),
                data_root: tx.data_root,
                data_size: tx.data_size,
                prefix_size: tx.prefix_size,
                metadata_format: tx.metadata_format,
                tx_path: Base64(self.paths[index].clone()),
                ..self.receipt.clone()
            }
        }

        fn verify_with(
            &self,
            tx_id: H256,
            ledger: DataLedger,
            receipt: &TxReceipt,
            prev: u64,
            geometry: &Geometry,
        ) -> Result<VerifiedTxReceipt, TxReceiptError> {
            verify_tx_receipt(tx_id, ledger, receipt, &self.header, prev, geometry)
        }

        fn verify_anchor_with(
            &self,
            tx_id: H256,
            receipt: &TxReceipt,
            geometry: &Geometry,
        ) -> Result<VerifiedTxReceipt, TxReceiptError> {
            verify_tx_receipt_against_anchor(tx_id, receipt, &self.anchor(), geometry)
        }
    }

    fn verify_hdr(
        receipt: &TxReceipt,
        header: &IrysBlockHeader,
    ) -> Result<VerifiedTxReceipt, TxReceiptError> {
        verify_tx_receipt(
            receipt.tx_id,
            DataLedger::try_from(receipt.ledger_id).expect("fixture ledger id"),
            receipt,
            header,
            PREV_CHUNKS,
            &Geometry::MAINNET,
        )
    }

    fn verify_anchor(
        receipt: &TxReceipt,
        anchor: &TxRootAnchor,
    ) -> Result<VerifiedTxReceipt, TxReceiptError> {
        verify_tx_receipt_against_anchor(receipt.tx_id, receipt, anchor, &Geometry::MAINNET)
    }

    fn assert_entry_mismatch(result: Result<VerifiedTxReceipt, TxReceiptError>) {
        assert!(
            matches!(
                result,
                Err(TxReceiptError::TransactionPath(
                    NotedVerifyError::EntryMismatch { .. }
                ))
            ),
            "{result:?}"
        );
    }

    #[test]
    fn honest_receipts_and_max_offset_verify_by_both_paths() {
        let f = Fixture::build(32, &[1, 3, 2], DataLedger::Submit, &Geometry::MAINNET);
        for (i, expected_range) in [0..1, 1..4, 4..6].into_iter().enumerate() {
            let r = f.receipt_at(i);
            let from_hdr = verify_hdr(&r, &f.header).unwrap();
            let from_anchor = verify_anchor(&r, &f.anchor()).unwrap();
            assert_eq!(from_hdr.block_chunk_range(), expected_range);
            assert_eq!(
                from_hdr.ledger_chunk_offset(),
                PREV_CHUNKS + expected_range.start
            );
            assert_eq!(from_hdr.metadata_format(), 1);
            assert_eq!(from_anchor, from_hdr);
        }

        // One chunk at the last u64 offset fits without overflowing.
        let one_byte = Geometry::new(1, 1).expect("one-byte chunks");
        let f = Fixture::build(0, &[1], DataLedger::Submit, &one_byte);
        let mut header = f.header.clone();
        header.data_ledgers[0].total_chunks = u64::MAX;
        f.resign(&mut header);
        let mut receipt = f.receipt.clone();
        receipt.block_hash = header.block_hash();
        let verified = verify_tx_receipt(
            receipt.tx_id,
            DataLedger::Submit,
            &receipt,
            &header,
            u64::MAX - 1,
            &one_byte,
        )
        .expect("one chunk at the last u64 offset fits");
        assert_eq!(verified.ledger_chunk_offset(), u64::MAX - 1);
        assert_eq!(verified.block_chunk_range(), 0..1);
    }

    #[test]
    fn receipt_binds_caller_geometry_and_chunk_size() {
        // Testing chunks verified under Testing pass; Mainnet's larger chunk changes width to 1.
        for (prefix, width) in [(0_u64, 3_u64), (32, 2)] {
            let f = Fixture::build(prefix, &[width], DataLedger::Submit, &Geometry::TESTING);
            let from_hdr = f
                .verify_with(
                    f.receipt.tx_id,
                    DataLedger::Submit,
                    &f.receipt,
                    PREV_CHUNKS,
                    &Geometry::TESTING,
                )
                .expect("receipt verifies under the geometry that built it");
            assert_eq!(from_hdr.block_chunk_range(), 0..width);
            assert_eq!(from_hdr.ledger_chunk_offset(), PREV_CHUNKS);
            assert_eq!(
                f.verify_anchor_with(f.receipt.tx_id, &f.receipt, &Geometry::TESTING)
                    .expect("anchor path uses the same geometry"),
                from_hdr
            );

            for res in [
                f.verify_with(
                    f.receipt.tx_id,
                    DataLedger::Submit,
                    &f.receipt,
                    PREV_CHUNKS,
                    &Geometry::MAINNET,
                ),
                f.verify_anchor_with(f.receipt.tx_id, &f.receipt, &Geometry::MAINNET),
            ] {
                assert!(
                    matches!(
                        res,
                        Err(TxReceiptError::TransactionPath(
                            NotedVerifyError::RangeWidthMismatch {
                                expected: 1,
                                actual,
                                actual_start: 0,
                                actual_end,
                            }
                        )) if actual == width && actual_end == width
                    ),
                    "{res:?}"
                );
            }
        }

        // Root built with half-sized chunks fails RangeWidthMismatch under Mainnet.
        let f = Fixture::default_two();
        let entries: Vec<_> = f
            .txs
            .iter()
            .map(|tx| {
                DataTransactionLedger::tx_root_entry(
                    f.receipt.ledger_id,
                    tx,
                    Geometry::MAINNET.chunk_size() / 2,
                )
            })
            .collect();
        let tree = NotedTree::<TxRootDomain>::from_entries(&entries).unwrap();
        let mut header = f.header.clone();
        header.data_ledgers[0].tx_root = H256(*tree.root().as_bytes());
        f.resign(&mut header);
        let mut receipt = f.receipt.clone();
        receipt.block_hash = header.block_hash();
        receipt.tx_path = Base64(tree.proof(0).unwrap().into_bytes());
        assert!(matches!(
            verify_hdr(&receipt, &header),
            Err(TxReceiptError::TransactionPath(
                NotedVerifyError::RangeWidthMismatch {
                    expected: 1,
                    actual: 2,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn caller_identity_and_anchor_checks() {
        let f = Fixture::default_two();
        let sibling = f.receipt_at(1);
        let tx_mismatch = TxReceiptError::TxIdMismatch {
            expected: f.txs[0].id,
            actual: f.txs[1].id,
        };
        assert_eq!(
            f.verify_with(
                f.txs[0].id,
                DataLedger::Submit,
                &sibling,
                PREV_CHUNKS,
                &Geometry::MAINNET
            ),
            Err(tx_mismatch.clone())
        );
        assert_eq!(
            f.verify_anchor_with(f.txs[0].id, &sibling, &Geometry::MAINNET),
            Err(tx_mismatch)
        );

        let pub_f = Fixture::build(32, &[1, 1], DataLedger::Publish, &Geometry::MAINNET);
        pub_f
            .verify_with(
                pub_f.receipt.tx_id,
                DataLedger::Publish,
                &pub_f.receipt,
                PREV_CHUNKS,
                &Geometry::MAINNET,
            )
            .expect("Publish receipt is valid for Publish");
        assert_eq!(
            pub_f.verify_with(
                pub_f.receipt.tx_id,
                DataLedger::Submit,
                &pub_f.receipt,
                PREV_CHUNKS,
                &Geometry::MAINNET
            ),
            Err(TxReceiptError::LedgerIdMismatch {
                receipt: u32::from(DataLedger::Publish),
                anchor: u32::from(DataLedger::Submit),
            })
        );

        let mut wrong_block = f.anchor();
        wrong_block.block_hash = H256::repeat_byte(9);
        assert_eq!(
            verify_anchor(&f.receipt, &wrong_block),
            Err(TxReceiptError::BlockHashMismatch)
        );

        let mut wrong_ledger = f.anchor();
        wrong_ledger.ledger_id = u32::from(DataLedger::Publish);
        assert_eq!(
            verify_anchor(&f.receipt, &wrong_ledger),
            Err(TxReceiptError::LedgerIdMismatch {
                receipt: u32::from(DataLedger::Submit),
                anchor: u32::from(DataLedger::Publish),
            })
        );

        let mut wrong_root = f.anchor();
        wrong_root.tx_root = H256::repeat_byte(9);
        assert_eq!(
            verify_anchor(&f.receipt, &wrong_root),
            Err(TxReceiptError::TransactionPath(NotedVerifyError::Noted(
                NotedError::RootMismatch
            )))
        );
    }

    #[test]
    fn trusted_totals_underflow_last_leaf_and_range_bounds() {
        let f = Fixture::default_two();
        let last = f.receipt_at(1);

        // Underflow when previous_total_chunks > total_chunks.
        let underflow = TxReceiptError::TotalChunksUnderflow {
            total_chunks: 19,
            previous_total_chunks: u64::MAX,
        };
        assert_eq!(
            verify_tx_receipt(
                f.receipt.tx_id,
                DataLedger::Submit,
                &f.receipt,
                &f.header,
                u64::MAX,
                &Geometry::MAINNET,
            ),
            Err(underflow.clone())
        );
        let mut a = f.anchor();
        a.previous_total_chunks = u64::MAX;
        assert_eq!(verify_anchor(&f.receipt, &a), Err(underflow));

        // Last leaf must end at trusted block total (total_chunks +1 or previous -1).
        let mismatch = TxReceiptError::LastLeafTotalMismatch {
            expected: 3,
            actual: 2,
        };
        let mut hdr = f.header.clone();
        hdr.data_ledgers[0].total_chunks += 1;
        f.resign(&mut hdr);
        let mut r = last.clone();
        r.block_hash = hdr.block_hash();
        assert_eq!(verify_hdr(&r, &hdr), Err(mismatch.clone()));
        assert_eq!(
            verify_tx_receipt(
                last.tx_id,
                DataLedger::Submit,
                &last,
                &f.header,
                PREV_CHUNKS - 1,
                &Geometry::MAINNET,
            ),
            Err(mismatch.clone())
        );
        let mut a = f.anchor();
        a.total_chunks += 1;
        assert_eq!(verify_anchor(&last, &a), Err(mismatch.clone()));
        let mut a = f.anchor();
        a.previous_total_chunks -= 1;
        assert_eq!(verify_anchor(&last, &a), Err(mismatch));

        // Proved range must fit the trusted block total.
        let past = TxReceiptError::PastLedgerTotal { total: 0, end: 1 };
        let mut hdr = f.header.clone();
        hdr.data_ledgers[0].total_chunks = f.prev_chunks;
        f.resign(&mut hdr);
        let mut r = f.receipt.clone();
        r.block_hash = hdr.block_hash();
        assert_eq!(verify_hdr(&r, &hdr), Err(past.clone()));
        let mut a = f.anchor();
        a.total_chunks = f.prev_chunks;
        assert_eq!(verify_anchor(&f.receipt, &a), Err(past));
    }

    #[test]
    fn leaf_hints_and_count_binding() {
        // 3-leaf and 4-leaf trees share proof length, so root must bind leaf_count.
        let f3 = Fixture::build(32, &[1, 1, 1], DataLedger::Submit, &Geometry::MAINNET);
        let f4 = Fixture::build(32, &[1, 1, 1, 1], DataLedger::Submit, &Geometry::MAINNET);
        assert_eq!(f3.receipt.tx_path.0.len(), f4.receipt.tx_path.0.len());
        let mut r = f3.receipt.clone();
        r.leaf_count += 1;
        assert_eq!(
            verify_anchor(&r, &f3.anchor()),
            Err(TxReceiptError::TransactionPath(NotedVerifyError::Noted(
                NotedError::RootMismatch
            )))
        );

        let f = Fixture::default_two();
        // Same data_root & data_size, different tx_id: opening sibling leaf fails EntryMismatch.
        assert_eq!(f.txs[0].data_root, f.txs[1].data_root);
        assert_eq!(f.txs[0].data_size, f.txs[1].data_size);
        assert_ne!(f.txs[0].id, f.txs[1].id);
        let mut swapped = f.receipt.clone();
        swapped.leaf_index = 1;
        swapped.tx_path = Base64(f.paths[1].clone());
        assert_entry_mismatch(verify_anchor(&swapped, &f.anchor()));

        // Anchor rejects leaf_index >= leaf_count (including leaf_count == 0).
        let mut oob = f.receipt.clone();
        oob.leaf_index = oob.leaf_count;
        assert_eq!(
            verify_anchor(&oob, &f.anchor()),
            Err(TxReceiptError::InvalidLeafHints {
                leaf_index: 2,
                leaf_count: 2,
            })
        );
        oob.leaf_index = u32::MAX;
        oob.leaf_count = 0;
        let mut zero_root = f.anchor();
        zero_root.tx_root = H256::zero();
        assert_eq!(
            verify_anchor(&oob, &zero_root),
            Err(TxReceiptError::InvalidLeafHints {
                leaf_index: u32::MAX,
                leaf_count: 0,
            })
        );

        // Header path rejects mismatched leaf_index or leaf_count hints.
        for (idx, cnt) in [(1, 2), (0, 1)] {
            let mut r = f.receipt.clone();
            r.leaf_index = idx;
            r.leaf_count = cnt;
            assert_eq!(
                verify_hdr(&r, &f.header),
                Err(TxReceiptError::LeafHintsMismatch {
                    receipt_leaf_index: idx,
                    receipt_leaf_count: cnt,
                    trusted_leaf_index: 0,
                    trusted_leaf_count: 2,
                })
            );
        }
    }

    #[test]
    fn header_versions_poa_chunk_and_signatures() {
        let mut f = Fixture::default_two();

        // Wrong signed header vs tampered unsigned header.
        let mut wrong = f.header.clone();
        wrong.height += 1;
        f.resign(&mut wrong);
        assert_eq!(
            verify_hdr(&f.receipt, &wrong),
            Err(TxReceiptError::BlockHashMismatch)
        );
        let mut bad_sig = f.header.clone();
        bad_sig.height += 1;
        assert_eq!(
            verify_hdr(&f.receipt, &bad_sig),
            Err(TxReceiptError::InvalidBlockSignature)
        );

        // V1 header requires its signed PoA chunk.
        let mut v1_no_poa = f.header.clone();
        v1_no_poa.poa.chunk = None;
        assert_eq!(
            verify_hdr(&f.receipt, &v1_no_poa),
            Err(TxReceiptError::InvalidBlockSignature)
        );

        // V2 header verifies with poa.chunk = None.
        let IrysBlockHeader::V1(inner) = f.header.clone() else {
            unreachable!("the receipt fixture changed");
        };
        let mut v2 = IrysBlockHeader::V2(inner);
        f.resign(&mut v2);
        f.receipt.block_hash = v2.block_hash();
        v2.poa.chunk = None;
        assert_eq!(
            verify_hdr(&f.receipt, &v2).unwrap().block_hash(),
            f.receipt.block_hash
        );
    }

    #[rstest]
    #[case::data_root(|r: &mut TxReceipt| r.data_root = DataRoot(H256::repeat_byte(9)))]
    #[case::data_size(|r: &mut TxReceipt| r.data_size += 1)]
    #[case::zero_data_size(|r: &mut TxReceipt| r.data_size = 0)]
    #[case::prefix_size(|r: &mut TxReceipt| r.prefix_size += 1)]
    #[case::metadata_format(|r: &mut TxReceipt| r.metadata_format += 1)]
    fn tampered_leaf_fields_fail_entry_mismatch(#[case] mutate: fn(&mut TxReceipt)) {
        let f = Fixture::default_two();
        let mut changed = f.receipt.clone();
        mutate(&mut changed);
        assert_entry_mismatch(verify_hdr(&changed, &f.header));
        assert_entry_mismatch(verify_anchor(&changed, &f.anchor()));
    }

    #[test]
    fn tampered_tx_id_ledger_id_path_and_empty_ledger_fail() {
        let f = Fixture::default_two();

        let mut bad_tx = f.receipt.clone();
        bad_tx.tx_id = H256::repeat_byte(9);
        assert_eq!(
            verify_hdr(&bad_tx, &f.header),
            Err(TxReceiptError::TransactionNotFound {
                ledger_id: u32::from(DataLedger::Submit),
                tx_id: H256::repeat_byte(9),
            })
        );
        assert_entry_mismatch(verify_anchor(&bad_tx, &f.anchor()));

        let mut bad_ledger = f.receipt.clone();
        bad_ledger.ledger_id = u32::from(DataLedger::Publish);
        assert_eq!(
            verify_hdr(&bad_ledger, &f.header),
            Err(TxReceiptError::LedgerNotFound {
                ledger_id: u32::from(DataLedger::Publish),
            })
        );
        assert_eq!(
            verify_anchor(&bad_ledger, &f.anchor()),
            Err(TxReceiptError::LedgerIdMismatch {
                receipt: u32::from(DataLedger::Publish),
                anchor: u32::from(DataLedger::Submit),
            })
        );

        // Another tx's path fails pivot check.
        let mut other_path = f.receipt.clone();
        other_path.tx_path = Base64(f.paths[1].clone());
        assert!(matches!(
            verify_hdr(&other_path, &f.header),
            Err(TxReceiptError::TransactionPath(NotedVerifyError::Noted(
                NotedError::InvalidLeftPivot
            )))
        ));

        // Empty and truncated paths fail InvalidProofLength; bit flip fails verification.
        for path in [
            Vec::new(),
            f.receipt.tx_path.0[..f.receipt.tx_path.0.len() - 1].to_vec(),
        ] {
            let mut r = f.receipt.clone();
            r.tx_path = Base64(path);
            assert!(matches!(
                verify_hdr(&r, &f.header),
                Err(TxReceiptError::TransactionPath(NotedVerifyError::Noted(
                    NotedError::InvalidProofLength { .. }
                )))
            ));
        }
        let mut corrupt = f.receipt.clone();
        *corrupt.tx_path.0.last_mut().unwrap() ^= 1;
        assert!(verify_hdr(&corrupt, &f.header).is_err());

        // Empty ledger in resigned header rejects receipt.
        let mut empty_hdr = f.header.clone();
        empty_hdr.data_ledgers[0].tx_ids.0.clear();
        f.resign(&mut empty_hdr);
        let mut missing = f.receipt.clone();
        missing.block_hash = empty_hdr.block_hash();
        missing.leaf_count = 0;
        assert!(matches!(
            verify_hdr(&missing, &empty_hdr),
            Err(TxReceiptError::TransactionNotFound { .. })
        ));
    }

    #[test]
    fn receipt_json_encoding_bounds_and_status_independence() {
        let f = Fixture::default_two();
        let mut json = serde_json::to_value(&f.receipt).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 11);
        assert_eq!(json["status"], "pending");
        // RPC: blockHash and dataRoot are base58. txPath is unpadded base64url.
        assert_eq!(
            json["blockHash"],
            f.receipt.block_hash.as_bytes().to_base58()
        );
        assert_eq!(
            json["dataRoot"],
            f.receipt.data_root.0.as_bytes().to_base58()
        );
        assert_eq!(
            json["txPath"],
            base64_url::encode(f.receipt.tx_path.0.as_slice())
        );
        assert!(json["leafIndex"].is_number() && json["leafIndex"] == 0);
        assert!(json["leafCount"].is_number() && json["leafCount"] == 2);
        assert_eq!(json["dataSize"], f.receipt.data_size.to_string());
        assert_eq!(json["prefixSize"], "32");

        // Rejects leaf values above u32.
        json["leafCount"] = serde_json::json!(u64::from(u32::MAX) + 1);
        assert!(serde_json::from_value::<TxReceipt>(json).is_err());

        // Verifiers ignore receipt.status (Final vs Pending produce identical VerifiedTxReceipt).
        let mut final_r = f.receipt.clone();
        final_r.status = TxReceiptStatus::Final;
        assert_eq!(serde_json::to_value(&final_r).unwrap()["status"], "final");
        assert_ne!(f.receipt.status, final_r.status);
        assert_eq!(
            verify_hdr(&f.receipt, &f.header).unwrap(),
            verify_hdr(&final_r, &f.header).unwrap()
        );
        let anchor = f.anchor();
        assert_eq!(
            verify_anchor(&f.receipt, &anchor).unwrap(),
            verify_anchor(&final_r, &anchor).unwrap()
        );
    }
}
