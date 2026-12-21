//! Transaction inclusion receipts.
//!
//! A receipt binds one data transaction to one block data ledger. Verification
//! uses a signed block header, values from a block index that the caller
//! trusts, or a version 2 header opening, plus the consensus geometry of that
//! chain. The geometry must come from trusted config. It must not come from
//! the receipt or from the node that served the receipt. The verifier does not
//! need the PoA chunk data after it authenticates a header. A version 1 header
//! must contain its signed PoA chunk. A version 2 header can have
//! `poa.chunk = None`.

use crate::header_commitment::{HeaderCommitment, block_hash_from_parts, data_ledger_hash};
use crate::{
    Base64, DataLedger, DataRoot, H256, IrysBlockHeader, string_u64, verify_tx_root_proof,
};
use alloy_primitives::ChainId;
use irys_data_tree::{
    Geometry, NotedProof, NotedRoot, NotedVerifyError, TxRootDomain, TxRootEntry,
};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use strum::VariantArray as _;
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

/// Values that open one data ledger inside a version 2 block hash.
///
/// The caller supplies a block hash and a geometry that it trusts. The opening
/// does not carry a signature, a full header, or a previous total.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiptHeaderOpening {
    /// Index of the opened ledger in the header `Vec`, not the ledger id.
    pub ledger_position: u32,
    pub total_chunks: u64,
    pub tx_root: H256,
    /// `tagged("irys/l1/header/v2/data-ledger-detail", ...)`.
    pub ledger_detail_hash: H256,
    /// The other data-ledger hashes, in header order, with the opened ledger removed.
    pub other_data_ledger_hashes: Vec<H256>,
    pub chain: H256,
    pub detail: H256,
    pub system_ledgers: H256,
}

impl ReceiptHeaderOpening {
    /// Open one data ledger of a version 2 header.
    ///
    /// `chain_id` comes from the consensus config. The header has no such
    /// field. The opening records that ledger's position in the header list.
    pub fn from_header(
        header: &IrysBlockHeader,
        ledger: DataLedger,
        chain_id: ChainId,
    ) -> Result<Self, TxReceiptError> {
        let IrysBlockHeader::V2(inner) = header else {
            return Err(TxReceiptError::Version2HeaderRequired);
        };
        let limit = DataLedger::VARIANTS.len();
        if inner.data_ledgers.len() > limit {
            return Err(TxReceiptError::DataLedgerCountExceeded {
                count: inner.data_ledgers.len(),
                limit,
            });
        }
        let ledger_id = u32::from(ledger);
        let position = inner
            .data_ledgers
            .iter()
            .position(|entry| entry.ledger_id == ledger_id)
            .ok_or(TxReceiptError::LedgerNotFound { ledger_id })?;
        let commitment = HeaderCommitment::new(inner, chain_id);
        let entry = &inner.data_ledgers[position];
        let ledger_detail_hash = commitment.data_ledger_detail_hashes[position];
        let mut other_data_ledger_hashes = commitment.data_ledger_hashes;
        other_data_ledger_hashes.remove(position);
        Ok(Self {
            ledger_position: u32::try_from(position).expect("a data ledger index fits in u32"),
            total_chunks: entry.total_chunks,
            tx_root: entry.tx_root,
            ledger_detail_hash,
            other_data_ledger_hashes,
            chain: commitment.chain,
            detail: commitment.detail,
            system_ledgers: commitment.system_ledgers,
        })
    }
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
    #[error("a receipt header opening requires a version 2 header")]
    Version2HeaderRequired,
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
    #[error("header opening has {count} data ledgers, above the limit of {limit}")]
    DataLedgerCountExceeded { count: usize, limit: usize },
    #[error("ledger position {position} is outside {ledger_count} data ledgers")]
    LedgerPositionOutOfRange { position: u32, ledger_count: usize },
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
/// 2 header can have `poa.chunk = None` because its block hash does not cover
/// the chunk. `trusted_previous_total_chunks` must come from the previous
/// block's ledger entry in a trusted chain index. A missing predecessor ledger
/// entry has cumulative total 0. `chain_id` and `geometry` come from the
/// consensus configuration of that chain.
pub fn verify_tx_receipt(
    expected_tx_id: H256,
    expected_ledger: DataLedger,
    receipt: &TxReceipt,
    block_header: &IrysBlockHeader,
    trusted_previous_total_chunks: u64,
    chain_id: ChainId,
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
    if !block_header.is_signature_valid(chain_id) {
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

/// Verify a receipt from a version 2 header opening.
///
/// `expected_tx_id` and `expected_ledger` are the transaction and ledger the
/// caller asked for. The function checks those two values before the block
/// hash. `trusted_block_hash` and `geometry` come from the caller. The function
/// then checks that the receipt names that block hash, rebuilds the block hash
/// from the opening, and opens the transaction path.
/// `trusted_previous_total_chunks` comes from the caller. A missing predecessor
/// ledger entry has cumulative total 0. The function does not check a signature.
/// The ledger count cannot exceed the number of data ledgers the protocol defines.
pub fn verify_tx_receipt_with_header_opening(
    expected_tx_id: H256,
    expected_ledger: DataLedger,
    receipt: &TxReceipt,
    opening: &ReceiptHeaderOpening,
    trusted_block_hash: H256,
    trusted_previous_total_chunks: u64,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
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
    if receipt.block_hash != trusted_block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    let limit = DataLedger::VARIANTS.len();
    if opening.other_data_ledger_hashes.len() >= limit {
        return Err(TxReceiptError::DataLedgerCountExceeded {
            count: opening.other_data_ledger_hashes.len().saturating_add(1),
            limit,
        });
    }
    let ledger_count = opening.other_data_ledger_hashes.len() + 1;
    let position = usize::try_from(opening.ledger_position).unwrap_or(usize::MAX);
    if position >= ledger_count {
        return Err(TxReceiptError::LedgerPositionOutOfRange {
            position: opening.ledger_position,
            ledger_count,
        });
    }
    let leaf = data_ledger_hash(
        receipt.ledger_id,
        &opening.tx_root,
        opening.total_chunks,
        &opening.ledger_detail_hash,
    );
    let mut hashes = Vec::with_capacity(ledger_count);
    hashes.extend_from_slice(&opening.other_data_ledger_hashes[..position]);
    hashes.push(leaf);
    hashes.extend_from_slice(&opening.other_data_ledger_hashes[position..]);
    let computed = block_hash_from_parts(
        &opening.chain,
        &opening.detail,
        &opening.system_ledgers,
        &hashes,
    );
    if computed != trusted_block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    verify_tx_receipt_with_trusted_values(
        receipt,
        &NotedRoot::<TxRootDomain>::from_header(opening.tx_root.0),
        receipt.leaf_index,
        receipt.leaf_count,
        trusted_previous_total_chunks,
        opening.total_chunks,
        geometry,
    )
}

fn verify_tx_receipt_with_trusted_values(
    receipt: &TxReceipt,
    tx_root: &NotedRoot<TxRootDomain>,
    leaf_index: u32,
    leaf_count: u32,
    previous: u64,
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
    // Open the path before the subtraction. A malformed path is reported
    // before a total that does not cover the previous cumulative total.
    let trusted_block_total =
        trusted_total_chunks
            .checked_sub(previous)
            .ok_or(TxReceiptError::TotalChunksUnderflow {
                total_chunks: trusted_total_chunks,
                previous_total_chunks: previous,
            })?;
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
    let ledger_chunk_offset = previous
        .checked_add(block_chunk_range.start)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    let ledger_chunk_end = previous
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
    use super::{TxReceiptError as E, *};
    use crate::{
        ConsensusConfig,
        DataLedger::{self, Publish, Submit},
        DataTransactionHeader, DataTransactionLedger, H256List, IngressProofsList, ToBase58 as _,
        VersionDiscriminant as _,
        ingress::IngressProof,
        irys::IrysSigner,
    };
    use irys_data_tree::{
        Geometry, NotedError as NE, NotedTree, NotedVerifyError as NVE, TxRootDomain,
    };
    use rstest::rstest;

    const GEO: Geometry = Geometry::MAINNET;
    const PREV: u64 = 17;

    fn chain_id() -> ChainId {
        ConsensusConfig::testing().chain_id
    }

    fn build_ledger(
        ledger: DataLedger,
        prefix: u64,
        widths: &[u64],
        geo: &Geometry,
        root_byte: u8,
        id_base: u8,
    ) -> (
        DataTransactionLedger,
        Vec<DataTransactionHeader>,
        Vec<Vec<u8>>,
    ) {
        let txs: Vec<_> = widths
            .iter()
            .copied()
            .enumerate()
            .map(|(i, w)| {
                let mut tx = DataTransactionHeader::default();
                tx.id = H256::repeat_byte(id_base + i as u8);
                tx.data_root = DataRoot(H256::repeat_byte(root_byte));
                tx.data_size = w.checked_mul(geo.chunk_size()).unwrap();
                tx.prefix_size = prefix;
                tx.metadata_format = 1;
                tx
            })
            .collect();
        let lid = u32::from(ledger);
        let (tx_root, proofs) =
            DataTransactionLedger::merklize_tx_root(lid, &txs, geo.chunk_size()).unwrap();
        let dtl = DataTransactionLedger {
            ledger_id: lid,
            tx_root,
            tx_ids: H256List(txs.iter().map(|t| t.id).collect()),
            total_chunks: PREV + widths.iter().sum::<u64>(),
            ..Default::default()
        };
        (dtl, txs, proofs.into_iter().map(|p| p.proof).collect())
    }

    fn make_receipt(
        block_hash: H256,
        ledger_id: u32,
        tx: &DataTransactionHeader,
        idx: usize,
        cnt: usize,
        path: &[u8],
    ) -> TxReceipt {
        TxReceipt {
            block_hash,
            ledger_id,
            tx_id: tx.id,
            leaf_index: idx as u32,
            leaf_count: cnt as u32,
            data_root: tx.data_root,
            data_size: tx.data_size,
            prefix_size: tx.prefix_size,
            metadata_format: tx.metadata_format,
            tx_path: Base64(path.to_vec()),
            status: TxReceiptStatus::Pending,
        }
    }

    struct Fixture {
        receipt: TxReceipt,
        header: IrysBlockHeader,
        signer: IrysSigner,
        txs: Vec<DataTransactionHeader>,
        paths: Vec<Vec<u8>>,
    }

    impl Fixture {
        fn build(prefix: u64, widths: &[u64], ledger: DataLedger, geo: &Geometry) -> Self {
            let (dtl, txs, paths) = build_ledger(ledger, prefix, widths, geo, 7, 1);
            let mut header = IrysBlockHeader::new_mock_header();
            header.data_ledgers = vec![dtl];
            let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
            signer.sign_block_header(&mut header).unwrap();
            let receipt = make_receipt(
                header.block_hash(),
                u32::from(ledger),
                &txs[0],
                0,
                txs.len(),
                &paths[0],
            );
            Self {
                receipt,
                header,
                signer,
                txs,
                paths,
            }
        }

        fn two() -> Self {
            Self::build(32, &[1, 1], Submit, &GEO)
        }

        fn v2() -> Self {
            let mut f = Self::build(32, &[1, 3, 2], Submit, &GEO);
            let IrysBlockHeader::V1(inner) = f.header.clone() else {
                unreachable!()
            };
            f.header = IrysBlockHeader::V2(inner);
            f.signer.sign_block_header(&mut f.header).unwrap();
            f.receipt.block_hash = f.header.block_hash();
            f
        }

        fn resigned(
            &self,
            mut r: TxReceipt,
            edit: impl FnOnce(&mut IrysBlockHeader),
        ) -> (IrysBlockHeader, TxReceipt) {
            let mut hdr = self.header.clone();
            edit(&mut hdr);
            self.signer.sign_block_header(&mut hdr).unwrap();
            r.block_hash = hdr.block_hash();
            (hdr, r)
        }

        fn anchor(&self) -> TxRootAnchor {
            let l = &self.header.data_ledgers[0];
            TxRootAnchor {
                block_hash: self.receipt.block_hash,
                ledger_id: self.receipt.ledger_id,
                tx_root: l.tx_root,
                total_chunks: l.total_chunks,
                previous_total_chunks: PREV,
            }
        }

        fn at(&self, i: usize) -> TxReceipt {
            make_receipt(
                self.receipt.block_hash,
                self.receipt.ledger_id,
                &self.txs[i],
                i,
                self.txs.len(),
                &self.paths[i],
            )
        }
    }

    fn v_hdr(r: &TxReceipt, h: &IrysBlockHeader) -> Result<VerifiedTxReceipt, E> {
        let l = DataLedger::try_from(r.ledger_id).unwrap();
        verify_tx_receipt(r.tx_id, l, r, h, PREV, chain_id(), &GEO)
    }

    fn v_anchor(r: &TxReceipt, a: &TxRootAnchor) -> Result<VerifiedTxReceipt, E> {
        verify_tx_receipt_against_anchor(r.tx_id, r, a, &GEO)
    }

    fn v_open(r: &TxReceipt, o: &ReceiptHeaderOpening, h: H256) -> Result<VerifiedTxReceipt, E> {
        let l = DataLedger::try_from(r.ledger_id).unwrap();
        verify_tx_receipt_with_header_opening(r.tx_id, l, r, o, h, PREV, &GEO)
    }

    fn open_at(header: &IrysBlockHeader, pos: usize) -> ReceiptHeaderOpening {
        let IrysBlockHeader::V2(inner) = header else {
            panic!("version 2 required")
        };
        let l = DataLedger::try_from(inner.data_ledgers[pos].ledger_id).unwrap();
        ReceiptHeaderOpening::from_header(header, l, chain_id()).unwrap()
    }

    fn with_r(r: &TxReceipt, f: impl FnOnce(&mut TxReceipt)) -> TxReceipt {
        let mut c = r.clone();
        f(&mut c);
        c
    }

    fn with_a(a: &TxRootAnchor, f: impl FnOnce(&mut TxRootAnchor)) -> TxRootAnchor {
        let mut c = *a;
        f(&mut c);
        c
    }

    fn assert_entry_mismatch(res: Result<VerifiedTxReceipt, E>) {
        assert!(
            matches!(res, Err(E::TransactionPath(NVE::EntryMismatch { .. }))),
            "{res:?}"
        );
    }

    /// One version 2 header with a transaction in every data ledger. The ledger
    /// position is the `Vec` index, which is not the ledger id.
    fn multi_ledger_header() -> (IrysBlockHeader, Vec<TxReceipt>) {
        let built: Vec<_> = DataLedger::ALL
            .into_iter()
            .enumerate()
            .map(|(i, l)| build_ledger(l, 32, &[1], &GEO, 0x30 + i as u8, i as u8 + 1))
            .collect();
        let IrysBlockHeader::V1(inner) = IrysBlockHeader::new_mock_header() else {
            unreachable!()
        };
        let mut header = IrysBlockHeader::V2(inner);
        header.data_ledgers = built.iter().map(|(l, _, _)| l.clone()).collect();
        IrysSigner::random_signer(&ConsensusConfig::testing())
            .sign_block_header(&mut header)
            .unwrap();
        let hash = header.block_hash();
        let receipts = built
            .iter()
            .map(|(l, txs, p)| make_receipt(hash, l.ledger_id, &txs[0], 0, 1, &p[0]))
            .collect();
        (header, receipts)
    }

    #[test]
    fn honest_receipts_and_max_offset_verify_by_both_paths() {
        let f = Fixture::build(32, &[1, 3, 2], Submit, &GEO);
        for (i, range) in [0..1, 1..4, 4..6].into_iter().enumerate() {
            let r = f.at(i);
            let hdr = v_hdr(&r, &f.header).unwrap();
            assert_eq!(hdr.block_chunk_range(), range);
            assert_eq!(
                (hdr.ledger_chunk_offset(), hdr.metadata_format()),
                (PREV + range.start, 1)
            );
            assert_eq!(v_anchor(&r, &f.anchor()).unwrap(), hdr);
        }

        // One chunk at the last u64 offset fits without overflowing.
        let one = Geometry::new(1, 1).expect("one-byte chunks");
        let f = Fixture::build(0, &[1], Submit, &one);
        let (hdr, r) = f.resigned(f.receipt.clone(), |h| {
            h.data_ledgers[0].total_chunks = u64::MAX
        });
        let v =
            verify_tx_receipt(r.tx_id, Submit, &r, &hdr, u64::MAX - 1, chain_id(), &one).unwrap();
        assert_eq!(
            (v.ledger_chunk_offset(), v.block_chunk_range()),
            (u64::MAX - 1, 0..1)
        );
    }

    #[test]
    fn receipt_binds_caller_geometry_and_chunk_size() {
        // Testing chunks verified under Testing pass; Mainnet's larger chunk changes width to 1.
        for (prefix, w) in [(0_u64, 3_u64), (32, 2)] {
            let f = Fixture::build(prefix, &[w], Submit, &Geometry::TESTING);
            let (tx, r, h, a, cid) = (
                f.receipt.tx_id,
                &f.receipt,
                &f.header,
                f.anchor(),
                chain_id(),
            );
            let hdr = verify_tx_receipt(tx, Submit, r, h, PREV, cid, &Geometry::TESTING).unwrap();
            assert_eq!(
                (hdr.block_chunk_range(), hdr.ledger_chunk_offset()),
                (0..w, PREV)
            );
            assert_eq!(
                verify_tx_receipt_against_anchor(tx, r, &a, &Geometry::TESTING).unwrap(),
                hdr
            );
            for res in [
                verify_tx_receipt(tx, Submit, r, h, PREV, cid, &GEO),
                verify_tx_receipt_against_anchor(tx, r, &a, &GEO),
            ] {
                assert!(
                    matches!(res, Err(E::TransactionPath(NVE::RangeWidthMismatch { expected: 1, actual, actual_start: 0, actual_end })) if actual == w && actual_end == w),
                    "{res:?}"
                );
            }
        }

        // Root built with half-sized chunks fails RangeWidthMismatch under Mainnet.
        let f = Fixture::two();
        let half = GEO.chunk_size() / 2;
        let entries: Vec<_> = f
            .txs
            .iter()
            .map(|t| DataTransactionLedger::tx_root_entry(f.receipt.ledger_id, t, half))
            .collect();
        let tree = NotedTree::<TxRootDomain>::from_entries(&entries).unwrap();
        let (hdr, mut r) = f.resigned(f.receipt.clone(), |h| {
            h.data_ledgers[0].tx_root = H256(*tree.root().as_bytes())
        });
        r.tx_path = Base64(tree.proof(0).unwrap().into_bytes());
        let expected = |res| {
            matches!(
                res,
                Err(E::TransactionPath(NVE::RangeWidthMismatch {
                    expected: 1,
                    actual: 2,
                    ..
                }))
            )
        };
        assert!(expected(v_hdr(&r, &hdr)));
    }

    #[test]
    fn caller_identity_and_anchor_checks() {
        let f = Fixture::two();
        let sib = f.at(1);
        let tx_err = E::TxIdMismatch {
            expected: f.txs[0].id,
            actual: f.txs[1].id,
        };
        let res = verify_tx_receipt(f.txs[0].id, Submit, &sib, &f.header, PREV, chain_id(), &GEO);
        assert_eq!(res, Err(tx_err.clone()));
        assert_eq!(
            verify_tx_receipt_against_anchor(f.txs[0].id, &sib, &f.anchor(), &GEO),
            Err(tx_err)
        );

        let pf = Fixture::build(32, &[1, 1], Publish, &GEO);
        v_hdr(&pf.receipt, &pf.header).unwrap();
        let res = verify_tx_receipt(
            pf.receipt.tx_id,
            Submit,
            &pf.receipt,
            &pf.header,
            PREV,
            chain_id(),
            &GEO,
        );
        assert_eq!(
            res,
            Err(E::LedgerIdMismatch {
                receipt: u32::from(Publish),
                anchor: u32::from(Submit)
            })
        );

        let a = f.anchor();
        let cases: &[(fn(&mut TxRootAnchor), E)] = &[
            (
                |a| a.block_hash = H256::repeat_byte(9),
                E::BlockHashMismatch,
            ),
            (
                |a| a.ledger_id = u32::from(Publish),
                E::LedgerIdMismatch {
                    receipt: u32::from(Submit),
                    anchor: u32::from(Publish),
                },
            ),
            (
                |a| a.tx_root = H256::repeat_byte(9),
                E::TransactionPath(NVE::Noted(NE::RootMismatch)),
            ),
        ];
        for (edit, exp) in cases {
            assert_eq!(v_anchor(&f.receipt, &with_a(&a, edit)), Err(exp.clone()));
        }
    }

    #[test]
    fn trusted_totals_underflow_last_leaf_and_range_bounds() {
        let f = Fixture::two();
        let (last, a, cid) = (f.at(1), f.anchor(), chain_id());

        // Underflow when previous_total_chunks > total_chunks.
        let uf = E::TotalChunksUnderflow {
            total_chunks: 19,
            previous_total_chunks: u64::MAX,
        };
        let res = verify_tx_receipt(
            f.receipt.tx_id,
            Submit,
            &f.receipt,
            &f.header,
            u64::MAX,
            cid,
            &GEO,
        );
        assert_eq!(res, Err(uf.clone()));
        assert_eq!(
            v_anchor(
                &f.receipt,
                &with_a(&a, |a| a.previous_total_chunks = u64::MAX)
            ),
            Err(uf)
        );
        let sm = E::TotalChunksUnderflow {
            total_chunks: 1,
            previous_total_chunks: PREV,
        };
        assert_eq!(
            v_anchor(&f.receipt, &with_a(&a, |a| a.total_chunks = 1)),
            Err(sm)
        );

        // Last leaf must end at trusted block total (total_chunks + 1 or previous - 1).
        let mm = E::LastLeafTotalMismatch {
            expected: 3,
            actual: 2,
        };
        let (hdr, r) = f.resigned(last.clone(), |h| h.data_ledgers[0].total_chunks += 1);
        assert_eq!(v_hdr(&r, &hdr), Err(mm.clone()));
        let res = verify_tx_receipt(last.tx_id, Submit, &last, &f.header, PREV - 1, cid, &GEO);
        assert_eq!(res, Err(mm.clone()));
        assert_eq!(
            v_anchor(&last, &with_a(&a, |a| a.total_chunks += 1)),
            Err(mm.clone())
        );
        assert_eq!(
            v_anchor(&last, &with_a(&a, |a| a.previous_total_chunks -= 1)),
            Err(mm)
        );

        // Proved range must fit the trusted block total.
        let past = E::PastLedgerTotal { total: 0, end: 1 };
        let (hdr, r) = f.resigned(f.receipt.clone(), |h| h.data_ledgers[0].total_chunks = PREV);
        assert_eq!(v_hdr(&r, &hdr), Err(past.clone()));
        assert_eq!(
            v_anchor(&f.receipt, &with_a(&a, |a| a.total_chunks = PREV)),
            Err(past)
        );
    }

    #[test]
    fn leaf_hints_and_count_binding() {
        // 3-leaf and 4-leaf trees share proof length, so root must bind leaf_count.
        let f3 = Fixture::build(32, &[1, 1, 1], Submit, &GEO);
        let f4 = Fixture::build(32, &[1, 1, 1, 1], Submit, &GEO);
        assert_eq!(f3.receipt.tx_path.0.len(), f4.receipt.tx_path.0.len());
        let r_cnt = with_r(&f3.receipt, |r| r.leaf_count += 1);
        assert_eq!(
            v_anchor(&r_cnt, &f3.anchor()),
            Err(E::TransactionPath(NVE::Noted(NE::RootMismatch)))
        );

        let f = Fixture::two();
        // Same data_root & data_size, different tx_id: opening sibling leaf fails EntryMismatch.
        assert_eq!(
            (f.txs[0].data_root, f.txs[0].data_size),
            (f.txs[1].data_root, f.txs[1].data_size)
        );
        assert_ne!(f.txs[0].id, f.txs[1].id);
        let sw = with_r(&f.receipt, |r| {
            r.leaf_index = 1;
            r.tx_path = Base64(f.paths[1].clone());
        });
        assert_entry_mismatch(v_anchor(&sw, &f.anchor()));

        // Anchor rejects leaf_index >= leaf_count (including leaf_count == 0).
        let a = f.anchor();
        let oob = with_r(&f.receipt, |r| r.leaf_index = r.leaf_count);
        assert_eq!(
            v_anchor(&oob, &a),
            Err(E::InvalidLeafHints {
                leaf_index: 2,
                leaf_count: 2
            })
        );
        let zero_r = with_r(&f.receipt, |r| {
            r.leaf_index = u32::MAX;
            r.leaf_count = 0;
        });
        let zero_a = with_a(&a, |a| a.tx_root = H256::zero());
        assert_eq!(
            v_anchor(&zero_r, &zero_a),
            Err(E::InvalidLeafHints {
                leaf_index: u32::MAX,
                leaf_count: 0
            })
        );

        // Header path rejects mismatched leaf_index or leaf_count hints.
        for (idx, cnt) in [(1, 2), (0, 1)] {
            let r = with_r(&f.receipt, |r| {
                r.leaf_index = idx;
                r.leaf_count = cnt;
            });
            let err = E::LeafHintsMismatch {
                receipt_leaf_index: idx,
                receipt_leaf_count: cnt,
                trusted_leaf_index: 0,
                trusted_leaf_count: 2,
            };
            assert_eq!(v_hdr(&r, &f.header), Err(err));
        }
    }

    #[test]
    fn header_versions_poa_chunk_signatures_and_chain_id() {
        let mut f = Fixture::two();
        let (wrong, _) = f.resigned(f.receipt.clone(), |h| h.height += 1);
        assert_eq!(v_hdr(&f.receipt, &wrong), Err(E::BlockHashMismatch));

        // Tampered header and V1 missing PoA chunk both fail signature verification.
        for edit in [
            |h: &mut IrysBlockHeader| h.height += 1,
            |h: &mut IrysBlockHeader| h.poa.chunk = None,
        ] {
            let mut h = f.header.clone();
            edit(&mut h);
            assert_eq!(v_hdr(&f.receipt, &h), Err(E::InvalidBlockSignature));
        }

        // V2 header verifies with poa.chunk = None.
        let IrysBlockHeader::V1(inner) = f.header.clone() else {
            unreachable!()
        };
        let mut v2 = IrysBlockHeader::V2(inner);
        f.signer.sign_block_header(&mut v2).unwrap();
        f.receipt.block_hash = v2.block_hash();
        v2.poa.chunk = None;
        assert_eq!(
            v_hdr(&f.receipt, &v2).unwrap().block_hash(),
            f.receipt.block_hash
        );

        // Both signed header and opening bind to the caller-supplied chain id.
        let v2_f = Fixture::v2();
        let other = chain_id().saturating_add(1);
        let res = verify_tx_receipt(
            v2_f.receipt.tx_id,
            Submit,
            &v2_f.receipt,
            &v2_f.header,
            PREV,
            other,
            &GEO,
        );
        assert_eq!(res, Err(E::InvalidBlockSignature));
        let other_o = ReceiptHeaderOpening::from_header(&v2_f.header, Submit, other).unwrap();
        assert_eq!(
            v_open(&v2_f.receipt, &other_o, v2_f.receipt.block_hash),
            Err(E::BlockHashMismatch)
        );
    }

    #[test]
    fn header_opening_lifecycle_order_and_proof_group_hashing() {
        let v2 = Fixture::v2();
        let cid = chain_id();
        let opening = ReceiptHeaderOpening::from_header(&v2.header, Submit, cid).unwrap();
        let from_hdr = v_hdr(&v2.receipt, &v2.header).unwrap();
        assert_eq!(
            v_open(&v2.receipt, &opening, v2.receipt.block_hash).unwrap(),
            from_hdr
        );

        // Unsigned V2 header still opens to the same block hash and verifies.
        let mut unsigned = v2.header.clone();
        unsigned.signature = Default::default();
        assert!(!unsigned.is_signature_valid(cid));
        assert_eq!(unsigned.compute_block_hash(cid), v2.receipt.block_hash);
        let uo = open_at(&unsigned, 0);
        assert_eq!(
            v_open(&v2.receipt, &uo, v2.receipt.block_hash).unwrap(),
            from_hdr
        );

        // V1 header and missing ledger errors.
        let v1_h = Fixture::two().header;
        assert_eq!(
            ReceiptHeaderOpening::from_header(&v1_h, Publish, cid),
            Err(E::Version2HeaderRequired)
        );
        let miss = E::LedgerNotFound {
            ledger_id: u32::from(Publish),
        };
        assert_eq!(
            ReceiptHeaderOpening::from_header(&v2.header, Publish, cid),
            Err(miss)
        );

        // Requested tx_id and ledger are checked before the block hash.
        let wrong_tx = H256::repeat_byte(0x11);
        assert_ne!(wrong_tx, v2.receipt.tx_id);
        let chk = |tx, l, r: &TxReceipt| {
            verify_tx_receipt_with_header_opening(
                tx,
                l,
                r,
                &opening,
                v2.receipt.block_hash,
                PREV,
                &GEO,
            )
        };
        let other_b = with_r(&v2.receipt, |r| r.block_hash = H256::repeat_byte(9));
        for r in [&v2.receipt, &other_b] {
            assert_eq!(
                chk(wrong_tx, Submit, r),
                Err(E::TxIdMismatch {
                    expected: wrong_tx,
                    actual: r.tx_id
                })
            );
        }
        let l_err = E::LedgerIdMismatch {
            receipt: v2.receipt.ledger_id,
            anchor: Publish.get_id(),
        };
        assert_eq!(chk(v2.receipt.tx_id, Publish, &v2.receipt), Err(l_err));

        // Opening Publish hashes each proof group once; too many ledgers is rejected before hashing.
        let mut hdr = Fixture::v2().header;
        if let IrysBlockHeader::V2(inner) = &mut hdr {
            let mut pub_l = inner.data_ledgers[0].clone();
            pub_l.ledger_id = u32::from(Publish);
            pub_l.proofs = Some(IngressProofsList(vec![
                vec![
                    IngressProof::default().to_block_proof()
                ];
                2
            ]));
            inner.data_ledgers.insert(0, pub_l);
        }
        crate::reset_ingress_proof_group_hash_count();
        ReceiptHeaderOpening::from_header(&hdr, Publish, cid).unwrap();
        assert_eq!(
            crate::ingress_proof_group_hash_count(),
            2,
            "each proof group hashed once"
        );

        let limit = DataLedger::VARIANTS.len();
        if let IrysBlockHeader::V2(inner) = &mut hdr {
            while inner.data_ledgers.len() <= limit {
                let mut extra = inner.data_ledgers[0].clone();
                extra.ledger_id = 100 + inner.data_ledgers.len() as u32;
                extra.proofs = None;
                inner.data_ledgers.push(extra);
            }
        }
        let count = hdr.data_ledgers.len();
        crate::reset_ingress_proof_group_hash_count();
        let err = E::DataLedgerCountExceeded { count, limit };
        assert_eq!(
            ReceiptHeaderOpening::from_header(&hdr, Publish, cid),
            Err(err)
        );
        assert_eq!(
            crate::ingress_proof_group_hash_count(),
            0,
            "must not hash past limit"
        );
    }

    #[test]
    fn header_opening_multi_ledger_positions_forgeries_and_bounds() {
        let (header, receipts) = multi_ledger_header();
        assert!(
            receipts.len() > 1,
            "opening splice needs more than one data ledger"
        );
        for (pos, r) in receipts.iter().enumerate() {
            let got = v_open(r, &open_at(&header, pos), r.block_hash).unwrap();
            assert_eq!(got, v_hdr(r, &header).unwrap());
            assert_eq!((got.ledger_id, got.tx_id), (r.ledger_id, r.tx_id));
        }

        let r0 = &receipts[0];
        let trusted = r0.block_hash;
        let opening = open_at(&header, 0);
        let mut_o = |o: &ReceiptHeaderOpening, f: fn(&mut ReceiptHeaderOpening)| {
            let mut c = o.clone();
            f(&mut c);
            c
        };

        // Position, sibling order, and every commitment field are bound to the block hash.
        for f in [
            |o: &mut ReceiptHeaderOpening| o.ledger_position = 1,
            |o: &mut ReceiptHeaderOpening| o.other_data_ledger_hashes.swap(0, 1),
            |o: &mut ReceiptHeaderOpening| o.total_chunks = o.total_chunks.wrapping_add(1),
            |o: &mut ReceiptHeaderOpening| o.tx_root = H256::repeat_byte(9),
            |o: &mut ReceiptHeaderOpening| o.ledger_detail_hash = H256::repeat_byte(9),
            |o: &mut ReceiptHeaderOpening| o.chain = H256::repeat_byte(9),
            |o: &mut ReceiptHeaderOpening| o.detail = H256::repeat_byte(9),
            |o: &mut ReceiptHeaderOpening| o.system_ledgers = H256::repeat_byte(9),
        ] {
            assert_eq!(
                v_open(r0, &mut_o(&opening, f), trusted),
                Err(E::BlockHashMismatch)
            );
        }

        // Cross-ledger receipt, wrong receipt block hash, V1 block hash, and wrong geometry fail.
        let v1 = Fixture::two();
        assert_eq!(v1.header.version(), 1);
        let v1_h = v1.header.block_hash();
        for (r, hash) in [
            (receipts[1].clone(), trusted),
            (with_r(r0, |r| r.block_hash = H256::repeat_byte(9)), trusted),
            (with_r(r0, |r| r.block_hash = v1_h), v1_h),
        ] {
            assert_eq!(v_open(&r, &opening, hash), Err(E::BlockHashMismatch));
        }
        let l0 = DataLedger::try_from(r0.ledger_id).unwrap();
        assert!(
            verify_tx_receipt_with_header_opening(
                r0.tx_id,
                l0,
                r0,
                &opening,
                trusted,
                PREV,
                &Geometry::TESTING
            )
            .is_err()
        );

        // Ledger count and position bounds.
        let max_o = mut_o(&opening, |o| o.ledger_position = u32::MAX);
        let n = opening.other_data_ledger_hashes.len() + 1;
        assert_eq!(
            v_open(r0, &max_o, trusted),
            Err(E::LedgerPositionOutOfRange {
                position: u32::MAX,
                ledger_count: n
            })
        );

        let s = Fixture::v2();
        let limit = DataLedger::VARIANTS.len();
        let so = open_at(&s.header, 0);
        let mut too_many = so.clone();
        too_many.other_data_ledger_hashes = vec![H256::zero(); limit];
        assert_eq!(
            v_open(&s.receipt, &too_many, s.receipt.block_hash),
            Err(E::DataLedgerCountExceeded {
                count: limit + 1,
                limit
            })
        );
        let oob = mut_o(&so, |o| o.ledger_position = 1);
        assert_eq!(
            v_open(&s.receipt, &oob, s.receipt.block_hash),
            Err(E::LedgerPositionOutOfRange {
                position: 1,
                ledger_count: 1
            })
        );
    }

    #[rstest]
    #[case::data_root(|r: &mut TxReceipt| r.data_root = DataRoot(H256::repeat_byte(9)))]
    #[case::data_size(|r: &mut TxReceipt| r.data_size += 1)]
    #[case::zero_data_size(|r: &mut TxReceipt| r.data_size = 0)]
    #[case::prefix_size(|r: &mut TxReceipt| r.prefix_size += 1)]
    #[case::metadata_format(|r: &mut TxReceipt| r.metadata_format += 1)]
    fn tampered_leaf_fields_fail_entry_mismatch(#[case] mutate: fn(&mut TxReceipt)) {
        let f = Fixture::two();
        let changed = with_r(&f.receipt, mutate);
        assert_entry_mismatch(v_hdr(&changed, &f.header));
        assert_entry_mismatch(v_anchor(&changed, &f.anchor()));
    }

    #[test]
    fn tampered_tx_id_ledger_id_path_and_empty_ledger_fail() {
        let f = Fixture::two();
        let bad_tx = with_r(&f.receipt, |r| r.tx_id = H256::repeat_byte(9));
        let err = E::TransactionNotFound {
            ledger_id: u32::from(Submit),
            tx_id: H256::repeat_byte(9),
        };
        assert_eq!(v_hdr(&bad_tx, &f.header), Err(err));
        assert_entry_mismatch(v_anchor(&bad_tx, &f.anchor()));

        let bad_l = with_r(&f.receipt, |r| r.ledger_id = u32::from(Publish));
        assert_eq!(
            v_hdr(&bad_l, &f.header),
            Err(E::LedgerNotFound {
                ledger_id: u32::from(Publish)
            })
        );
        let l_err = E::LedgerIdMismatch {
            receipt: u32::from(Publish),
            anchor: u32::from(Submit),
        };
        assert_eq!(v_anchor(&bad_l, &f.anchor()), Err(l_err));

        // Another tx's path fails pivot check; empty/truncated paths fail InvalidProofLength; bit flip fails.
        let r_other = with_r(&f.receipt, |r| r.tx_path = Base64(f.paths[1].clone()));
        assert!(matches!(
            v_hdr(&r_other, &f.header),
            Err(E::TransactionPath(NVE::Noted(NE::InvalidLeftPivot)))
        ));
        let trunc = f.receipt.tx_path.0[..f.receipt.tx_path.0.len() - 1].to_vec();
        for path in [Vec::new(), trunc] {
            let r = with_r(&f.receipt, |r| r.tx_path = Base64(path));
            assert!(matches!(
                v_hdr(&r, &f.header),
                Err(E::TransactionPath(NVE::Noted(
                    NE::InvalidProofLength { .. }
                )))
            ));
        }
        let flip = with_r(&f.receipt, |r| *r.tx_path.0.last_mut().unwrap() ^= 1);
        assert!(v_hdr(&flip, &f.header).is_err());

        // Empty ledger in resigned header rejects receipt.
        let r0 = with_r(&f.receipt, |r| r.leaf_count = 0);
        let (empty_hdr, missing) = f.resigned(r0, |h| h.data_ledgers[0].tx_ids.0.clear());
        assert!(matches!(
            v_hdr(&missing, &empty_hdr),
            Err(E::TransactionNotFound { .. })
        ));
    }

    #[test]
    fn receipt_json_encoding_bounds_and_status_independence() {
        let f = Fixture::two();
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
        let final_r = with_r(&f.receipt, |r| r.status = TxReceiptStatus::Final);
        assert_eq!(serde_json::to_value(&final_r).unwrap()["status"], "final");
        assert_ne!(f.receipt.status, final_r.status);
        assert_eq!(
            v_hdr(&f.receipt, &f.header).unwrap(),
            v_hdr(&final_r, &f.header).unwrap()
        );
        let a = f.anchor();
        assert_eq!(
            v_anchor(&f.receipt, &a).unwrap(),
            v_anchor(&final_r, &a).unwrap()
        );
    }
}
