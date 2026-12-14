//! Domain-separated SHA-256 (spec §3).
//!
//! Each function finalizes one hasher. Parts are not hashed on their own and then
//! hashed again: v1 did that, and the inner hashes add no binding (spec §9).

use std::sync::LazyLock;

use sha2::{Digest as _, Sha256};

use crate::error::{NotedError, SizeError};
use crate::geometry::{Geometry, MAX_SUBTREE_HEIGHT, SubtreeHeight};
use crate::types::{
    ChunkKey, DataCommitment, DataTreeRoot, HASH_SIZE, IngressRangeWitness, NodeHash, SizeWitness,
};

/// `empty(0) ..= empty(MAX_SUBTREE_HEIGHT)` (spec §3, §8).
const EMPTY_TABLE_LEN: usize = MAX_SUBTREE_HEIGHT as usize + 1;

/// Tagged-hash name for a node ledger `tx_root` leaf (spec §3, §13).
pub const TX_ROOT_LEAF_TAG: &str = "irys/l1/ledger/tx-entry/v1";

/// Data-tree tagged-hash domains (spec §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TreeDomainTag {
    /// Segment bytes at their exact length.
    Leaf,
    /// Two child digests.
    Node,
    /// Size and geometry witness.
    Size,
    /// Data commitment and chunk index.
    ChunkKey,
    /// A noted-tree leaf (spec §13).
    NotedLeaf,
    /// A noted-tree node (spec §13).
    NotedNode,
    /// Chunk index and chunk root (spec §3).
    ChunkIndex,
    /// Signer and segment bytes at their exact length.
    IngressSegment,
    /// Signer-bound ingress chunk leaf.
    IngressChunk,
    /// Fixed-width commitment, geometry, signer, and range witness (spec §12).
    IngressRange,
    /// Data-tree root and size witness (spec §3).
    Commitment,
    /// Noted-tree inner root and leaf count (spec §13).
    NotedCount,
}

impl TreeDomainTag {
    /// The BIP-340 tagged-hash name for this domain (spec §3).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Leaf => "irys/l1/data-tree/segment-leaf/v1",
            Self::Node => "irys/l1/data-tree/node/v1",
            Self::Size => "irys/l1/data-tree/size-witness/v1",
            Self::ChunkKey => "irys/l1/data-tree/chunk-key/v1",
            Self::ChunkIndex => "irys/l1/data-tree/chunk-leaf/v1",
            Self::Commitment => "irys/l1/data-tree/commitment/v1",
            Self::IngressSegment => "irys/l1/ingress-tree/segment-leaf/v1",
            Self::IngressChunk => "irys/l1/ingress-tree/chunk-leaf/v1",
            Self::IngressRange => "irys/l1/ingress-tree/range-witness/v1",
            Self::NotedLeaf => "irys/l1/noted-tree/leaf/v1",
            Self::NotedNode => "irys/l1/noted-tree/node/v1",
            Self::NotedCount => "irys/l1/noted-tree/count-root/v1",
        }
    }

    fn midstate(self) -> &'static Sha256 {
        static LEAF: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::Leaf.name()));
        static NODE: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::Node.name()));
        static SIZE: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::Size.name()));
        static CHUNK_KEY: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::ChunkKey.name()));
        static CHUNK_INDEX: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::ChunkIndex.name()));
        static COMMITMENT: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::Commitment.name()));
        static INGRESS_SEGMENT: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::IngressSegment.name()));
        static INGRESS_CHUNK: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::IngressChunk.name()));
        static INGRESS_RANGE: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::IngressRange.name()));
        static NOTED_LEAF: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::NotedLeaf.name()));
        static NOTED_NODE: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::NotedNode.name()));
        static NOTED_COUNT: LazyLock<Sha256> =
            LazyLock::new(|| tagged_midstate(TreeDomainTag::NotedCount.name()));

        match self {
            Self::Leaf => &LEAF,
            Self::Node => &NODE,
            Self::Size => &SIZE,
            Self::ChunkKey => &CHUNK_KEY,
            Self::ChunkIndex => &CHUNK_INDEX,
            Self::Commitment => &COMMITMENT,
            Self::IngressSegment => &INGRESS_SEGMENT,
            Self::IngressChunk => &INGRESS_CHUNK,
            Self::IngressRange => &INGRESS_RANGE,
            Self::NotedLeaf => &NOTED_LEAF,
            Self::NotedNode => &NOTED_NODE,
            Self::NotedCount => &NOTED_COUNT,
        }
    }
}

fn tagged_midstate(name: &str) -> Sha256 {
    let tag_hash = Sha256::digest(name.as_bytes());
    let mut hasher = Sha256::new();
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    hasher
}

fn digest(tag: TreeDomainTag, parts: &[&[u8]]) -> [u8; HASH_SIZE] {
    let mut hasher = tag.midstate().clone();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// Hash a node ledger `tx_root` leaf preimage (spec §3, §13).
pub fn tx_root_leaf_hash(parts: &[&[u8]]) -> [u8; HASH_SIZE] {
    static MIDSTATE: LazyLock<Sha256> = LazyLock::new(|| tagged_midstate(TX_ROOT_LEAF_TAG));
    let mut hasher = MIDSTATE.clone();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// `tagged_hash("irys/l1/data-tree/segment-leaf/v1", bytes)` (spec §3).
pub fn leaf(bytes: &[u8]) -> NodeHash {
    NodeHash::from(digest(TreeDomainTag::Leaf, &[bytes]))
}

/// `tagged_hash("irys/l1/data-tree/node/v1", left ‖ right)` (spec §3).
pub fn node(left: &NodeHash, right: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::Node,
        &[left.as_bytes(), right.as_bytes()],
    ))
}

/// Tagged size and geometry witness (spec §3).
///
/// The witness binds the size and the geometry. `Geometry::new` keeps
/// `chunk_size` in `u64` and `segments_per_chunk` at most
/// [`MAX_SEGMENTS_PER_CHUNK`](crate::geometry::MAX_SEGMENTS_PER_CHUNK), so the
/// `be16` write does not truncate.
pub fn size_witness(geometry: &Geometry, data_size: u64) -> SizeWitness {
    let segments_per_chunk = u16::try_from(geometry.segments_per_chunk())
        .expect("segments_per_chunk fits be16: Geometry::new caps it at MAX_SEGMENTS_PER_CHUNK");
    SizeWitness::from(digest(
        TreeDomainTag::Size,
        &[
            &data_size.to_be_bytes(),
            &geometry.chunk_size().to_be_bytes(),
            &segments_per_chunk.to_be_bytes(),
        ],
    ))
}

/// Tagged hash of `data_commitment ‖ be32(c)` (spec §3).
///
/// `c` is `chunk_index`.
pub fn chunk_key(commitment: &DataCommitment, chunk_index: u32) -> ChunkKey {
    ChunkKey::from(digest(
        TreeDomainTag::ChunkKey,
        &[commitment.as_bytes(), &chunk_index.to_be_bytes()],
    ))
}

/// Tagged hash of `be32(c) ‖ R_c`: the chunk-level leaf (spec §3, §4).
///
/// The chunk root takes its index before the chunk-level climb, so a chunk
/// root shown at another index fails at the leaf (spec §6, §9).
///
/// `c` is `chunk_index`. `R_c` is `chunk_root`.
pub fn chunk_leaf(chunk_index: u32, chunk_root: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::ChunkIndex,
        &[&chunk_index.to_be_bytes(), chunk_root.as_bytes()],
    ))
}

/// Tagged hash of `value ‖ be64(end)`: a noted-tree leaf (spec §13).
pub(crate) fn noted_leaf(value: &[u8; HASH_SIZE], end: u64) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::NotedLeaf,
        &[value, &end.to_be_bytes()],
    ))
}

/// Tagged hash of `left ‖ right ‖ be64(pivot)`: a noted-tree node (spec §13).
pub(crate) fn noted_node(left: &NodeHash, right: &NodeHash, pivot: u64) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::NotedNode,
        &[left.as_bytes(), right.as_bytes(), &pivot.to_be_bytes()],
    ))
}

pub(crate) fn checked_noted_leaf_count(leaf_count: usize) -> Result<u32, NotedError> {
    u32::try_from(leaf_count).map_err(|_| NotedError::LeafCountOutOfRange { leaf_count })
}

/// Noted-tree root (spec §13).
///
/// `leaf_count == 0` returns 32 zero bytes and ignores `inner_root`. The count
/// wrapper is not applied. An empty ledger keeps this zero `tx_root`.
/// Any other count uses the noted count-root tagged hash over
/// `inner_root ‖ be32(leaf_count)`.
/// A count above `u32::MAX` returns [`NotedError::LeafCountOutOfRange`].
pub(crate) fn noted_count_root(
    inner_root: &NodeHash,
    leaf_count: usize,
) -> Result<NodeHash, NotedError> {
    if leaf_count == 0 {
        return Ok(NodeHash::from([0; HASH_SIZE]));
    }
    let leaf_count = checked_noted_leaf_count(leaf_count)?;
    Ok(NodeHash::from(digest(
        TreeDomainTag::NotedCount,
        &[inner_root.as_bytes(), &leaf_count.to_be_bytes()],
    )))
}

/// Tagged hash of `signer[20] ‖ bytes`. Segment bytes keep their exact length (spec §12).
pub fn ingress_segment_leaf(signer: &[u8; 20], bytes: &[u8]) -> NodeHash {
    NodeHash::from(digest(TreeDomainTag::IngressSegment, &[signer, bytes]))
}

/// Signer-bound empty perfect subtree of height `k` (spec §12).
///
/// `ingress_empty(signer, 0)` is the ingress segment tagged hash of `signer`, and higher levels use
/// [`node`] with two equal children.
pub fn ingress_empty(signer: &[u8; 20], empty_height: SubtreeHeight) -> NodeHash {
    let mut hash = ingress_segment_leaf(signer, b"");
    for _ in 0..empty_height.get() {
        hash = node(&hash, &hash);
    }
    hash
}

/// Tagged hash of `be32(c) ‖ R_c^(S)`: absolute-index ingress chunk leaf (spec §12).
pub fn ingress_chunk_leaf(chunk_index: u32, signer_chunk_root: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::IngressChunk,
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
        TreeDomainTag::IngressRange,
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

/// Data-commitment tagged hash of `data_tree_root ‖ size_witness(G, data_size)` (spec §4).
///
/// A commitment has its own tag. Thus, a commitment cannot have the same hash
/// form as an internal tree node.
pub fn data_commitment(geometry: &Geometry, root: &DataTreeRoot, data_size: u64) -> DataCommitment {
    let witness = size_witness(geometry, data_size);
    DataCommitment::from(digest(
        TreeDomainTag::Commitment,
        &[root.as_bytes(), witness.as_bytes()],
    ))
}

#[cfg(test)]
mod tagged_hash_tests {
    use super::*;

    const TAGS: [TreeDomainTag; 12] = [
        TreeDomainTag::Leaf,
        TreeDomainTag::Node,
        TreeDomainTag::Size,
        TreeDomainTag::ChunkKey,
        TreeDomainTag::ChunkIndex,
        TreeDomainTag::Commitment,
        TreeDomainTag::IngressSegment,
        TreeDomainTag::IngressChunk,
        TreeDomainTag::IngressRange,
        TreeDomainTag::NotedLeaf,
        TreeDomainTag::NotedNode,
        TreeDomainTag::NotedCount,
    ];

    fn plain(name: &str, message: &[u8]) -> [u8; HASH_SIZE] {
        let tag_hash = Sha256::digest(name.as_bytes());
        let mut hasher = Sha256::new();
        hasher.update(tag_hash);
        hasher.update(tag_hash);
        hasher.update(message);
        hasher.finalize().into()
    }

    #[test]
    fn cached_midstates_match_the_plain_formula() {
        let parts: [&[u8]; 2] = [b"cached-", b"midstate-check"];
        let message = parts.concat();
        for tag in TAGS {
            assert_eq!(digest(tag, &parts), plain(tag.name(), &message));
        }
        assert_eq!(tx_root_leaf_hash(&parts), plain(TX_ROOT_LEAF_TAG, &message));
    }

    #[test]
    fn tagged_hash_known_answers_match_python_hashlib() {
        // Computed independently with Python's standard library:
        // t = hashlib.sha256(name.encode("ascii")).digest()
        // hashlib.sha256(t + t).hexdigest()
        let expected = [
            (
                TreeDomainTag::Leaf.name(),
                "993f4b5da07a2c92f4bc8367529a877cb9326537e39e9c8b4af2448c1ed5c525",
            ),
            (
                TreeDomainTag::Node.name(),
                "7a576ae30645d2817e74f769756690b0d0ea482373fe8eafbf3a5910124c7132",
            ),
            (
                TreeDomainTag::Size.name(),
                "40a400a0a5c9f9d2988d6ec138a5e0020b29f7328bcc7862c71c9b8f52c726d9",
            ),
            (
                TreeDomainTag::ChunkKey.name(),
                "41cc2df98ef3ecfdc04da54164f2f5a7ee00d0d58dfc49230850d3e267c099ac",
            ),
            (
                TreeDomainTag::ChunkIndex.name(),
                "01d9c358ce53b3ea033caff1e97f7a45c29b3b7b27fa4d0add9bf97d25735dec",
            ),
            (
                TreeDomainTag::Commitment.name(),
                "de47dafcadc0f589e8248a75406052a5c78d2ef3da8f624d0532d621eac28562",
            ),
            (
                TreeDomainTag::IngressSegment.name(),
                "e3db58bb2cb77b5241d2f4bbaf1b31c1bd5e8e4006434c570161e4a2219d2c17",
            ),
            (
                TreeDomainTag::IngressChunk.name(),
                "646e76f2c3b483995158430743a5029b7d01c26e75f0bd385095f4c7901485eb",
            ),
            (
                TreeDomainTag::IngressRange.name(),
                "0713059cee77a898b101c03f4ac16deb838b04b47c1456c6b9dd1e080b200dca",
            ),
            (
                TreeDomainTag::NotedLeaf.name(),
                "8374270783b4611addf174e164af46305aae7ec48641ea8e5d2477896e85767d",
            ),
            (
                TreeDomainTag::NotedNode.name(),
                "2e975b78ab6131b53b9b9b7b0e652d23b2a0fabe3e7d9a388856bf3676991c96",
            ),
            (
                TreeDomainTag::NotedCount.name(),
                "8d2fb186497281abf8ab0f53e8cff979982d01bd787ac49953d153a8ac07c41e",
            ),
            (
                TX_ROOT_LEAF_TAG,
                "d8352e4066d1c5f7eab6f70a9ce041f9a365c7cef268b7c08e38a5da425beba5",
            ),
        ];
        for (name, expected) in expected {
            assert_eq!(hex::encode(plain(name, b"")), expected, "{name}");
        }
    }
}
