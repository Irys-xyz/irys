//! Transaction inclusion receipts.
//!
//! A receipt binds one data transaction to one block data ledger. Verification
//! uses a signed block header, values from a block index that the caller
//! trusts, or a version 2 block header proof, plus the consensus geometry of that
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
    Geometry, TxRoot, TxRootDomain, TxRootEntry, TxRootPath, TxRootVerifyError, VerifyError,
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

/// Immutable L1 inclusion proof for one data transaction in one block data ledger.
///
/// Separated from mutable serving-node metadata (`status`, optional `chunkRange`)
/// so verifiers and gateways can store and pass the immutable proof directly.
/// `ledger_id` is a raw `u32` committed inside `tx_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TxInclusionProof {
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
    /// Block header proof for a version 2 inclusion block. Absent for version 1
    /// blocks, and omitted from JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_proof: Option<BlockHeaderProof>,
}

/// Proof that one data transaction is in one block data ledger, together with
/// optional chunk-range proof and serving-node finality status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxReceipt {
    pub proof: TxInclusionProof,
    /// Chunk-range proof. Absent when the caller did not ask for chunks, and
    /// omitted from JSON when `None`.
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
}

/// Values that prove one data ledger inside a version 2 block hash.
///
/// The caller supplies a block hash and a geometry that it trusts. Opening the
/// Merkle sum tree `tx_path` against `tx_root` yields the block's total chunk
/// width directly, so the verifier derives
/// `previous_total_chunks = total_chunks - total_width` without a
/// caller-supplied previous total, a signature, or a full header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockHeaderProof {
    /// Index of the proved ledger in the header `Vec`, not the ledger id.
    pub ledger_position: u32,
    #[serde(with = "string_u64")]
    pub total_chunks: u64,
    pub tx_root: H256,
    /// `tagged("irys/l1/header/v2/data-ledger-detail", ...)`.
    pub ledger_detail_hash: H256,
    /// The other data-ledger hashes, in header order, with the proved ledger removed.
    pub other_data_ledger_hashes: Vec<H256>,
    pub chain: H256,
    pub detail: H256,
    pub system_ledgers: H256,
}

impl BlockHeaderProof {
    /// Build a block header proof for one data ledger of a version 2 header.
    ///
    /// `chain_id` comes from the consensus config. The header has no such
    /// field. The proof records that ledger's position in the header list.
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
        let entry = &inner.data_ledgers[position];
        let commitment = HeaderCommitment::new(inner, chain_id);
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
    #[error("a block header proof requires a version 2 header")]
    Version2HeaderRequired,
    #[error("block_chunks {block_chunks} exceeds total_chunks {total_chunks}")]
    BlockChunksExceedTotal {
        total_chunks: u64,
        block_chunks: u64,
    },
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
    TransactionPath(TxRootVerifyError),
    #[error("block header proof has {count} data ledgers, above the limit of {limit}")]
    DataLedgerCountExceeded { count: usize, limit: usize },
    #[error("ledger position {position} is outside {ledger_count} data ledgers")]
    LedgerPositionOutOfRange { position: u32, ledger_count: usize },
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
/// version 2 header can have `poa.chunk = None` because its block hash does not
/// cover the chunk. `chain_id` and `geometry` come from the consensus
/// configuration of that chain.
pub fn verify_tx_receipt(
    expected_tx_id: H256,
    expected_ledger: DataLedger,
    proof: &TxInclusionProof,
    block_header: &IrysBlockHeader,
    chain_id: ChainId,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    // The caller names the transaction and ledger it requested. A valid receipt
    // for another transaction in the same block must not verify.
    if proof.tx_id != expected_tx_id {
        return Err(TxReceiptError::TxIdMismatch {
            expected: expected_tx_id,
            actual: proof.tx_id,
        });
    }
    if proof.ledger_id != expected_ledger.get_id() {
        return Err(TxReceiptError::LedgerIdMismatch {
            receipt: proof.ledger_id,
            anchor: expected_ledger.get_id(),
        });
    }
    // 1. Authenticate the supplied header before any receipt field is trusted.
    if !block_header.is_signature_valid(chain_id) {
        return Err(TxReceiptError::InvalidBlockSignature);
    }
    if proof.block_hash != block_header.block_hash() {
        return Err(TxReceiptError::BlockHashMismatch);
    }

    // 2. The signed transaction list supplies the proof position and count.
    let ledger = block_header
        .data_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == proof.ledger_id)
        .ok_or(TxReceiptError::LedgerNotFound {
            ledger_id: proof.ledger_id,
        })?;
    let leaf_index = ledger
        .tx_ids
        .iter()
        .position(|tx_id| *tx_id == proof.tx_id)
        .ok_or(TxReceiptError::TransactionNotFound {
            ledger_id: proof.ledger_id,
            tx_id: proof.tx_id,
        })?;
    let leaf_count =
        u32::try_from(ledger.tx_ids.len()).map_err(|_| TxReceiptError::LeafCountTooLarge {
            leaf_count: u64::try_from(ledger.tx_ids.len()).unwrap_or(u64::MAX),
        })?;
    let leaf_index = u32::try_from(leaf_index).expect("a valid index fits its u32 leaf count");
    if proof.leaf_index != leaf_index || proof.leaf_count != leaf_count {
        return Err(TxReceiptError::LeafHintsMismatch {
            receipt_leaf_index: proof.leaf_index,
            receipt_leaf_count: proof.leaf_count,
            trusted_leaf_index: leaf_index,
            trusted_leaf_count: leaf_count,
        });
    }

    verify_tx_receipt_with_trusted_values(
        proof,
        &TxRoot::<TxRootDomain>::from_header(ledger.tx_root.0),
        leaf_index,
        leaf_count,
        ledger.total_chunks,
        geometry,
    )
}

/// Verify a transaction inclusion proof against a trusted block-index anchor.
///
/// `expected_tx_id` is the transaction the caller asked for. The anchor fixes
/// the ledger. `geometry` is the consensus geometry of the chain the caller
/// trusts. It must not come from the receipt or from the node that served the
/// receipt. This function does not check `chunk_range`. Use
/// [`verify_chunk_range_proof`] for that. This function does no I/O. Every
/// anchor field must come from a block index that the caller trusts, for
/// example the caller's own synced node. No anchor field may come from the
/// receipt.
pub fn verify_tx_receipt_against_anchor(
    expected_tx_id: H256,
    proof: &TxInclusionProof,
    anchor: &TxRootAnchor,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    if proof.tx_id != expected_tx_id {
        return Err(TxReceiptError::TxIdMismatch {
            expected: expected_tx_id,
            actual: proof.tx_id,
        });
    }
    if proof.block_hash != anchor.block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    if proof.ledger_id != anchor.ledger_id {
        return Err(TxReceiptError::LedgerIdMismatch {
            receipt: proof.ledger_id,
            anchor: anchor.ledger_id,
        });
    }

    verify_tx_receipt_with_trusted_values(
        proof,
        &TxRoot::<TxRootDomain>::from_anchor(anchor.tx_root.0),
        proof.leaf_index,
        proof.leaf_count,
        anchor.total_chunks,
        geometry,
    )
}

/// Verify an inclusion proof from a version 2 block header proof.
///
/// `expected_tx_id` and `expected_ledger` are the transaction and ledger the
/// caller asked for. The function checks those two values before the block
/// hash. `trusted_block_hash` and `geometry` are the only trusted inputs from
/// the caller. The function checks that the proof names that block hash,
/// rebuilds the block hash from `header_proof`, opens the Merkle sum tree
/// `tx_path` (which yields `(block_chunk_range, total_width)` directly), and
/// derives `previous_total_chunks = total_chunks - total_width`. The function
/// does not check a signature and does not check `chunk_range` (use
/// [`verify_chunk_range_proof`] for that). The ledger count cannot exceed the
/// number of data ledgers the protocol defines.
pub fn verify_tx_receipt_with_header_proof(
    expected_tx_id: H256,
    expected_ledger: DataLedger,
    proof: &TxInclusionProof,
    header_proof: &BlockHeaderProof,
    trusted_block_hash: H256,
    geometry: &Geometry,
) -> Result<VerifiedTxReceipt, TxReceiptError> {
    if proof.tx_id != expected_tx_id {
        return Err(TxReceiptError::TxIdMismatch {
            expected: expected_tx_id,
            actual: proof.tx_id,
        });
    }
    if proof.ledger_id != expected_ledger.get_id() {
        return Err(TxReceiptError::LedgerIdMismatch {
            receipt: proof.ledger_id,
            anchor: expected_ledger.get_id(),
        });
    }
    if proof.block_hash != trusted_block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    let limit = DataLedger::VARIANTS.len();
    if header_proof.other_data_ledger_hashes.len() >= limit {
        return Err(TxReceiptError::DataLedgerCountExceeded {
            count: header_proof
                .other_data_ledger_hashes
                .len()
                .saturating_add(1),
            limit,
        });
    }
    let ledger_count = header_proof.other_data_ledger_hashes.len() + 1;
    let position = usize::try_from(header_proof.ledger_position).unwrap_or(usize::MAX);
    if position >= ledger_count {
        return Err(TxReceiptError::LedgerPositionOutOfRange {
            position: header_proof.ledger_position,
            ledger_count,
        });
    }
    let leaf = data_ledger_hash(
        proof.ledger_id,
        &header_proof.tx_root,
        header_proof.total_chunks,
        &header_proof.ledger_detail_hash,
    );
    let mut hashes = Vec::with_capacity(ledger_count);
    hashes.extend_from_slice(&header_proof.other_data_ledger_hashes[..position]);
    hashes.push(leaf);
    hashes.extend_from_slice(&header_proof.other_data_ledger_hashes[position..]);
    let computed = block_hash_from_parts(
        &header_proof.chain,
        &header_proof.detail,
        &header_proof.system_ledgers,
        &hashes,
    );
    if computed != trusted_block_hash {
        return Err(TxReceiptError::BlockHashMismatch);
    }
    verify_tx_receipt_with_trusted_values(
        proof,
        &TxRoot::<TxRootDomain>::from_header(header_proof.tx_root.0),
        proof.leaf_index,
        proof.leaf_count,
        header_proof.total_chunks,
        geometry,
    )
}

/// Open the chunk roots in `proof` for `[chunk_start, chunk_end)`.
///
/// This function does no I/O. `verified` must come from [`verify_tx_receipt`],
/// [`verify_tx_receipt_against_anchor`], or
/// [`verify_tx_receipt_with_header_proof`]. Those functions do not check
/// `chunk_range`. The commitment is derived from this receipt's data root and
/// data size under `geometry`. The proof's `chunk_start` and `chunk_end` are
/// compared with the requested range. An empty or inverted range is rejected
/// before the proof is opened.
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
    proof: &TxInclusionProof,
    tx_root: &TxRoot<TxRootDomain>,
    leaf_index: u32,
    leaf_count: u32,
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
    // Open the leaf and bind every proof field, block width, and chunk position to `tx_root`.
    let tx_entry = TxRootEntry {
        ledger_id: proof.ledger_id,
        tx_id: proof.tx_id.0,
        data_root: proof.data_root.0.0,
        data_size: proof.data_size,
        prefix_size: proof.prefix_size,
        metadata_format: proof.metadata_format,
        chunk_size: geometry.chunk_size(),
    };
    let (block_chunk_range, block_chunks) = verify_tx_root_proof(
        tx_root,
        leaf_index,
        leaf_count,
        &TxRootPath::<TxRootDomain>::from_receipt(proof.tx_path.0.clone()),
        &tx_entry,
    )
    .map_err(TxReceiptError::TransactionPath)?;
    // Open the path before the subtraction. A malformed path is rejected by
    // `tx_root` before checking total_chunks.
    let previous = trusted_total_chunks.checked_sub(block_chunks).ok_or(
        TxReceiptError::BlockChunksExceedTotal {
            total_chunks: trusted_total_chunks,
            block_chunks,
        },
    )?;
    // `block_chunk_range.end <= block_chunks` is enforced by `verify_tx_root_proof`,
    // so `previous + block_chunk_range.end <= trusted_total_chunks`.
    let ledger_chunk_offset = previous
        .checked_add(block_chunk_range.start)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    let ledger_chunk_end = previous
        .checked_add(block_chunk_range.end)
        .ok_or(TxReceiptError::LedgerChunkOffsetOverflow)?;
    debug_assert!(ledger_chunk_end <= trusted_total_chunks);

    Ok(VerifiedTxReceipt {
        block_hash: proof.block_hash,
        ledger_id: proof.ledger_id,
        tx_id: proof.tx_id,
        data_root: proof.data_root,
        data_size: proof.data_size,
        prefix_size: proof.prefix_size,
        metadata_format: proof.metadata_format,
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
        Geometry, TxRootDomain, TxRootError as TxRootErr, TxRootTree, TxRootVerifyError as TRVE,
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
            proof: TxInclusionProof {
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
                header_proof: None,
            },
            chunk_range: None,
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
            f.receipt.proof.block_hash = f.header.block_hash();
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
            r.proof.block_hash = hdr.block_hash();
            (hdr, r)
        }

        fn anchor(&self) -> TxRootAnchor {
            let l = &self.header.data_ledgers[0];
            TxRootAnchor {
                block_hash: self.receipt.proof.block_hash,
                ledger_id: self.receipt.proof.ledger_id,
                tx_root: l.tx_root,
                total_chunks: l.total_chunks,
            }
        }

        fn at(&self, i: usize) -> TxReceipt {
            make_receipt(
                self.receipt.proof.block_hash,
                self.receipt.proof.ledger_id,
                &self.txs[i],
                i,
                self.txs.len(),
                &self.paths[i],
            )
        }
    }

    fn v_hdr(r: &TxReceipt, h: &IrysBlockHeader) -> Result<VerifiedTxReceipt, E> {
        let l = DataLedger::try_from(r.proof.ledger_id).unwrap();
        verify_tx_receipt(r.proof.tx_id, l, &r.proof, h, chain_id(), &GEO)
    }

    fn v_anchor(r: &TxReceipt, a: &TxRootAnchor) -> Result<VerifiedTxReceipt, E> {
        verify_tx_receipt_against_anchor(r.proof.tx_id, &r.proof, a, &GEO)
    }

    fn v_proof(r: &TxReceipt, p: &BlockHeaderProof, h: H256) -> Result<VerifiedTxReceipt, E> {
        let l = DataLedger::try_from(r.proof.ledger_id).unwrap();
        verify_tx_receipt_with_header_proof(r.proof.tx_id, l, &r.proof, p, h, &GEO)
    }

    fn proof_at(header: &IrysBlockHeader, pos: usize) -> BlockHeaderProof {
        let IrysBlockHeader::V2(inner) = header else {
            panic!("version 2 required")
        };
        let l = DataLedger::try_from(inner.data_ledgers[pos].ledger_id).unwrap();
        BlockHeaderProof::from_header(header, l, chain_id()).unwrap()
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

    fn assert_root_mismatch(res: Result<VerifiedTxReceipt, E>) {
        assert_eq!(
            res,
            Err(E::TransactionPath(TRVE::TxRoot(TxRootErr::RootMismatch))),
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
        let v = verify_tx_receipt(r.proof.tx_id, Submit, &r.proof, &hdr, chain_id(), &one).unwrap();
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
            let (tx, p, h, a, cid) = (
                f.receipt.proof.tx_id,
                &f.receipt.proof,
                &f.header,
                f.anchor(),
                chain_id(),
            );
            let hdr = verify_tx_receipt(tx, Submit, p, h, cid, &Geometry::TESTING).unwrap();
            assert_eq!(
                (hdr.block_chunk_range(), hdr.ledger_chunk_offset()),
                (0..w, PREV)
            );
            assert_eq!(
                verify_tx_receipt_against_anchor(tx, p, &a, &Geometry::TESTING).unwrap(),
                hdr
            );
            for res in [
                verify_tx_receipt(tx, Submit, p, h, cid, &GEO),
                verify_tx_receipt_against_anchor(tx, p, &a, &GEO),
            ] {
                assert_root_mismatch(res);
            }
        }

        // Root built with half-sized chunks fails RootMismatch under Mainnet.
        let f = Fixture::two();
        let half = GEO.chunk_size() / 2;
        let entries: Vec<_> = f
            .txs
            .iter()
            .map(|t| DataTransactionLedger::tx_root_entry(f.receipt.proof.ledger_id, t, half))
            .collect();
        let tree = TxRootTree::<TxRootDomain>::from_entries(&entries).unwrap();
        let (hdr, mut r) = f.resigned(f.receipt.clone(), |h| {
            h.data_ledgers[0].tx_root = H256(*tree.root().as_bytes())
        });
        r.proof.tx_path = Base64(tree.proof(0).unwrap().into_bytes());
        assert_root_mismatch(v_hdr(&r, &hdr));
    }

    #[test]
    fn caller_identity_and_anchor_checks() {
        let f = Fixture::two();
        let sib = f.at(1);
        let tx_err = E::TxIdMismatch {
            expected: f.txs[0].id,
            actual: f.txs[1].id,
        };
        let res = verify_tx_receipt(f.txs[0].id, Submit, &sib.proof, &f.header, chain_id(), &GEO);
        assert_eq!(res, Err(tx_err.clone()));
        assert_eq!(
            verify_tx_receipt_against_anchor(f.txs[0].id, &sib.proof, &f.anchor(), &GEO),
            Err(tx_err)
        );

        let pf = Fixture::build(32, &[1, 1], Publish, &GEO);
        v_hdr(&pf.receipt, &pf.header).unwrap();
        let res = verify_tx_receipt(
            pf.receipt.proof.tx_id,
            Submit,
            &pf.receipt.proof,
            &pf.header,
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
                E::TransactionPath(TRVE::TxRoot(TxRootErr::RootMismatch)),
            ),
        ];
        for (edit, exp) in cases {
            assert_eq!(v_anchor(&f.receipt, &with_a(&a, edit)), Err(exp.clone()));
        }
    }

    #[test]
    fn trusted_totals_underflow_is_rejected_across_all_three_verifiers() {
        let f = Fixture::v2();
        let cid = chain_id();
        let a = f.anchor();

        // Underflow when total_chunks < derived block_chunks is rejected across all three verifiers.
        let (uf_hdr, uf_r) = f.resigned(f.receipt.clone(), |h| {
            h.data_ledgers[0].total_chunks = 5;
        });
        let uf_hp = BlockHeaderProof::from_header(&uf_hdr, Submit, cid).unwrap();
        let uf_err = E::BlockChunksExceedTotal {
            total_chunks: 5,
            block_chunks: 6,
        };
        assert_eq!(v_hdr(&uf_r, &uf_hdr), Err(uf_err.clone()));
        assert_eq!(
            v_anchor(&f.receipt, &with_a(&a, |a| a.total_chunks = 5)),
            Err(uf_err.clone())
        );
        assert_eq!(v_proof(&uf_r, &uf_hp, uf_r.proof.block_hash), Err(uf_err));
    }

    #[test]
    fn leaf_hints_and_count_binding() {
        // 3-leaf and 4-leaf trees share proof length, so root must bind leaf_count.
        let f3 = Fixture::build(32, &[2, 1, 1], Submit, &GEO);
        let f4 = Fixture::build(32, &[1, 1, 1, 1], Submit, &GEO);
        assert_eq!(
            f3.receipt.proof.tx_path.0.len(),
            f4.receipt.proof.tx_path.0.len()
        );
        let r_cnt = with_r(&f3.receipt, |r| r.proof.leaf_count += 1);
        assert_eq!(
            v_anchor(&r_cnt, &f3.anchor()),
            Err(E::TransactionPath(TRVE::TxRoot(TxRootErr::RootMismatch)))
        );

        let f = Fixture::two();
        // Same data_root & data_size, different tx_id: opening sibling leaf fails RootMismatch.
        assert_eq!(
            (f.txs[0].data_root, f.txs[0].data_size),
            (f.txs[1].data_root, f.txs[1].data_size)
        );
        assert_ne!(f.txs[0].id, f.txs[1].id);
        let sw = with_r(&f.receipt, |r| {
            r.proof.leaf_index = 1;
            r.proof.tx_path = Base64(f.paths[1].clone());
        });
        assert_root_mismatch(v_anchor(&sw, &f.anchor()));

        // Anchor rejects leaf_index >= leaf_count (including leaf_count == 0).
        let a = f.anchor();
        let oob = with_r(&f.receipt, |r| r.proof.leaf_index = r.proof.leaf_count);
        assert_eq!(
            v_anchor(&oob, &a),
            Err(E::InvalidLeafHints {
                leaf_index: 2,
                leaf_count: 2
            })
        );
        let zero_r = with_r(&f.receipt, |r| {
            r.proof.leaf_index = u32::MAX;
            r.proof.leaf_count = 0;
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
                r.proof.leaf_index = idx;
                r.proof.leaf_count = cnt;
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
        f.receipt.proof.block_hash = v2.block_hash();
        v2.poa.chunk = None;
        assert_eq!(
            v_hdr(&f.receipt, &v2).unwrap().block_hash(),
            f.receipt.proof.block_hash
        );

        // Both signed header and opening bind to the caller-supplied chain id.
        let v2_f = Fixture::v2();
        let other = chain_id().saturating_add(1);
        let res = verify_tx_receipt(
            v2_f.receipt.proof.tx_id,
            Submit,
            &v2_f.receipt.proof,
            &v2_f.header,
            other,
            &GEO,
        );
        assert_eq!(res, Err(E::InvalidBlockSignature));
        let other_p = BlockHeaderProof::from_header(&v2_f.header, Submit, other).unwrap();
        assert_eq!(
            v_proof(&v2_f.receipt, &other_p, v2_f.receipt.proof.block_hash),
            Err(E::BlockHashMismatch)
        );
    }

    #[test]
    fn header_proof_lifecycle_order_and_proof_group_hashing() {
        let v2 = Fixture::v2();
        let cid = chain_id();
        let header_proof = BlockHeaderProof::from_header(&v2.header, Submit, cid).unwrap();
        let from_hdr = v_hdr(&v2.receipt, &v2.header).unwrap();
        assert_eq!(
            v_proof(&v2.receipt, &header_proof, v2.receipt.proof.block_hash).unwrap(),
            from_hdr
        );

        // Unsigned V2 header still produces a proof for the same block hash and verifies.
        let mut unsigned = v2.header.clone();
        unsigned.signature = Default::default();
        assert!(!unsigned.is_signature_valid(cid));
        assert_eq!(
            unsigned.compute_block_hash(cid),
            v2.receipt.proof.block_hash
        );
        let up = proof_at(&unsigned, 0);
        assert_eq!(
            v_proof(&v2.receipt, &up, v2.receipt.proof.block_hash).unwrap(),
            from_hdr
        );

        // V1 header and missing ledger errors.
        let v1_h = Fixture::two().header;
        assert_eq!(
            BlockHeaderProof::from_header(&v1_h, Publish, cid),
            Err(E::Version2HeaderRequired)
        );
        let miss = E::LedgerNotFound {
            ledger_id: u32::from(Publish),
        };
        assert_eq!(
            BlockHeaderProof::from_header(&v2.header, Publish, cid),
            Err(miss)
        );

        // Requested tx_id and ledger are checked before the block hash.
        let wrong_tx = H256::repeat_byte(0x11);
        assert_ne!(wrong_tx, v2.receipt.proof.tx_id);
        let chk = |tx, l, r: &TxReceipt| {
            verify_tx_receipt_with_header_proof(
                tx,
                l,
                &r.proof,
                &header_proof,
                v2.receipt.proof.block_hash,
                &GEO,
            )
        };
        let other_b = with_r(&v2.receipt, |r| r.proof.block_hash = H256::repeat_byte(9));
        for r in [&v2.receipt, &other_b] {
            assert_eq!(
                chk(wrong_tx, Submit, r),
                Err(E::TxIdMismatch {
                    expected: wrong_tx,
                    actual: r.proof.tx_id
                })
            );
        }
        let l_err = E::LedgerIdMismatch {
            receipt: v2.receipt.proof.ledger_id,
            anchor: Publish.get_id(),
        };
        assert_eq!(
            chk(v2.receipt.proof.tx_id, Publish, &v2.receipt),
            Err(l_err)
        );

        // Building a Publish header proof hashes each proof group once; too many ledgers is rejected before hashing.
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
        BlockHeaderProof::from_header(&hdr, Publish, cid).unwrap();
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
        assert_eq!(BlockHeaderProof::from_header(&hdr, Publish, cid), Err(err));
        assert_eq!(
            crate::ingress_proof_group_hash_count(),
            0,
            "must not hash past limit"
        );
    }

    #[test]
    fn header_proof_multi_ledger_positions_forgeries_and_bounds() {
        let (header, receipts) = multi_ledger_header();
        assert!(
            receipts.len() > 1,
            "header proof splice needs more than one data ledger"
        );
        for (pos, r) in receipts.iter().enumerate() {
            let got = v_proof(r, &proof_at(&header, pos), r.proof.block_hash).unwrap();
            assert_eq!(got, v_hdr(r, &header).unwrap());
            assert_eq!(
                (got.ledger_id, got.tx_id),
                (r.proof.ledger_id, r.proof.tx_id)
            );
        }

        let r0 = &receipts[0];
        let trusted = r0.proof.block_hash;
        let header_proof = proof_at(&header, 0);
        let mut_p = |p: &BlockHeaderProof, f: fn(&mut BlockHeaderProof)| {
            let mut c = p.clone();
            f(&mut c);
            c
        };

        // Position, sibling order, and every commitment field are bound to the block hash.
        for f in [
            |p: &mut BlockHeaderProof| p.ledger_position = 1,
            |p: &mut BlockHeaderProof| p.other_data_ledger_hashes.swap(0, 1),
            |p: &mut BlockHeaderProof| p.total_chunks = p.total_chunks.wrapping_add(1),
            |p: &mut BlockHeaderProof| p.tx_root = H256::repeat_byte(9),
            |p: &mut BlockHeaderProof| p.ledger_detail_hash = H256::repeat_byte(9),
            |p: &mut BlockHeaderProof| p.chain = H256::repeat_byte(9),
            |p: &mut BlockHeaderProof| p.detail = H256::repeat_byte(9),
            |p: &mut BlockHeaderProof| p.system_ledgers = H256::repeat_byte(9),
        ] {
            assert_eq!(
                v_proof(r0, &mut_p(&header_proof, f), trusted),
                Err(E::BlockHashMismatch)
            );
        }

        // Cross-ledger receipt, wrong receipt block hash, V1 block hash, and wrong geometry fail.
        let v1 = Fixture::two();
        assert_eq!(v1.header.version(), 1);
        let v1_h = v1.header.block_hash();
        for (r, hash) in [
            (receipts[1].clone(), trusted),
            (
                with_r(r0, |r| r.proof.block_hash = H256::repeat_byte(9)),
                trusted,
            ),
            (with_r(r0, |r| r.proof.block_hash = v1_h), v1_h),
        ] {
            assert_eq!(v_proof(&r, &header_proof, hash), Err(E::BlockHashMismatch));
        }
        let l0 = DataLedger::try_from(r0.proof.ledger_id).unwrap();
        assert!(
            verify_tx_receipt_with_header_proof(
                r0.proof.tx_id,
                l0,
                &r0.proof,
                &header_proof,
                trusted,
                &Geometry::TESTING
            )
            .is_err()
        );

        // Ledger count and position bounds.
        let max_p = mut_p(&header_proof, |p| p.ledger_position = u32::MAX);
        let n = header_proof.other_data_ledger_hashes.len() + 1;
        assert_eq!(
            v_proof(r0, &max_p, trusted),
            Err(E::LedgerPositionOutOfRange {
                position: u32::MAX,
                ledger_count: n
            })
        );

        let s = Fixture::v2();
        let limit = DataLedger::VARIANTS.len();
        let sp = proof_at(&s.header, 0);
        let mut too_many = sp.clone();
        too_many.other_data_ledger_hashes = vec![H256::zero(); limit];
        assert_eq!(
            v_proof(&s.receipt, &too_many, s.receipt.proof.block_hash),
            Err(E::DataLedgerCountExceeded {
                count: limit + 1,
                limit
            })
        );
        let oob = mut_p(&sp, |p| p.ledger_position = 1);
        assert_eq!(
            v_proof(&s.receipt, &oob, s.receipt.proof.block_hash),
            Err(E::LedgerPositionOutOfRange {
                position: 1,
                ledger_count: 1
            })
        );
    }

    #[rstest]
    #[case::data_root(|r: &mut TxReceipt| r.proof.data_root = DataRoot(H256::repeat_byte(9)))]
    #[case::data_size(|r: &mut TxReceipt| r.proof.data_size -= 1)]
    #[case::prefix_size(|r: &mut TxReceipt| r.proof.prefix_size += 1)]
    #[case::metadata_format(|r: &mut TxReceipt| r.proof.metadata_format += 1)]
    fn tampered_leaf_fields_fail_root_mismatch(#[case] mutate: fn(&mut TxReceipt)) {
        let f = Fixture::two();
        let changed = with_r(&f.receipt, mutate);
        assert_root_mismatch(v_hdr(&changed, &f.header));
        assert_root_mismatch(v_anchor(&changed, &f.anchor()));
    }

    #[test]
    fn zero_data_size_fails_before_root_hashing() {
        let f = Fixture::two();
        let changed = with_r(&f.receipt, |r| r.proof.data_size = 0);
        let exp = Err(E::TransactionPath(TRVE::TxRoot(TxRootErr::DataSizeZero)));
        assert_eq!(v_hdr(&changed, &f.header), exp);
        assert_eq!(v_anchor(&changed, &f.anchor()), exp);
    }

    #[test]
    fn tampered_tx_id_ledger_id_path_and_empty_ledger_fail() {
        let f = Fixture::two();
        let bad_tx = with_r(&f.receipt, |r| r.proof.tx_id = H256::repeat_byte(9));
        let err = E::TransactionNotFound {
            ledger_id: u32::from(Submit),
            tx_id: H256::repeat_byte(9),
        };
        assert_eq!(v_hdr(&bad_tx, &f.header), Err(err));
        assert_root_mismatch(v_anchor(&bad_tx, &f.anchor()));

        let bad_l = with_r(&f.receipt, |r| r.proof.ledger_id = u32::from(Publish));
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

        // Another tx's path fails root check; empty/truncated paths fail InvalidProofLength; bit flip fails.
        let r_other = with_r(&f.receipt, |r| r.proof.tx_path = Base64(f.paths[1].clone()));
        assert_root_mismatch(v_hdr(&r_other, &f.header));
        let trunc = f.receipt.proof.tx_path.0[..f.receipt.proof.tx_path.0.len() - 1].to_vec();
        for path in [Vec::new(), trunc] {
            let r = with_r(&f.receipt, |r| r.proof.tx_path = Base64(path));
            assert!(matches!(
                v_hdr(&r, &f.header),
                Err(E::TransactionPath(TRVE::TxRoot(
                    TxRootErr::InvalidProofLength { .. }
                )))
            ));
        }
        let flip = with_r(&f.receipt, |r| *r.proof.tx_path.0.last_mut().unwrap() ^= 1);
        assert!(v_hdr(&flip, &f.header).is_err());

        // Empty ledger in resigned header rejects receipt.
        let r0 = with_r(&f.receipt, |r| r.proof.leaf_count = 0);
        let (empty_hdr, missing) = f.resigned(r0, |h| h.data_ledgers[0].tx_ids.0.clear());
        assert!(matches!(
            v_hdr(&missing, &empty_hdr),
            Err(E::TransactionNotFound { .. })
        ));
    }

    #[test]
    fn receipt_json_encoding_bounds_and_status_independence() {
        let f = Fixture::two();
        let json = serde_json::to_value(&f.receipt).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 2);
        assert_eq!(json["status"], "pending");
        let proof_json = json["proof"].as_object().unwrap();
        assert_eq!(proof_json.len(), 10);
        assert!(!proof_json.contains_key("blockChunks"));
        // RPC: blockHash and dataRoot are base58. txPath is unpadded base64url.
        assert_eq!(
            proof_json["blockHash"],
            f.receipt.proof.block_hash.as_bytes().to_base58()
        );
        assert_eq!(
            proof_json["dataRoot"],
            f.receipt.proof.data_root.0.as_bytes().to_base58()
        );
        assert_eq!(
            proof_json["txPath"],
            base64_url::encode(f.receipt.proof.tx_path.0.as_slice())
        );
        assert!(proof_json["leafIndex"].is_number() && proof_json["leafIndex"] == 0);
        assert!(proof_json["leafCount"].is_number() && proof_json["leafCount"] == 2);
        assert_eq!(
            proof_json["dataSize"],
            f.receipt.proof.data_size.to_string()
        );
        assert_eq!(proof_json["prefixSize"], "32");

        // Rejects unknown fields on TxInclusionProof (`deny_unknown_fields`).
        let mut with_extra = json.clone();
        with_extra["proof"]["blockChunks"] = serde_json::json!("2");
        assert!(serde_json::from_value::<TxReceipt>(with_extra).is_err());

        // Raw u32 ledgerId round-trips through JSON and is rejected by a mismatched anchor.
        let mut raw_ledger_json = json.clone();
        raw_ledger_json["proof"]["ledgerId"] = serde_json::json!(u32::MAX);
        let decoded_raw_ledger: TxReceipt = serde_json::from_value(raw_ledger_json).unwrap();
        assert_eq!(decoded_raw_ledger.proof.ledger_id, u32::MAX);
        let reencoded = serde_json::to_value(&decoded_raw_ledger).unwrap();
        assert_eq!(reencoded["proof"]["ledgerId"], u32::MAX);
        assert_eq!(
            v_anchor(&decoded_raw_ledger, &f.anchor()),
            Err(E::LedgerIdMismatch {
                receipt: u32::MAX,
                anchor: u32::from(Submit),
            })
        );

        // Rejects u32 proof fields above u32::MAX.
        for field in ["ledgerId", "leafIndex", "leafCount"] {
            let mut oob = json.clone();
            oob["proof"][field] = serde_json::json!(u64::from(u32::MAX) + 1);
            assert!(
                serde_json::from_value::<TxReceipt>(oob).is_err(),
                "{field} above u32::MAX must fail deserialization"
            );
        }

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
    fn receipt_json_round_trips_absent_and_present_chunk_range() {
        let mut receipt = Fixture::two().receipt;
        assert!(receipt.chunk_range.is_none());
        let absent = serde_json::to_value(&receipt).unwrap();
        assert!(absent.get("chunkRange").is_none());
        assert_eq!(absent.as_object().unwrap().len(), 2);
        assert_eq!(
            serde_json::from_value::<TxReceipt>(absent).unwrap(),
            receipt
        );

        receipt.chunk_range = Some(ChunkRangeProof {
            chunk_start: 1,
            chunk_end: 3,
            proof: Base64(b"proof".to_vec()),
        });
        let present = serde_json::to_value(&receipt).unwrap();
        assert_eq!(present.as_object().unwrap().len(), 3);
        assert_eq!(present["chunkRange"]["chunkStart"], 1);
        assert_eq!(present["chunkRange"]["chunkEnd"], 3);
        assert!(present["chunkRange"]["proof"].is_string());
        assert_eq!(
            serde_json::from_value::<TxReceipt>(present).unwrap(),
            receipt
        );
    }

    #[test]
    fn chunk_range_receipt_opens_ranges_whole_tx_and_single_chunk_tree() {
        let tree = testing_tree(&tree_bytes(3, true));
        assert_eq!(tree.chunk_count(), 3);
        let verified = verified_for(&tree);
        for (start, end) in [(0, 1), (1, 2), (2, 3), (0, 2), (1, 3), (0, 3)] {
            let proof = chunk_proof(&tree, start, end);
            assert_eq!(
                opened_roots(&verified, &proof, start, end, &Geometry::TESTING),
                tree_roots(&tree, start, end)
            );
        }

        let one = testing_tree(&tree_bytes(1, false));
        let one_proof = chunk_proof(&one, 0, 1);
        assert_eq!(one_proof.proof.0, one.chunk_proof(0).unwrap().into_bytes());
        assert_eq!(
            opened_roots(&verified_for(&one), &one_proof, 0, 1, &Geometry::TESTING),
            tree_roots(&one, 0, 1)
        );
    }

    #[test]
    fn chunk_range_receipt_rejects_bad_bounds_and_mismatched_ranges() {
        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let sample = chunk_proof(&tree, 0, 2);
        let mismatch =
            |start, end, requested_start, requested_end| ChunkRangeProofError::RangeMismatch {
                start,
                end,
                requested_start,
                requested_end,
            };
        let empty = |start, end| ChunkRangeProofError::EmptyRange { start, end };
        let cases = [
            (0, 1, 1, 2, mismatch(0, 1, 1, 2)),
            (1, 2, 0, 2, mismatch(1, 2, 0, 2)),
            (0, 1, 0, 2, mismatch(0, 1, 0, 2)),
            (u32::MAX, 0, 0, 1, mismatch(u32::MAX, 0, 0, 1)),
            (0, 1, 2, 1, empty(2, 1)),
            (5, 5, 5, 5, empty(5, 5)),
            (2, 1, 2, 1, empty(2, 1)),
        ];
        for (p_start, p_end, req_start, req_end, expected) in cases {
            let proof = ChunkRangeProof {
                chunk_start: p_start,
                chunk_end: p_end,
                proof: sample.proof.clone(),
            };
            assert_eq!(
                verify_chunk_range_proof(&verified, &proof, req_start, req_end, &Geometry::TESTING),
                Err(expected),
                "proof={p_start}..{p_end} req={req_start}..{req_end}"
            );
        }
    }

    #[test]
    fn chunk_range_receipt_rejects_tampered_proofs_and_wrong_context() {
        let tree = testing_tree(&tree_bytes(3, true));
        let other = testing_tree(&tree_bytes(3, false));
        let base_verified = verified_for(&tree);
        let base_proof = chunk_proof(&tree, 0, 2);

        let mut bad_root = base_proof.clone();
        bad_root.proof.0[4] ^= 0xff;
        let mut bad_sibling = base_proof;
        *bad_sibling.proof.0.last_mut().unwrap() ^= 0xff;

        // A 3-chunk tree vs 1-chunk size changes depth; verified receipt fixes exact size.
        let mut wrong_size = base_verified.clone();
        wrong_size.data_size = Geometry::TESTING.chunk_size();
        let mut wrong_data_root = base_verified.clone();
        wrong_data_root.data_root = DataRoot(H256::repeat_byte(9));

        let one_proof = chunk_proof(&tree, 0, 1);
        let other_proof = chunk_proof(&other, 0, 2);
        let cases = [
            (
                "changed root",
                &base_verified,
                &bad_root,
                0,
                2,
                Geometry::TESTING,
            ),
            (
                "changed sibling",
                &base_verified,
                &bad_sibling,
                0,
                2,
                Geometry::TESTING,
            ),
            (
                "wrong data_size",
                &wrong_size,
                &one_proof,
                0,
                1,
                Geometry::TESTING,
            ),
            (
                "wrong data_root",
                &wrong_data_root,
                &one_proof,
                0,
                1,
                Geometry::TESTING,
            ),
            (
                "wrong geometry",
                &base_verified,
                &one_proof,
                0,
                1,
                Geometry::MAINNET,
            ),
            (
                "other tx proof",
                &base_verified,
                &other_proof,
                0,
                2,
                Geometry::TESTING,
            ),
        ];
        for (label, verified, proof, start, end, geometry) in cases {
            assert!(
                matches!(
                    verify_chunk_range_proof(verified, proof, start, end, &geometry),
                    Err(ChunkRangeProofError::InvalidProof(_))
                ),
                "{label}"
            );
        }

        // A one-chunk proof is 36 bytes (`be32` plus one chunk root).
        let one = testing_tree(&tree_bytes(1, false));
        let mut oversized = chunk_proof(&one, 0, 1);
        assert_eq!(oversized.proof.0.len(), 36);
        oversized.proof.0 = vec![0_u8; 1_048_576];
        assert_eq!(
            verify_chunk_range_proof(&verified_for(&one), &oversized, 0, 1, &Geometry::TESTING),
            Err(ChunkRangeProofError::InvalidProof(
                VerifyError::InvalidProofLength {
                    expected: 36,
                    actual: 1_048_576,
                }
            ))
        );
    }

    fn stored_paths(tree: &irys_data_tree::DataTree, start: u32, end: u32) -> Vec<Vec<u8>> {
        (start..end)
            .map(|index| tree.chunk_proof(index).unwrap().into_bytes())
            .collect()
    }

    #[test]
    fn build_chunk_range_proof_matches_tree_and_rejects_invalid_inputs() {
        for (chunks, partial, start, end) in [(3, true, 1_u32, 3_u32), (256, false, 0, 256)] {
            let tree = testing_tree(&tree_bytes(chunks, partial));
            let verified = verified_for(&tree);
            let paths = stored_paths(&tree, start, end);
            let proof = build_chunk_range_proof(
                verified.data_root,
                verified.data_size,
                start,
                end,
                &paths,
                &Geometry::TESTING,
            )
            .unwrap();
            assert_eq!((proof.chunk_start, proof.chunk_end), (start, end));
            assert_eq!(
                proof.proof.0,
                tree.chunk_root_range_proof(start, end - start)
                    .unwrap()
                    .into_bytes()
            );
            assert_eq!(
                opened_roots(&verified, &proof, start, end, &Geometry::TESTING),
                tree_roots(&tree, start, end)
            );
        }

        let tree = testing_tree(&tree_bytes(3, true));
        let verified = verified_for(&tree);
        let mut damaged = stored_paths(&tree, 0, 2);
        damaged[0][4] ^= 0xff;
        assert!(matches!(
            build_chunk_range_proof(
                verified.data_root,
                verified.data_size,
                0,
                2,
                &damaged,
                &Geometry::TESTING,
            ),
            Err(ChunkRangeProofError::InvalidProof(_))
        ));

        let one_path = stored_paths(&tree, 0, 1);
        for (start, end, paths, expected) in [
            (
                0,
                2,
                one_path.as_slice(),
                ChunkRangeProofError::InvalidProof(VerifyError::ChunkPathCountMismatch {
                    expected: 2,
                    actual: 1,
                }),
            ),
            (
                5,
                2,
                one_path.as_slice(),
                ChunkRangeProofError::EmptyRange { start: 5, end: 2 },
            ),
            (
                5,
                5,
                &[][..],
                ChunkRangeProofError::EmptyRange { start: 5, end: 5 },
            ),
        ] {
            assert_eq!(
                build_chunk_range_proof(
                    verified.data_root,
                    verified.data_size,
                    start,
                    end,
                    paths,
                    &Geometry::TESTING,
                ),
                Err(expected),
                "range={start}..{end}"
            );
        }
    }

    /// The last chunk of a max-sized upload has exclusive end `u32::MAX`.
    #[test]
    fn chunk_range_proof_opens_when_chunk_end_is_u32_max() {
        let chunk_index = u32::MAX - 1;
        let chunk_count = u32::MAX;
        let siblings = irys_data_tree::depth(chunk_index, chunk_count).expect("last chunk depth");
        let chunk_root = irys_data_tree::NodeHash::from([0xAB; irys_data_tree::HASH_SIZE]);
        let sibling = irys_data_tree::NodeHash::from([0x11; irys_data_tree::HASH_SIZE]);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk_index.to_be_bytes());
        bytes.extend_from_slice(chunk_root.as_bytes());
        for _ in 0..siblings {
            bytes.extend_from_slice(sibling.as_bytes());
        }
        // `u32::MAX - 1` is carried at level 0 and is the odd rightmost node at every
        // higher level, so every sibling sits on the left.
        let data_root = (0..siblings).fold(
            irys_data_tree::chunk_leaf(chunk_index, &chunk_root),
            |running, _| irys_data_tree::node(&sibling, &running),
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
    fn block_header_proof_json_round_trip_uses_camel_case_and_string_u64() {
        let header_proof = BlockHeaderProof {
            ledger_position: 1,
            // Above 2^53 so a JSON number would lose precision.
            total_chunks: (1_u64 << 53) + 7,
            tx_root: H256::repeat_byte(0x11),
            ledger_detail_hash: H256::repeat_byte(0x22),
            other_data_ledger_hashes: vec![H256::repeat_byte(0x33), H256::repeat_byte(0x44)],
            chain: H256::repeat_byte(0x55),
            detail: H256::repeat_byte(0x66),
            system_ledgers: H256::repeat_byte(0x77),
        };
        let value = serde_json::to_value(&header_proof).expect("serialize block header proof");
        let object = value.as_object().expect("json object");
        assert_eq!(object.get("ledgerPosition"), Some(&serde_json::json!(1)));
        assert_eq!(
            object.get("totalChunks"),
            Some(&serde_json::json!(((1_u64 << 53) + 7).to_string()))
        );
        assert!(!object.contains_key("blockChunks"));
        assert!(object.contains_key("txRoot"));
        assert!(object.contains_key("ledgerDetailHash"));
        assert!(object.contains_key("otherDataLedgerHashes"));
        assert!(object.contains_key("chain"));
        assert!(object.contains_key("detail"));
        assert!(object.contains_key("systemLedgers"));

        let decoded: BlockHeaderProof =
            serde_json::from_value(value).expect("deserialize block header proof");
        assert_eq!(decoded, header_proof);
    }

    #[test]
    fn tx_receipt_omits_header_proof_when_none_and_includes_when_some() {
        let fixture = Fixture::two();
        assert!(fixture.receipt.proof.header_proof.is_none());

        let without = serde_json::to_value(&fixture.receipt).expect("serialize v1 receipt");
        assert!(
            !without["proof"]
                .as_object()
                .expect("proof object")
                .contains_key("headerProof"),
            "V1 receipt must omit headerProof from JSON"
        );
        let decoded_without: TxReceipt =
            serde_json::from_value(without).expect("deserialize v1 receipt");
        assert_eq!(decoded_without, fixture.receipt);

        let (header, receipts) = multi_ledger_header();
        let header_proof = BlockHeaderProof::from_header(
            &header,
            DataLedger::try_from(receipts[0].proof.ledger_id).expect("ledger"),
            chain_id(),
        )
        .expect("v2 block header proof");
        let mut with_proof = receipts[0].clone();
        with_proof.proof.header_proof = Some(header_proof.clone());

        let encoded = serde_json::to_value(&with_proof).expect("serialize v2 receipt");
        assert!(
            encoded["proof"]
                .as_object()
                .expect("proof object")
                .contains_key("headerProof"),
            "V2 receipt must include headerProof in JSON"
        );
        let decoded: TxReceipt = serde_json::from_value(encoded).expect("deserialize v2 receipt");
        assert_eq!(decoded, with_proof);
        assert_eq!(decoded.proof.header_proof, Some(header_proof));
    }

    #[test]
    fn four_layer_bytes_free_receipt_and_segment_verification() {
        for geometry in [Geometry::TESTING, Geometry::MAINNET] {
            let chunk_size = geometry.chunk_size() as usize;
            let segment_size = geometry.segment_size() as usize;
            let prefix_size = 32_u64;
            let metadata_format = 1_u8;

            // 1. Build a multi-tx V2 block where the target tx (leaf 1) has 3 chunks
            //    ending in a partial last chunk whose final segment is also partial.
            let target_data_len = 2 * chunk_size + segment_size + segment_size / 2;
            let make_payload = |len: usize, seed: u8| -> Vec<u8> {
                (0..len)
                    .map(|i| u8::try_from((i + usize::from(seed)) % 251).unwrap())
                    .collect()
            };

            let tx0_bytes = make_payload(chunk_size, 1);
            let target_bytes = make_payload(target_data_len, 7);
            // Same size as `target_bytes` so a spliced proof passes all length checks
            // and fails specifically on `CommitmentMismatch`.
            let other_bytes = make_payload(target_data_len, 42);

            let tx0_tree = irys_data_tree::DataTree::from_bytes(geometry, &tx0_bytes).unwrap();
            let target_tree =
                irys_data_tree::DataTree::from_bytes(geometry, &target_bytes).unwrap();
            let other_tree = irys_data_tree::DataTree::from_bytes(geometry, &other_bytes).unwrap();
            let chunk_count = target_tree.chunk_count();
            assert_eq!(chunk_count, 3);

            let make_tx = |id_byte: u8, tree: &irys_data_tree::DataTree| {
                let mut tx = DataTransactionHeader::default();
                tx.id = H256::repeat_byte(id_byte);
                tx.data_root = DataRoot(H256(*tree.data_root().as_bytes()));
                tx.data_size = tree.data_size();
                tx.prefix_size = prefix_size;
                tx.metadata_format = metadata_format;
                tx
            };

            let txs = vec![
                make_tx(0x10, &tx0_tree),
                make_tx(0x20, &target_tree),
                make_tx(0x30, &other_tree),
            ];
            let target_idx = 1_usize;
            let target_tx = &txs[target_idx];
            let submit_id = u32::from(Submit);
            let (tx_root, tx_proofs) =
                DataTransactionLedger::merklize_tx_root(submit_id, &txs, geometry.chunk_size())
                    .unwrap();
            let block_chunks = u64::from(tx0_tree.chunk_count())
                + u64::from(target_tree.chunk_count())
                + u64::from(other_tree.chunk_count());
            let submit_ledger = DataTransactionLedger {
                ledger_id: submit_id,
                tx_root,
                tx_ids: H256List(txs.iter().map(|t| t.id).collect()),
                total_chunks: PREV + block_chunks,
                ..Default::default()
            };
            let (publish_ledger, _, _) = build_ledger(Publish, 0, &[1], &geometry, 0x55, 0x90);

            let IrysBlockHeader::V1(inner) = IrysBlockHeader::new_mock_header() else {
                unreachable!()
            };
            let mut header = IrysBlockHeader::V2(inner);
            header.data_ledgers = vec![publish_ledger, submit_ledger];
            IrysSigner::random_signer(&ConsensusConfig::testing())
                .sign_block_header(&mut header)
                .unwrap();
            let trusted_block_hash = header.block_hash();

            // Precompute only the requested segment slices + segment proofs (never passed as full chunks to verifier).
            let interior_chunk = 1_u32;
            let interior_seg = 2_u32;
            let interior_chunk_slice = &target_bytes[chunk_size..2 * chunk_size];
            let interior_seg_bytes = interior_chunk_slice
                [interior_seg as usize * segment_size..(interior_seg as usize + 1) * segment_size]
                .to_vec();
            let interior_seg_proof = target_tree
                .segment_proof(interior_chunk, interior_seg, interior_chunk_slice)
                .unwrap();

            let last_chunk = chunk_count - 1;
            let last_chunk_segments = geometry
                .chunk_segment_count(target_tree.data_size(), last_chunk)
                .unwrap();
            let final_seg = last_chunk_segments - 1;
            let last_chunk_slice = &target_bytes[2 * chunk_size..];
            let final_seg_bytes = last_chunk_slice[final_seg as usize * segment_size..].to_vec();
            let final_seg_proof = target_tree
                .segment_proof(last_chunk, final_seg, last_chunk_slice)
                .unwrap();

            // Valid segment proof from another tx in the same block (for splicing test).
            let other_chunk_slice = &other_bytes[chunk_size..2 * chunk_size];
            let spliced_seg_bytes = other_chunk_slice
                [interior_seg as usize * segment_size..(interior_seg as usize + 1) * segment_size]
                .to_vec();
            let spliced_seg_proof = other_tree
                .segment_proof(interior_chunk, interior_seg, other_chunk_slice)
                .unwrap();

            // Expected values for assertions, then drop all raw payload bytes.
            let expected_tx_id = target_tx.id;
            let expected_data_root = target_tx.data_root;
            let expected_data_size = target_tx.data_size;
            let expected_commitment = target_tree.data_commitment();
            let expected_chunk_roots = tree_roots(&target_tree, 0, chunk_count);

            // 2. Server / receipt-builder side: holds ZERO chunk bytes, only DataPath chunk paths.
            let stored_chunk_paths: Vec<irys_data_tree::DataPath> = (0..chunk_count)
                .map(|c| target_tree.chunk_proof(c).unwrap())
                .collect();
            drop((tx0_bytes, target_bytes, other_bytes));

            let header_proof = BlockHeaderProof::from_header(&header, Submit, chain_id()).unwrap();
            let inclusion_proof = TxInclusionProof {
                block_hash: header.block_hash(),
                ledger_id: submit_id,
                tx_id: target_tx.id,
                leaf_index: target_idx as u32,
                leaf_count: txs.len() as u32,
                data_root: target_tx.data_root,
                data_size: target_tx.data_size,
                prefix_size: target_tx.prefix_size,
                metadata_format: target_tx.metadata_format,
                tx_path: Base64(tx_proofs[target_idx].proof.clone()),
                header_proof: Some(header_proof),
            };
            let chunk_range_proof = build_chunk_range_proof(
                target_tx.data_root,
                target_tx.data_size,
                0,
                chunk_count,
                &stored_chunk_paths,
                &geometry,
            )
            .unwrap();

            // 3. Client / verifier side: starts from ONLY `(trusted_block_hash, geometry)`
            //    and the requested segment bytes (never full chunk bytes).
            let verified = verify_tx_receipt_with_header_proof(
                expected_tx_id,
                Submit,
                &inclusion_proof,
                inclusion_proof.header_proof.as_ref().unwrap(),
                trusted_block_hash,
                &geometry,
            )
            .unwrap();
            assert_eq!(verified.block_hash(), trusted_block_hash);
            assert_eq!(verified.ledger_id(), submit_id);
            assert_eq!(verified.tx_id(), expected_tx_id);
            assert_eq!(verified.data_root(), expected_data_root);
            assert_eq!(verified.data_size(), expected_data_size);
            assert_eq!(verified.prefix_size(), prefix_size);
            assert_eq!(verified.metadata_format(), metadata_format);
            assert_eq!(verified.block_chunk_range(), 1..4);
            assert_eq!(verified.ledger_chunk_offset(), PREV + 1);

            let commitment: irys_data_tree::DataCommitment = crate::data_tree::data_commitment(
                &geometry,
                verified.data_root(),
                verified.data_size(),
            )
            .into();
            assert_eq!(commitment, expected_commitment);

            // Verify chunk roots with zero chunk bytes.
            let verified_roots =
                verify_chunk_range_proof(&verified, &chunk_range_proof, 0, chunk_count, &geometry)
                    .unwrap();
            assert_eq!(verified_roots.roots(), expected_chunk_roots.as_slice());

            // Verify an interior segment and the final partial segment (never full chunk bytes).
            assert_eq!(interior_seg_bytes.len(), segment_size);
            assert_eq!(final_seg_bytes.len(), segment_size / 2);
            irys_data_tree::verify_segment(
                &geometry,
                &commitment,
                verified.data_size(),
                interior_chunk,
                interior_seg,
                &interior_seg_bytes,
                &interior_seg_proof,
            )
            .unwrap();
            irys_data_tree::verify_segment(
                &geometry,
                &commitment,
                verified.data_size(),
                last_chunk,
                final_seg,
                &final_seg_bytes,
                &final_seg_proof,
            )
            .unwrap();

            // 4. Tampering cases.
            // (a) Tampering a chunk root inside ChunkRangeProof fails before touching segment bytes.
            let mut tampered_range = chunk_range_proof.clone();
            tampered_range.proof.0[4] ^= 0x01;
            assert_eq!(
                verify_chunk_range_proof(&verified, &tampered_range, 0, chunk_count, &geometry),
                Err(ChunkRangeProofError::InvalidProof(
                    VerifyError::CommitmentMismatch
                ))
            );

            // (b) Tampering a segment byte fails verify_segment.
            let mut tampered_seg = interior_seg_bytes.clone();
            tampered_seg[0] ^= 0x01;
            assert_eq!(
                irys_data_tree::verify_segment(
                    &geometry,
                    &commitment,
                    verified.data_size(),
                    interior_chunk,
                    interior_seg,
                    &tampered_seg,
                    &interior_seg_proof,
                ),
                Err(VerifyError::ChunkRootMismatch)
            );

            // (c) Splicing a valid segment proof from another tx in the same block fails CommitmentMismatch.
            assert_eq!(
                irys_data_tree::verify_segment(
                    &geometry,
                    &commitment,
                    verified.data_size(),
                    interior_chunk,
                    interior_seg,
                    &spliced_seg_bytes,
                    &spliced_seg_proof,
                ),
                Err(VerifyError::CommitmentMismatch)
            );
        }
    }
}
