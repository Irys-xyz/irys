//! Domain-separated SHA-256 (spec §3).
//!
//! Each function finalizes one hasher. Parts are not hashed on their own and then
//! hashed again: v1 did that, and the inner hashes add no binding (spec §9).

use std::sync::LazyLock;

use sha2::{Digest as _, Sha256};

use crate::error::SizeError;
use crate::geometry::{Geometry, MAX_SUBTREE_HEIGHT, SubtreeHeight};
use crate::types::{
    ChunkKey, DataCommitment, DataTreeRoot, HASH_SIZE, IngressRangeWitness, NodeHash, SizeWitness,
};

/// `empty(0) ..= empty(MAX_SUBTREE_HEIGHT)` (spec §3, §8).
const EMPTY_TABLE_LEN: usize = MAX_SUBTREE_HEIGHT as usize + 1;

// These retain the noted-tree branch's pre-merge assignments. They cannot be
// enum discriminants while the merged ingress tree owns the same bytes.
const NOTED_LEAF_TAG: u8 = 0x09;
const NOTED_NODE_TAG: u8 = 0x0a;

/// Data-tree domain tags (spec §3).
///
/// Every data-tree preimage starts with one of these bytes. Tags `0x05` to
/// `0x07` are reserved for proposed designs. Do not assign them. `0x08` is the
/// data chunk leaf. `0x09` to `0x0b` are the signer-bound ingress tree;
/// `0x09` and `0x0a` are also used by the noted tree pending renumbering.
/// `0x0e` is the data commitment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum TreeDomainTag {
    /// `0x00 ‖ segment bytes`, at the segment's exact length.
    Leaf = 0x00,
    /// `0x01 ‖ left ‖ right` (one tag byte plus two digests).
    Node = 0x01,
    /// `0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)` (19 B).
    Size = 0x02,
    /// `0x03 ‖ data_commitment ‖ be32(c)` (one tag byte, one digest, and a `u32`).
    ChunkKey = 0x03,
    /// Mining ticket. Defined by the segment-PoA spec. Not used by this tree (spec §3).
    Ticket = 0x04,
    /// `0x08 ‖ be32(c) ‖ R_c` (37 B): the chunk-level leaf, the chunk index and
    /// the chunk root (spec §3).
    ChunkIndex = 0x08,
    /// `0x09 ‖ signer[20] ‖ segment bytes`, at the segment's exact length.
    IngressSegment = 0x09,
    /// `0x0a ‖ be32(c) ‖ R_c^(S)` (37 B): signer-bound ingress chunk leaf.
    IngressChunk = 0x0a,
    /// Fixed-width commitment, geometry, signer, and range witness (spec §12).
    IngressRange = 0x0b,
    /// `0x0e ‖ data_tree_root ‖ size_witness` (65 B): a data commitment (spec §3).
    Commitment = 0x0e,
}

impl TreeDomainTag {
    /// The tag byte this variant hashes (spec §3).
    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

fn digest(tag: u8, parts: &[&[u8]]) -> [u8; HASH_SIZE] {
    let mut hasher = Sha256::new();
    hasher.update([tag]);
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// `H(0x00 ‖ bytes)`. `bytes` is hashed at its exact length: no padding (spec §3).
pub fn leaf(bytes: &[u8]) -> NodeHash {
    NodeHash::from(digest(TreeDomainTag::Leaf.as_byte(), &[bytes]))
}

/// `H(0x01 ‖ left ‖ right)` (spec §3).
pub fn node(left: &NodeHash, right: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::Node.as_byte(),
        &[left.as_bytes(), right.as_bytes()],
    ))
}

/// `H(0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))` (spec §3).
///
/// The witness binds the size and the geometry. `Geometry::new` keeps
/// `chunk_size` in `u64` and `segments_per_chunk` at most
/// [`MAX_SEGMENTS_PER_CHUNK`](crate::geometry::MAX_SEGMENTS_PER_CHUNK), so the
/// `be16` write does not truncate.
pub fn size_witness(geometry: &Geometry, data_size: u64) -> SizeWitness {
    let segments_per_chunk = u16::try_from(geometry.segments_per_chunk())
        .expect("segments_per_chunk fits be16: Geometry::new caps it at MAX_SEGMENTS_PER_CHUNK");
    SizeWitness::from(digest(
        TreeDomainTag::Size.as_byte(),
        &[
            &data_size.to_be_bytes(),
            &geometry.chunk_size().to_be_bytes(),
            &segments_per_chunk.to_be_bytes(),
        ],
    ))
}

/// `H(0x03 ‖ data_commitment ‖ be32(c))` (spec §3).
///
/// `c` is `chunk_index`.
pub fn chunk_key(commitment: &DataCommitment, chunk_index: u32) -> ChunkKey {
    ChunkKey::from(digest(
        TreeDomainTag::ChunkKey.as_byte(),
        &[commitment.as_bytes(), &chunk_index.to_be_bytes()],
    ))
}

/// `H(0x08 ‖ be32(c) ‖ R_c)`: the chunk-level leaf (spec §3, §4).
///
/// The chunk root takes its index before the chunk-level climb, so a chunk
/// root shown at another index fails at the leaf (spec §6, §9).
///
/// `c` is `chunk_index`. `R_c` is `chunk_root`.
pub fn chunk_leaf(chunk_index: u32, chunk_root: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::ChunkIndex.as_byte(),
        &[&chunk_index.to_be_bytes(), chunk_root.as_bytes()],
    ))
}

/// `H(0x09 ‖ value ‖ be64(end))`: a noted-tree leaf (spec §12).
pub(crate) fn noted_leaf(value: &[u8; HASH_SIZE], end: u64) -> NodeHash {
    NodeHash::from(digest(NOTED_LEAF_TAG, &[value, &end.to_be_bytes()]))
}

/// `H(0x0A ‖ left ‖ right ‖ be64(pivot))`: a noted-tree node (spec §12).
pub(crate) fn noted_node(left: &NodeHash, right: &NodeHash, pivot: u64) -> NodeHash {
    NodeHash::from(digest(
        NOTED_NODE_TAG,
        &[left.as_bytes(), right.as_bytes(), &pivot.to_be_bytes()],
    ))
}

/// `H(0x09 ‖ signer[20] ‖ bytes)`. Segment bytes keep their exact length (spec §12).
pub fn ingress_segment_leaf(signer: &[u8; 20], bytes: &[u8]) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::IngressSegment.as_byte(),
        &[signer, bytes],
    ))
}

/// Signer-bound empty perfect subtree of height `k` (spec §12).
///
/// `ingress_empty(signer, 0) = H(0x09 ‖ signer)` and higher levels use
/// [`node`] with two equal children.
pub fn ingress_empty(signer: &[u8; 20], empty_height: SubtreeHeight) -> NodeHash {
    let mut hash = ingress_segment_leaf(signer, b"");
    for _ in 0..empty_height.get() {
        hash = node(&hash, &hash);
    }
    hash
}

/// `H(0x0a ‖ be32(c) ‖ R_c^(S))`: absolute-index ingress chunk leaf (spec §12).
pub fn ingress_chunk_leaf(chunk_index: u32, signer_chunk_root: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::IngressChunk.as_byte(),
        &[&chunk_index.to_be_bytes(), signer_chunk_root.as_bytes()],
    ))
}

/// Bind an ingress range to its commitment, size, geometry, signer, and position (spec §12).
///
/// The half-open range is validated before its count or byte size is computed.
pub fn ingress_range_witness(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
) -> Result<IngressRangeWitness, SizeError> {
    let tree_chunk_count = geometry.chunk_count(data_size)?;
    if chunk_start >= chunk_end || chunk_end > tree_chunk_count {
        return Err(SizeError::ChunkRangeOutOfRange {
            chunk_start,
            chunk_end,
            chunk_count: tree_chunk_count,
        });
    }

    let chunk_count =
        chunk_end
            .checked_sub(chunk_start)
            .ok_or(SizeError::ChunkRangeOutOfRange {
                chunk_start,
                chunk_end,
                chunk_count: tree_chunk_count,
            })?;
    let range_start = u64::from(chunk_start)
        .checked_mul(geometry.chunk_size())
        .ok_or(SizeError::ChunkRangeOutOfRange {
            chunk_start,
            chunk_end,
            chunk_count: tree_chunk_count,
        })?;
    let range_bound = u64::from(chunk_end)
        .checked_mul(geometry.chunk_size())
        .ok_or(SizeError::ChunkRangeOutOfRange {
            chunk_start,
            chunk_end,
            chunk_count: tree_chunk_count,
        })?;
    let range_size = data_size.min(range_bound).checked_sub(range_start).ok_or(
        SizeError::ChunkRangeOutOfRange {
            chunk_start,
            chunk_end,
            chunk_count: tree_chunk_count,
        },
    )?;
    let segments_per_chunk = u16::try_from(geometry.segments_per_chunk())
        .expect("segments_per_chunk fits be16: Geometry caps it at MAX_SEGMENTS_PER_CHUNK");

    Ok(IngressRangeWitness::from(digest(
        TreeDomainTag::IngressRange.as_byte(),
        &[
            commitment.as_bytes(),
            &data_size.to_be_bytes(),
            &geometry.chunk_size().to_be_bytes(),
            &segments_per_chunk.to_be_bytes(),
            signer,
            &chunk_start.to_be_bytes(),
            &chunk_count.to_be_bytes(),
            &range_size.to_be_bytes(),
        ],
    )))
}

/// Root of an empty perfect subtree of height `k` (spec §3, §8).
///
/// `empty(0)` is `leaf("")`. `empty(k)` is `node(empty(k - 1), empty(k - 1))`.
/// [`SubtreeHeight`] holds at most [`MAX_SUBTREE_HEIGHT`], so every height has
/// a table entry (spec §2).
///
/// `k` is `empty_height`.
pub fn empty(empty_height: SubtreeHeight) -> NodeHash {
    static TABLE: LazyLock<[NodeHash; EMPTY_TABLE_LEN]> = LazyLock::new(|| {
        let mut table = [NodeHash::from([0; HASH_SIZE]); EMPTY_TABLE_LEN];
        table[0] = leaf(b"");
        for height in 1..table.len() {
            table[height] = node(&table[height - 1], &table[height - 1]);
        }
        table
    });
    let index = usize::try_from(empty_height.get()).expect("subtree height fits usize");
    TABLE[index]
}

/// `H(0x0E ‖ data_tree_root ‖ size_witness(G, data_size))` (spec §4).
///
/// A commitment has its own tag. Thus, a commitment cannot have the same hash
/// form as an internal tree node.
pub fn data_commitment(geometry: &Geometry, root: &DataTreeRoot, data_size: u64) -> DataCommitment {
    let witness = size_witness(geometry, data_size);
    DataCommitment::from(digest(
        TreeDomainTag::Commitment.as_byte(),
        &[root.as_bytes(), witness.as_bytes()],
    ))
}
