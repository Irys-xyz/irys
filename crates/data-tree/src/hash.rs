//! Domain-separated SHA-256 (spec §3).
//!
//! Each function finalizes one hasher. Parts are not hashed on their own and then
//! hashed again: v1 did that, and the inner hashes add no binding (spec §9).

use std::sync::{LazyLock, OnceLock};

use sha2::{Digest as _, Sha256};

use crate::error::NotedError;
use crate::geometry::{Geometry, MAX_SUBTREE_HEIGHT, SubtreeHeight};
use crate::types::{ChunkKey, DataCommitment, DataRoot, HASH_SIZE, IngressRoot, NodeHash};

/// `empty(0) ..= empty(MAX_SUBTREE_HEIGHT)` (spec §3, §8).
const EMPTY_TABLE_LEN: usize = MAX_SUBTREE_HEIGHT as usize + 1;

/// Tagged-hash domains owned by the node (spec §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TreeDomainTag {
    /// Segment bytes at their exact length.
    DataSegmentLeaf,
    /// Two child digests.
    DataNode,
    /// Data commitment and chunk index.
    ChunkKey,
    /// Chunk index and chunk root (spec §3).
    DataChunkLeaf,
    /// Signer and segment bytes at their exact length.
    IngressSegmentLeaf,
    /// Signer-bound ingress chunk leaf.
    IngressChunkLeaf,
    /// Two child digests in the signer-bound ingress tree.
    IngressNode,
    /// Range root, commitment, signer, and chunk range (spec §12).
    IngressRoot,
    /// Signing digest of one ingress proof (spec §12.9). Not a tree node.
    IngressProofSignature,
    /// Data-tree root, size, and geometry (spec §3).
    DataCommitment,
    /// A transaction entry used as a `tx_root` leaf value (spec §13).
    TxEntry,
    /// A `tx_root` noted leaf: `value ‖ be64(end)` (spec §13).
    TxRootLeaf,
    /// A `tx_root` noted node: `left ‖ right ‖ be64(pivot)` (spec §13).
    TxRootNode,
    /// A `tx_root` count root: `inner_root ‖ be32(leaf_count) ‖ be64(total_width)` (spec §13).
    TxRootCount,
}

impl TreeDomainTag {
    /// The BIP-340 tagged-hash name for this domain (spec §3).
    pub const fn name(self) -> &'static str {
        match self {
            Self::DataSegmentLeaf => "irys/l1/data-root/v1/segment-leaf",
            Self::DataNode => "irys/l1/data-root/v1/node",
            Self::DataChunkLeaf => "irys/l1/data-root/v1/chunk-leaf",
            Self::DataCommitment => "irys/l1/data-commitment/v2",
            Self::ChunkKey => "irys/l1/chunk-key/v1",
            Self::IngressSegmentLeaf => "irys/l1/ingress-root/v1/segment-leaf",
            Self::IngressChunkLeaf => "irys/l1/ingress-root/v1/chunk-leaf",
            Self::IngressNode => "irys/l1/ingress-root/v1/node",
            Self::IngressRoot => "irys/l1/ingress-root/v2",
            Self::IngressProofSignature => "irys/l1/ingress-proof/v2/signature",
            Self::TxEntry => "irys/l1/tx-root/v2/tx-entry",
            Self::TxRootLeaf => "irys/l1/tx-root/v2/leaf",
            Self::TxRootNode => "irys/l1/tx-root/v2/node",
            Self::TxRootCount => "irys/l1/tx-root/v3/count",
        }
    }

    fn domain(self) -> &'static TaggedHashDomain {
        static DATA_SEGMENT_LEAF: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::DataSegmentLeaf.name());
        static DATA_NODE: TaggedHashDomain = TaggedHashDomain::new(TreeDomainTag::DataNode.name());
        static CHUNK_KEY: TaggedHashDomain = TaggedHashDomain::new(TreeDomainTag::ChunkKey.name());
        static DATA_CHUNK_LEAF: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::DataChunkLeaf.name());
        static DATA_COMMITMENT: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::DataCommitment.name());
        static INGRESS_SEGMENT_LEAF: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::IngressSegmentLeaf.name());
        static INGRESS_CHUNK_LEAF: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::IngressChunkLeaf.name());
        static INGRESS_NODE: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::IngressNode.name());
        static INGRESS_ROOT: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::IngressRoot.name());
        static INGRESS_PROOF_SIGNATURE: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::IngressProofSignature.name());
        static TX_ENTRY: TaggedHashDomain = TaggedHashDomain::new(TreeDomainTag::TxEntry.name());
        static TX_ROOT_LEAF: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::TxRootLeaf.name());
        static TX_ROOT_NODE: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::TxRootNode.name());
        static TX_ROOT_COUNT: TaggedHashDomain =
            TaggedHashDomain::new(TreeDomainTag::TxRootCount.name());

        match self {
            Self::DataSegmentLeaf => &DATA_SEGMENT_LEAF,
            Self::DataNode => &DATA_NODE,
            Self::ChunkKey => &CHUNK_KEY,
            Self::DataChunkLeaf => &DATA_CHUNK_LEAF,
            Self::DataCommitment => &DATA_COMMITMENT,
            Self::IngressSegmentLeaf => &INGRESS_SEGMENT_LEAF,
            Self::IngressChunkLeaf => &INGRESS_CHUNK_LEAF,
            Self::IngressNode => &INGRESS_NODE,
            Self::IngressRoot => &INGRESS_ROOT,
            Self::IngressProofSignature => &INGRESS_PROOF_SIGNATURE,
            Self::TxEntry => &TX_ENTRY,
            Self::TxRootLeaf => &TX_ROOT_LEAF,
            Self::TxRootNode => &TX_ROOT_NODE,
            Self::TxRootCount => &TX_ROOT_COUNT,
        }
    }
}

/// One tagged-hash domain with a lazily cached BIP-340 prefix state.
///
/// A static value can be returned from a [`NotedTreeDomain`] implementation.
#[derive(Debug)]
pub struct TaggedHashDomain {
    name: &'static str,
    midstate: OnceLock<Sha256>,
}

impl TaggedHashDomain {
    /// Define a tagged-hash domain. The name prefix is computed on first use.
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            midstate: OnceLock::new(),
        }
    }

    /// Return the tagged-hash name.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Return the tagged hash of the concatenated parts.
    pub fn digest(&self, parts: &[&[u8]]) -> [u8; HASH_SIZE] {
        self.digest_chunks(parts.iter().copied())
    }

    /// Return the tagged hash of `chunks` in order, without collecting them.
    pub fn digest_chunks<I, B>(&self, chunks: I) -> [u8; HASH_SIZE]
    where
        I: IntoIterator<Item = B>,
        B: AsRef<[u8]>,
    {
        let mut hasher = self
            .midstate
            .get_or_init(|| tagged_midstate(self.name))
            .clone();
        for chunk in chunks {
            hasher.update(chunk.as_ref());
        }
        hasher.finalize().into()
    }
}

/// Hash domains for one use of the generic offset-annotated tree.
pub trait NotedTreeDomain {
    /// Complete entry whose value and size are committed by this domain.
    type Entry;

    /// Derive the 32-byte entry value committed by the tree leaf.
    fn leaf_value(entry: &Self::Entry) -> [u8; HASH_SIZE];

    /// Derive the positive width committed by the tree leaf.
    fn leaf_size(entry: &Self::Entry) -> Result<u64, NotedError>;

    /// Domain for `value ‖ be64(end)` leaves.
    fn leaf_hash_domain() -> &'static TaggedHashDomain;

    /// Domain for `left ‖ right ‖ be64(pivot)` nodes.
    fn node_hash_domain() -> &'static TaggedHashDomain;

    /// Domain for `inner_root ‖ be32(leaf_count) ‖ be64(total_width)` count roots.
    fn count_hash_domain() -> &'static TaggedHashDomain;
}

/// Node `tx_root` domain for the generic offset-annotated tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TxRootDomain {}

/// Complete transaction entry committed by a node ledger `tx_root`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TxRootEntry {
    /// Ledger that contains the transaction entry. Included in the entry hash.
    pub ledger_id: u32,
    /// Transaction identifier. Included in the entry hash.
    pub tx_id: [u8; HASH_SIZE],
    /// Root of the transaction data tree. Included in the entry hash.
    pub data_root: [u8; HASH_SIZE],
    /// Raw transaction data size. Included in the entry hash.
    pub data_size: u64,
    /// Raw prefix size. Included in the entry hash.
    pub prefix_size: u64,
    /// Prefix metadata format. Included in the entry hash.
    pub metadata_format: u8,
    /// Consensus chunk size used only to derive the noted-tree leaf width.
    /// It is not included in the transaction-entry hash.
    pub chunk_size: u64,
}

/// Return a transaction's chunk count, rejecting a zero chunk size or data size.
pub fn checked_tx_chunk_count(data_size: u64, chunk_size: u64) -> Result<u64, NotedError> {
    if chunk_size == 0 {
        return Err(NotedError::ChunkSizeZero);
    }
    if data_size == 0 {
        return Err(NotedError::DataSizeZero);
    }
    Ok(data_size / chunk_size + u64::from(!data_size.is_multiple_of(chunk_size)))
}

impl NotedTreeDomain for TxRootDomain {
    type Entry = TxRootEntry;

    fn leaf_value(entry: &Self::Entry) -> [u8; HASH_SIZE] {
        tx_entry_hash(entry)
    }

    fn leaf_size(entry: &Self::Entry) -> Result<u64, NotedError> {
        checked_tx_chunk_count(entry.data_size, entry.chunk_size)
    }

    fn leaf_hash_domain() -> &'static TaggedHashDomain {
        TreeDomainTag::TxRootLeaf.domain()
    }

    fn node_hash_domain() -> &'static TaggedHashDomain {
        TreeDomainTag::TxRootNode.domain()
    }

    fn count_hash_domain() -> &'static TaggedHashDomain {
        TreeDomainTag::TxRootCount.domain()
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
    tag.domain().digest(parts)
}

/// Hash the typed node-ledger transaction entry (spec §3, §13).
pub fn tx_entry_hash(entry: &TxRootEntry) -> [u8; HASH_SIZE] {
    tx_entry_hash_fields(
        entry.ledger_id,
        entry.tx_id,
        entry.data_root,
        entry.data_size,
        entry.prefix_size,
        entry.metadata_format,
    )
}

/// Hash the six fields in a node-ledger transaction entry.
pub fn tx_entry_hash_fields(
    ledger_id: u32,
    tx_id: [u8; HASH_SIZE],
    data_root: [u8; HASH_SIZE],
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
) -> [u8; HASH_SIZE] {
    digest(
        TreeDomainTag::TxEntry,
        &[
            &ledger_id.to_be_bytes(),
            &tx_id,
            &data_root,
            &data_size.to_be_bytes(),
            &prefix_size.to_be_bytes(),
            &[metadata_format],
        ],
    )
}

/// Data-root segment-leaf tagged hash (spec §3).
pub fn leaf(bytes: &[u8]) -> NodeHash {
    NodeHash::from(digest(TreeDomainTag::DataSegmentLeaf, &[bytes]))
}

/// Data-root node tagged hash of `left ‖ right` (spec §3).
pub fn node(left: &NodeHash, right: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::DataNode,
        &[left.as_bytes(), right.as_bytes()],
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
        TreeDomainTag::DataChunkLeaf,
        &[&chunk_index.to_be_bytes(), chunk_root.as_bytes()],
    ))
}

/// Tagged hash of `value ‖ be64(end)`: a noted-tree leaf (spec §13).
pub(crate) fn noted_leaf<D: NotedTreeDomain>(value: &[u8; HASH_SIZE], end: u64) -> NodeHash {
    NodeHash::from(D::leaf_hash_domain().digest(&[value, &end.to_be_bytes()]))
}

/// Tagged hash of `left ‖ right ‖ be64(pivot)`: a noted-tree node (spec §13).
pub(crate) fn noted_node<D: NotedTreeDomain>(
    left: &NodeHash,
    right: &NodeHash,
    pivot: u64,
) -> NodeHash {
    NodeHash::from(D::node_hash_domain().digest(&[
        left.as_bytes(),
        right.as_bytes(),
        &pivot.to_be_bytes(),
    ]))
}

pub(crate) fn checked_noted_leaf_count(leaf_count: usize) -> Result<u32, NotedError> {
    u32::try_from(leaf_count).map_err(|_| NotedError::LeafCountOutOfRange { leaf_count })
}

/// Noted-tree root (spec §13).
///
/// `leaf_count == 0` requires `total_width == 0`, returns 32 zero bytes, and
/// ignores `inner_root`. The count wrapper is not applied. An empty tree keeps
/// this zero root.
/// Any other count requires `total_width >= leaf_count` and uses the noted
/// count-root tagged hash over `inner_root ‖ be32(leaf_count) ‖ be64(total_width)`.
/// A count above `u32::MAX` returns [`NotedError::LeafCountOutOfRange`].
pub(crate) fn noted_count_root<D: NotedTreeDomain>(
    inner_root: &NodeHash,
    leaf_count: usize,
    total_width: u64,
) -> Result<NodeHash, NotedError> {
    if leaf_count == 0 {
        if total_width != 0 {
            return Err(NotedError::InvalidTotalWidth {
                total_width,
                leaf_count: 0,
            });
        }
        return Ok(NodeHash::from([0; HASH_SIZE]));
    }
    let leaf_count = checked_noted_leaf_count(leaf_count)?;
    if total_width < u64::from(leaf_count) {
        return Err(NotedError::InvalidTotalWidth {
            total_width,
            leaf_count: leaf_count as usize,
        });
    }
    Ok(NodeHash::from(D::count_hash_domain().digest(&[
        inner_root.as_bytes(),
        &leaf_count.to_be_bytes(),
        &total_width.to_be_bytes(),
    ])))
}

/// Tagged hash of `signer[20] ‖ bytes`. Segment bytes keep their exact length (spec §12).
pub fn ingress_segment_leaf(signer: &[u8; 20], bytes: &[u8]) -> NodeHash {
    NodeHash::from(digest(TreeDomainTag::IngressSegmentLeaf, &[signer, bytes]))
}

/// Ingress-root node tagged hash of `left ‖ right` (spec §3, §12).
pub fn ingress_node(left: &NodeHash, right: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::IngressNode,
        &[left.as_bytes(), right.as_bytes()],
    ))
}

/// Signer-bound empty perfect subtree of height `k` (spec §12).
///
/// `ingress_empty(signer, 0)` is the ingress segment tagged hash of `signer`, and higher levels use
/// [`ingress_node`] with two equal children.
pub fn ingress_empty(signer: &[u8; 20], empty_height: SubtreeHeight) -> NodeHash {
    let mut hash = ingress_segment_leaf(signer, b"");
    for _ in 0..empty_height.get() {
        hash = ingress_node(&hash, &hash);
    }
    hash
}

/// Tagged hash of `be32(c) ‖ R_c^(S)`: absolute-index ingress chunk leaf (spec §12).
pub fn ingress_chunk_leaf(chunk_index: u32, signer_chunk_root: &NodeHash) -> NodeHash {
    NodeHash::from(digest(
        TreeDomainTag::IngressChunkLeaf,
        &[&chunk_index.to_be_bytes(), signer_chunk_root.as_bytes()],
    ))
}

/// Final ingress root: tagged hash of
/// `range_root ‖ D ‖ signer ‖ be32(chunk_start) ‖ be32(chunk_count)` (spec §12).
///
/// The data size, the geometry, and the byte size of the range are bound
/// through `commitment`.
pub fn ingress_root(
    range_root: &NodeHash,
    commitment: &DataCommitment,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_count: u32,
) -> IngressRoot {
    IngressRoot::from(digest(
        TreeDomainTag::IngressRoot,
        &[
            range_root.as_bytes(),
            commitment.as_bytes(),
            signer,
            &chunk_start.to_be_bytes(),
            &chunk_count.to_be_bytes(),
        ],
    ))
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

/// Tagged hash of `data_root ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC)` (spec §3, §4).
///
/// A commitment has its own tag. Thus, a commitment cannot have the same hash
/// form as an internal tree node. `Geometry::new` caps `segments_per_chunk` at
/// [`MAX_SEGMENTS_PER_CHUNK`](crate::geometry::MAX_SEGMENTS_PER_CHUNK), so the
/// `be16` write does not truncate.
///
/// `n` is `data_size`. Any `u64` is accepted: this function does not
/// range-check it.
pub fn data_commitment(geometry: &Geometry, root: &DataRoot, data_size: u64) -> DataCommitment {
    let segments_per_chunk = u16::try_from(geometry.segments_per_chunk())
        .expect("segments_per_chunk fits be16: Geometry::new caps it at MAX_SEGMENTS_PER_CHUNK");
    DataCommitment::from(digest(
        TreeDomainTag::DataCommitment,
        &[
            root.as_bytes(),
            &data_size.to_be_bytes(),
            &geometry.chunk_size().to_be_bytes(),
            &segments_per_chunk.to_be_bytes(),
        ],
    ))
}

/// Signing digest of one ingress proof (spec §3, §12.9).
///
/// The message is 144 bytes:
/// `be64(chain_id) ‖ tx_id ‖ D ‖ be32(chunk_start) ‖ be32(chunk_end) ‖ ingress_root ‖ anchor`.
/// `D` is [`data_commitment`] of `data_root` and `data_size` under `geometry`.
/// The caller does not pass `D`. Any `data_size` is accepted: this function
/// does not range-check it.
pub fn ingress_proof_signing_digest(
    geometry: &Geometry,
    chain_id: u64,
    tx_id: &[u8; HASH_SIZE],
    data_root: &DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    ingress_root: &IngressRoot,
    anchor: &[u8; HASH_SIZE],
) -> [u8; HASH_SIZE] {
    let commitment = data_commitment(geometry, data_root, data_size);
    digest(
        TreeDomainTag::IngressProofSignature,
        &[
            &chain_id.to_be_bytes(),
            tx_id,
            commitment.as_bytes(),
            &chunk_start.to_be_bytes(),
            &chunk_end.to_be_bytes(),
            ingress_root.as_bytes(),
            anchor,
        ],
    )
}

#[cfg(test)]
mod tagged_hash_tests {
    use super::*;

    const TAGS: [TreeDomainTag; 14] = [
        TreeDomainTag::DataSegmentLeaf,
        TreeDomainTag::DataNode,
        TreeDomainTag::DataChunkLeaf,
        TreeDomainTag::DataCommitment,
        TreeDomainTag::ChunkKey,
        TreeDomainTag::IngressSegmentLeaf,
        TreeDomainTag::IngressChunkLeaf,
        TreeDomainTag::IngressNode,
        TreeDomainTag::IngressRoot,
        TreeDomainTag::IngressProofSignature,
        TreeDomainTag::TxEntry,
        TreeDomainTag::TxRootLeaf,
        TreeDomainTag::TxRootNode,
        TreeDomainTag::TxRootCount,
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
        let messages = [Vec::new(), vec![0x31; 64], vec![0x42; 193]];
        for message in messages {
            let split = message.len() / 2;
            let parts = [&message[..split], &message[split..]];
            for tag in TAGS {
                assert_eq!(digest(tag, &parts), plain(tag.name(), &message));
            }
        }
        let entry = TxRootEntry {
            ledger_id: 1,
            tx_id: [2; HASH_SIZE],
            data_root: [3; HASH_SIZE],
            data_size: 4,
            prefix_size: 5,
            metadata_format: 6,
            chunk_size: 7,
        };
        let mut entry_message = Vec::with_capacity(85);
        entry_message.extend_from_slice(&entry.ledger_id.to_be_bytes());
        entry_message.extend_from_slice(&entry.tx_id);
        entry_message.extend_from_slice(&entry.data_root);
        entry_message.extend_from_slice(&entry.data_size.to_be_bytes());
        entry_message.extend_from_slice(&entry.prefix_size.to_be_bytes());
        entry_message.push(entry.metadata_format);
        assert_eq!(
            tx_entry_hash(&entry),
            plain(TreeDomainTag::TxEntry.name(), &entry_message)
        );
        assert_eq!(TxRootDomain::leaf_value(&entry), tx_entry_hash(&entry));
        assert_eq!(TxRootDomain::leaf_size(&entry), Ok(1));
        let value = TxRootDomain::leaf_value(&entry);
        let end = 7_u64.to_be_bytes();
        let pivot = 7_u64.to_be_bytes();
        let left = [8_u8; HASH_SIZE];
        let right = [9_u8; HASH_SIZE];
        let count = 13_u32.to_be_bytes();
        let total_width = 42_u64.to_be_bytes();
        for (tag, parts, message) in [
            (
                TreeDomainTag::TxRootLeaf,
                vec![value.as_slice(), end.as_slice()],
                [value.as_slice(), end.as_slice()].concat(),
            ),
            (
                TreeDomainTag::TxRootNode,
                vec![left.as_slice(), right.as_slice(), pivot.as_slice()],
                [left.as_slice(), right.as_slice(), pivot.as_slice()].concat(),
            ),
            (
                TreeDomainTag::TxRootCount,
                vec![left.as_slice(), count.as_slice(), total_width.as_slice()],
                [left.as_slice(), count.as_slice(), total_width.as_slice()].concat(),
            ),
        ] {
            assert_eq!(tag.domain().digest(&parts), plain(tag.name(), &message));
        }
        assert_eq!(
            TxRootDomain::leaf_hash_domain().digest(&[value.as_slice(), end.as_slice()]),
            TreeDomainTag::TxRootLeaf
                .domain()
                .digest(&[value.as_slice(), end.as_slice()])
        );
    }

    #[test]
    fn tagged_hash_known_answers_match_python_hashlib() {
        // Computed independently from the Rust implementation with Python hashlib:
        // t = hashlib.sha256(name.encode("ascii")).digest()
        // hashlib.sha256(t + t).hexdigest()
        let expected = [
            (
                TreeDomainTag::DataSegmentLeaf.name(),
                "8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1",
            ),
            (
                TreeDomainTag::DataNode.name(),
                "d152d5a9d79cf613612c61cd1af683143e07aaac13ab659059ffec72fb802920",
            ),
            (
                TreeDomainTag::DataChunkLeaf.name(),
                "f5ee1bf2f1989b6785b946592d6865817351cc79b9e65f2171ac3dcf85f4288c",
            ),
            (
                TreeDomainTag::DataCommitment.name(),
                "ea00e69986a050f27c81c499fc6e28731613ab3b14579601375c5ffb65830c5c",
            ),
            (
                TreeDomainTag::ChunkKey.name(),
                "1d017b1ae3c01b50c9e37651a98fab8595333c9d549810b4d3774082f2f87004",
            ),
            (
                TreeDomainTag::IngressSegmentLeaf.name(),
                "f37a882c79e1a28a2b6c82612e541a60bf06c53d633d3e349835ab8e88cc8eeb",
            ),
            (
                TreeDomainTag::IngressChunkLeaf.name(),
                "fb9ee7f4d4bc2c3b8dab38db2126c601cd4c5b0ee37ac379dcf33d80e91f4584",
            ),
            (
                TreeDomainTag::IngressNode.name(),
                "f526ff136dad2041b062900b03947066793351db9a1f1fcb04ba52cf0318cdf7",
            ),
            (
                TreeDomainTag::IngressRoot.name(),
                "fbd657be04a47022b2341e941b9e7f2d4c2430d048dbbcdff2a1274bb5d547ad",
            ),
            (
                TreeDomainTag::IngressProofSignature.name(),
                "7a52050520e235265d14e5ae3e09a54d69d3ff99a847a358d9437826add16796",
            ),
            (
                TreeDomainTag::TxEntry.name(),
                "fc143281ac49bf73fd715efd8e54ce08ff23dd0ab5ea838777102908cd5e37bc",
            ),
            (
                TreeDomainTag::TxRootLeaf.name(),
                "62b83218821e6f80e364162c78aa2c7211e0727d51e75dd8138c016b214697e7",
            ),
            (
                TreeDomainTag::TxRootNode.name(),
                "7bb0f09c7d54272440660ea1b9a3c3764bd24443ff7c074bc47fc0ceab964661",
            ),
            (
                TreeDomainTag::TxRootCount.name(),
                "8a0249f3262c12c7f147d37507b734270a0d2abdeb03af7bb216090d82680c57",
            ),
        ];
        for (name, expected) in expected {
            let tag = TAGS.into_iter().find(|tag| tag.name() == name).unwrap();
            assert_eq!(hex::encode(digest(tag, &[b""])), expected, "{name}");
        }
    }
}
