//! Reference oracle for the data tree, written from `docs/spec.md` only.
//!
//! It imports nothing from `irys_data_tree`. It uses plain integers, byte
//! vectors and its own small types. Every hash builds its whole preimage in one
//! `Vec<u8>` and calls SHA-256 once. Every definition follows the spec
//! literally and ignores speed: recursion where the spec recurses, a chunk
//! subtree built level by level, no caches.

use sha2::{Digest as _, Sha256};

/// Width of every hash in bytes (spec §3: SHA-256).
pub(crate) const HASH_SIZE: usize = 32;

/// Width of the leading `be16(s)` on a single-segment proof (spec §5).
pub(crate) const SEGMENT_INDEX_LEN: usize = 2;

/// One SHA-256 digest.
pub(crate) type Hash = [u8; HASH_SIZE];

const LEAF_TAG: &str = "irys/l1/data-root/v1/segment-leaf";
const NODE_TAG: &str = "irys/l1/data-root/v1/node";
const CHUNK_KEY_TAG: &str = "irys/l1/chunk-key/v1";
const CHUNK_LEAF_TAG: &str = "irys/l1/data-root/v1/chunk-leaf";
const COMMITMENT_TAG: &str = "irys/l1/data-commitment/v2";
const INGRESS_SEGMENT_TAG: &str = "irys/l1/ingress-root/v1/segment-leaf";
const INGRESS_CHUNK_TAG: &str = "irys/l1/ingress-root/v1/chunk-leaf";
const INGRESS_NODE_TAG: &str = "irys/l1/ingress-root/v1/node";
const INGRESS_ROOT_TAG: &str = "irys/l1/ingress-root/v2";
const TX_ENTRY_TAG: &str = "irys/l1/tx-root/v2/tx-entry";
const TX_ROOT_LEAF_TAG: &str = "irys/l1/tx-root/v2/leaf";
const TX_ROOT_NODE_TAG: &str = "irys/l1/tx-root/v2/node";
const TX_ROOT_COUNT_TAG: &str = "irys/l1/tx-root/v2/count";

/// Transaction entry input for the plain transaction-root reference.
#[derive(Clone, Copy)]
pub(crate) struct TxRootEntry {
    pub(crate) ledger_id: u32,
    pub(crate) tx_id: Hash,
    pub(crate) data_root: Hash,
    pub(crate) data_size: u64,
    pub(crate) prefix_size: u64,
    pub(crate) metadata_format: u8,
    pub(crate) chunk_size: u64,
}

/// Three caller-selected names for the generic offset-annotated tree (spec §13).
pub(crate) struct NotedDomain {
    leaf: &'static str,
    node: &'static str,
    count: &'static str,
}

/// Test-only domain used by the shared noted-tree vectors.
pub(crate) const TEST_NOTED_DOMAIN: NotedDomain = NotedDomain {
    leaf: "irys/test/noted-tree/v1/leaf",
    node: "irys/test/noted-tree/v1/node",
    count: "irys/test/noted-tree/v1/count",
};

/// Largest `segments_per_chunk` the tree accepts (spec §2).
const MAX_SEGMENTS_PER_CHUNK: u32 = 256;
/// Largest chunk count representable by the be32 chunk index (spec §2).
const MAX_CHUNK_COUNT: u32 = u32::MAX;

/// `G = (chunk_size, segments_per_chunk)` (spec §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub(crate) chunk_size: u64,
    pub(crate) segments_per_chunk: u32,
}

impl Geometry {
    /// Apply the spec §2 validity rules.
    pub(crate) fn new(chunk_size: u64, segments_per_chunk: u32) -> Result<Self, &'static str> {
        if !segments_per_chunk.is_power_of_two() || segments_per_chunk > MAX_SEGMENTS_PER_CHUNK {
            return Err("segments_per_chunk must be a power of two in 1..=256");
        }
        if chunk_size < 1 {
            return Err("chunk_size must be at least 1");
        }
        if !chunk_size.is_multiple_of(u64::from(segments_per_chunk)) {
            return Err("chunk_size must be a multiple of segments_per_chunk");
        }
        if chunk_size.checked_mul(u64::from(MAX_CHUNK_COUNT)).is_none() {
            return Err("chunk_size * MAX_CHUNK_COUNT must fit in u64");
        }
        Ok(Self {
            chunk_size,
            segments_per_chunk,
        })
    }

    /// `segment_size = chunk_size / segments_per_chunk` (spec §2).
    pub(crate) fn segment_size(&self) -> u64 {
        self.chunk_size / u64::from(self.segments_per_chunk)
    }

    /// `h = log2(segments_per_chunk)`, the height of a chunk subtree (spec §2).
    pub(crate) fn subtree_height(&self) -> u32 {
        self.segments_per_chunk.trailing_zeros()
    }

    /// `max = MAX_CHUNK_COUNT × chunk_size` (spec §5).
    pub(crate) fn max_data_size(&self) -> u64 {
        self.chunk_size * u64::from(MAX_CHUNK_COUNT)
    }

    /// `C = ceil(n / chunk_size)` (spec §2). `1 ≤ n ≤ max`.
    pub(crate) fn chunk_count(&self, data_size: u64) -> u32 {
        assert!((1..=self.max_data_size()).contains(&data_size));
        u32::try_from(data_size.div_ceil(self.chunk_size)).expect("chunk count fits u32")
    }

    /// `chunk_len(n, c) = min(chunk_size, n − c × chunk_size)` (spec §2). `c < C`.
    pub(crate) fn chunk_len(&self, data_size: u64, chunk_index: u32) -> u64 {
        assert!(chunk_index < self.chunk_count(data_size));
        let chunk_start = u64::from(chunk_index) * self.chunk_size;
        self.chunk_size.min(data_size - chunk_start)
    }

    /// `segment_len(n, c, j)` (spec §2): 0 when the segment starts at or past the data.
    pub(crate) fn segment_len(&self, data_size: u64, chunk_index: u32, segment_index: u32) -> u64 {
        let segment_start = u64::from(chunk_index) * self.chunk_size
            + u64::from(segment_index) * self.segment_size();
        if segment_start >= data_size {
            0
        } else {
            self.segment_size().min(data_size - segment_start)
        }
    }
}

/// Why a verifier rejects an input: one variant per spec §5 `require` group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejection {
    /// `n` outside `1 ..= max`, an index outside the tree, or an invalid segment range.
    Range,
    /// `len(bytes)` is not `chunk_len` or `segment_len`.
    ByteLength,
    /// `len(proof)` is not the exact length for `(n, c[, j])`.
    ProofLength,
    /// `be32(c)` in the path is not the index the caller expects.
    ChunkIndex,
    /// `be16(s)` in a single-segment proof is not the index the caller expects.
    ///
    /// An embedded index at or above `segments_per_chunk` is [`Rejection::Range`].
    SegmentIndex,
    /// The bytes do not hash to the chunk root that the path opened.
    ChunkRoot,
    /// The climbed root, or a pinned empty sibling, does not open the commitment.
    Commitment,
}

/// SHA-256 of a complete preimage (spec §2: `H`).
pub(crate) fn sha256(preimage: &[u8]) -> Hash {
    Sha256::digest(preimage).into()
}

/// BIP-340 tagged hash (spec §3).
pub(crate) fn tagged_hash(name: &str, message: &[u8]) -> Hash {
    let tag_hash = sha256(name.as_bytes());
    let mut preimage = Vec::with_capacity(2 * HASH_SIZE + message.len());
    preimage.extend_from_slice(&tag_hash);
    preimage.extend_from_slice(&tag_hash);
    preimage.extend_from_slice(message);
    sha256(&preimage)
}

/// Plain RFC 9162 transaction root (spec §13.5).
pub(crate) fn tx_root(entries: &[TxRootEntry]) -> Hash {
    if entries.is_empty() {
        return [0; HASH_SIZE];
    }
    let leaves = tx_root_leaves(entries);
    let inner = tx_root_subtree(&leaves);
    let count = u32::try_from(entries.len()).expect("vector entry count fits u32");
    let total = leaves.last().expect("non-empty leaves").end;
    let mut message = Vec::with_capacity(44);
    message.extend_from_slice(&inner);
    message.extend_from_slice(&count.to_be_bytes());
    message.extend_from_slice(&total.to_be_bytes());
    tagged_hash(TX_ROOT_COUNT_TAG, &message)
}

/// Plain path bytes for one transaction entry (spec §13.5).
pub(crate) fn tx_root_proof(entries: &[TxRootEntry], entry_index: usize) -> Vec<u8> {
    let leaves = tx_root_leaves(entries);
    assert!(entry_index < leaves.len());
    let mut siblings = Vec::new();
    append_tx_root_proof(&leaves, entry_index, &mut siblings);
    let mut proof = Vec::with_capacity(16 + siblings.len());
    proof.extend_from_slice(&leaves[entry_index].start.to_be_bytes());
    proof.extend_from_slice(&leaves.last().expect("non-empty leaves").end.to_be_bytes());
    proof.extend_from_slice(&siblings);
    proof
}

/// Check a plain transaction path (spec §13.5).
///
/// The header is `be64(start) ‖ be64(block_total)`. The end is that start plus
/// the entry width. Directions come only from `(leaf_index, leaf_count)`.
pub(crate) fn verify_tx_root_path(
    root: &Hash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
    entry: &TxRootEntry,
) -> Result<(u64, u64, u64), &'static str> {
    if leaf_count == 0 || u32::try_from(leaf_count).is_err() {
        return Err("leaf_count_out_of_range");
    }
    if leaf_index >= leaf_count {
        return Err("leaf_index_out_of_range");
    }
    let mut directions = Vec::new();
    tx_root_directions(leaf_index, leaf_count, &mut directions);
    let expected = 16 + HASH_SIZE * directions.len();
    if proof.len() != expected {
        return Err("invalid_proof_length");
    }
    let start = u64::from_be_bytes(
        proof[..8]
            .try_into()
            .expect("the length check covers the header"),
    );
    let block_total = u64::from_be_bytes(
        proof[8..16]
            .try_into()
            .expect("the length check covers the header"),
    );
    let width = tx_chunk_width(entry)?;
    let end = start.checked_add(width).ok_or("chunk_range_overflow")?;
    if end > block_total {
        return Err("end_past_block_total");
    }
    if leaf_index == 0 && start != 0 {
        return Err("first_leaf_start_mismatch");
    }
    if leaf_index + 1 == leaf_count && end != block_total {
        return Err("last_leaf_end_mismatch");
    }
    let mut running = tx_root_leaf(entry, start, end);
    for (sibling, direction) in proof[16..].chunks_exact(HASH_SIZE).zip(directions) {
        let sibling = Hash::try_from(sibling).expect("a sibling is one hash");
        running = match direction {
            TxRootDirection::SiblingOnRight => tx_root_node(&running, &sibling),
            TxRootDirection::SiblingOnLeft => tx_root_node(&sibling, &running),
        };
    }
    let count = u32::try_from(leaf_count).expect("the count check already passed");
    let mut message = Vec::with_capacity(44);
    message.extend_from_slice(&running);
    message.extend_from_slice(&count.to_be_bytes());
    message.extend_from_slice(&block_total.to_be_bytes());
    if tagged_hash(TX_ROOT_COUNT_TAG, &message) != *root {
        return Err("root_mismatch");
    }
    Ok((start, end, block_total))
}

/// Same check, and the authenticated start must equal a trusted offset (spec §13.5).
pub(crate) fn verify_tx_root_path_at_offset(
    root: &Hash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
    entry: &TxRootEntry,
    trusted_start: u64,
) -> Result<(u64, u64, u64), &'static str> {
    let (start, end, block_total) =
        verify_tx_root_path(root, leaf_index, leaf_count, proof, entry)?;
    if start != trusted_start {
        return Err("trusted_offset_mismatch");
    }
    Ok((start, end, block_total))
}

#[derive(Clone, Copy)]
enum TxRootDirection {
    SiblingOnLeft,
    SiblingOnRight,
}

fn tx_root_directions(leaf_index: usize, leaf_count: usize, out: &mut Vec<TxRootDirection>) {
    if leaf_count == 1 {
        return;
    }
    let split = largest_power_of_two_less_than(leaf_count);
    if leaf_index < split {
        tx_root_directions(leaf_index, split, out);
        out.push(TxRootDirection::SiblingOnRight);
    } else {
        tx_root_directions(leaf_index - split, leaf_count - split, out);
        out.push(TxRootDirection::SiblingOnLeft);
    }
}

fn tx_chunk_width(entry: &TxRootEntry) -> Result<u64, &'static str> {
    if entry.chunk_size == 0 {
        return Err("chunk_size_zero");
    }
    if entry.data_size == 0 {
        return Err("data_size_zero");
    }
    Ok(entry.data_size / entry.chunk_size
        + u64::from(!entry.data_size.is_multiple_of(entry.chunk_size)))
}

fn tx_root_leaf(entry: &TxRootEntry, start: u64, end: u64) -> Hash {
    let entry_hash = tx_entry_hash(entry);
    let mut message = Vec::with_capacity(48);
    message.extend_from_slice(&entry_hash);
    message.extend_from_slice(&start.to_be_bytes());
    message.extend_from_slice(&end.to_be_bytes());
    tagged_hash(TX_ROOT_LEAF_TAG, &message)
}

/// Block-relative range of one reference entry.
pub(crate) fn tx_root_range(entries: &[TxRootEntry], entry_index: usize) -> (u64, u64, u64) {
    let leaves = tx_root_leaves(entries);
    let leaf = leaves[entry_index];
    (
        leaf.start,
        leaf.end,
        leaves.last().expect("non-empty leaves").end,
    )
}

#[derive(Clone, Copy)]
struct TxRootLeaf {
    hash: Hash,
    start: u64,
    end: u64,
}

fn tx_root_leaves(entries: &[TxRootEntry]) -> Vec<TxRootLeaf> {
    let mut start = 0_u64;
    entries
        .iter()
        .map(|entry| {
            let width = tx_chunk_width(entry).expect("vector entries have a chunk width");
            let end = start.checked_add(width).expect("vector total fits u64");
            let leaf = TxRootLeaf {
                hash: tx_root_leaf(entry, start, end),
                start,
                end,
            };
            start = end;
            leaf
        })
        .collect()
}

fn tx_entry_hash(entry: &TxRootEntry) -> Hash {
    let mut message = Vec::with_capacity(85);
    message.extend_from_slice(&entry.ledger_id.to_be_bytes());
    message.extend_from_slice(&entry.tx_id);
    message.extend_from_slice(&entry.data_root);
    message.extend_from_slice(&entry.data_size.to_be_bytes());
    message.extend_from_slice(&entry.prefix_size.to_be_bytes());
    message.push(entry.metadata_format);
    tagged_hash(TX_ENTRY_TAG, &message)
}

fn tx_root_subtree(leaves: &[TxRootLeaf]) -> Hash {
    if let [leaf] = leaves {
        return leaf.hash;
    }
    let split = largest_power_of_two_less_than(leaves.len());
    tx_root_node(
        &tx_root_subtree(&leaves[..split]),
        &tx_root_subtree(&leaves[split..]),
    )
}

fn append_tx_root_proof(leaves: &[TxRootLeaf], entry_index: usize, proof: &mut Vec<u8>) {
    if leaves.len() == 1 {
        return;
    }
    let split = largest_power_of_two_less_than(leaves.len());
    if entry_index < split {
        append_tx_root_proof(&leaves[..split], entry_index, proof);
        proof.extend_from_slice(&tx_root_subtree(&leaves[split..]));
    } else {
        append_tx_root_proof(&leaves[split..], entry_index - split, proof);
        proof.extend_from_slice(&tx_root_subtree(&leaves[..split]));
    }
}

fn tx_root_node(left: &Hash, right: &Hash) -> Hash {
    let mut message = Vec::with_capacity(64);
    message.extend_from_slice(left);
    message.extend_from_slice(right);
    tagged_hash(TX_ROOT_NODE_TAG, &message)
}

fn largest_power_of_two_less_than(value: usize) -> usize {
    assert!(value > 1);
    1_usize << (usize::BITS - (value - 1).leading_zeros() - 1)
}

/// Segment-leaf tagged hash (spec §3).
pub(crate) fn leaf(bytes: &[u8]) -> Hash {
    tagged_hash(LEAF_TAG, bytes)
}

/// Data-tree-node tagged hash (spec §3).
pub(crate) fn node(left: &Hash, right: &Hash) -> Hash {
    let mut message = Vec::with_capacity(2 * HASH_SIZE);
    message.extend_from_slice(left);
    message.extend_from_slice(right);
    tagged_hash(NODE_TAG, &message)
}

/// `empty(0) = leaf("")`, `empty(k) = node(empty(k−1), empty(k−1))` (spec §3).
pub(crate) fn empty(height: u32) -> Hash {
    if height == 0 {
        leaf(&[])
    } else {
        node(&empty(height - 1), &empty(height - 1))
    }
}

/// Chunk-key tagged hash (spec §3).
pub(crate) fn chunk_key(commitment: &Hash, chunk_index: u32) -> Hash {
    let mut message = Vec::with_capacity(36);
    message.extend_from_slice(commitment);
    message.extend_from_slice(&chunk_index.to_be_bytes());
    tagged_hash(CHUNK_KEY_TAG, &message)
}

/// Chunk-leaf tagged hash (spec §3, §4).
pub(crate) fn chunk_leaf(chunk_index: u32, chunk_root: &Hash) -> Hash {
    let mut message = Vec::with_capacity(36);
    message.extend_from_slice(&chunk_index.to_be_bytes());
    message.extend_from_slice(chunk_root);
    tagged_hash(CHUNK_LEAF_TAG, &message)
}

/// Noted-leaf tagged hash (spec §13).
pub(crate) fn noted_leaf(domain: &NotedDomain, value: &Hash, end: u64) -> Hash {
    let mut message = Vec::with_capacity(40);
    message.extend_from_slice(value);
    message.extend_from_slice(&end.to_be_bytes());
    tagged_hash(domain.leaf, &message)
}

/// Noted-node tagged hash (spec §13).
pub(crate) fn noted_node(domain: &NotedDomain, left: &Hash, right: &Hash, pivot: u64) -> Hash {
    let mut message = Vec::with_capacity(72);
    message.extend_from_slice(left);
    message.extend_from_slice(right);
    message.extend_from_slice(&pivot.to_be_bytes());
    tagged_hash(domain.node, &message)
}

/// Noted-tree root (spec §13). A count of 0 is 32 zero bytes, with no wrapper.
fn noted_count_root(domain: &NotedDomain, inner_root: &Hash, leaf_count: usize) -> Hash {
    if leaf_count == 0 {
        return [0; HASH_SIZE];
    }
    let leaf_count = u32::try_from(leaf_count).expect("vector leaf count fits u32");
    let mut message = Vec::with_capacity(36);
    message.extend_from_slice(inner_root);
    message.extend_from_slice(&leaf_count.to_be_bytes());
    tagged_hash(domain.count, &message)
}

/// Build the noted-tree root from `(value, size)` leaves (spec §13).
pub(crate) fn noted_root(domain: &NotedDomain, leaves: &[(Hash, u64)]) -> Hash {
    if leaves.is_empty() {
        return noted_count_root(domain, &[0; HASH_SIZE], 0);
    }
    let noted = noted_leaves(leaves);
    noted_count_root(domain, &noted_subtree(domain, &noted), noted.len())
}

/// Build one leaf-to-root noted proof (spec §13).
pub(crate) fn noted_proof(
    domain: &NotedDomain,
    leaves: &[(Hash, u64)],
    leaf_index: usize,
) -> Vec<u8> {
    let noted = noted_leaves(leaves);
    assert!(leaf_index < noted.len());
    let mut proof = Vec::new();
    append_noted_proof(domain, &noted, leaf_index, &mut proof);
    proof
}

/// Count root of a proof with the note rules skipped (spec §13).
///
/// The walk is the RFC 9162 inclusion walk. A verifier that skips the note
/// rules accepts this root. Only the rule check rejects the proof.
pub(crate) fn forged_noted_root(
    domain: &NotedDomain,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
) -> Hash {
    assert!(leaf_count > 0);
    assert!(leaf_index < leaf_count);
    assert!(proof.len().is_multiple_of(40) && proof.len() >= 40);
    let value = Hash::try_from(&proof[..HASH_SIZE]).expect("leaf value is one hash");
    let end = u64::from_be_bytes(proof[HASH_SIZE..40].try_into().expect("leaf end is u64"));
    let mut running = noted_leaf(domain, &value, end);
    let mut directions = Vec::new();
    noted_directions(leaf_index, leaf_count, &mut directions);
    let steps = proof[40..].chunks_exact(40);
    assert_eq!(steps.len(), directions.len());
    for (step, direction) in steps.zip(directions) {
        let sibling = Hash::try_from(&step[..HASH_SIZE]).expect("sibling is one hash");
        let pivot = u64::from_be_bytes(step[HASH_SIZE..].try_into().expect("pivot is u64"));
        running = match direction {
            NotedDirection::CurrentRight => noted_node(domain, &sibling, &running, pivot),
            NotedDirection::CurrentLeft => noted_node(domain, &running, &sibling, pivot),
        };
    }
    noted_count_root(domain, &running, leaf_count)
}

/// Check a noted proof with the rules in spec §13.
pub(crate) fn validate_noted(
    domain: &NotedDomain,
    root: &Hash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
) -> Result<(Hash, u64, u64), &'static str> {
    if u32::try_from(leaf_count).is_err() {
        return Err("LeafCountOutOfRange");
    }
    if leaf_count == 0 {
        if *root != noted_count_root(domain, &[0; HASH_SIZE], 0) {
            return Err("RootMismatch");
        }
        return Err("LeafIndexOutOfRange");
    }
    if leaf_index >= leaf_count {
        return Err("LeafIndexOutOfRange");
    }
    let mut directions = Vec::new();
    noted_directions(leaf_index, leaf_count, &mut directions);
    let expected = 40 * (directions.len() + 1);
    if proof.len() != expected {
        return Err("InvalidProofLength");
    }
    let value = Hash::try_from(&proof[..HASH_SIZE]).expect("leaf value is one hash");
    let end = u64::from_be_bytes(proof[HASH_SIZE..40].try_into().expect("leaf end is u64"));
    if end == 0 {
        return Err("InvalidLeafNote");
    }
    let mut running = noted_leaf(domain, &value, end);
    let mut start = None;
    let mut last_right = None;
    let mut last_left = None;
    for (step, direction) in proof[40..].chunks_exact(40).zip(directions) {
        let sibling = Hash::try_from(&step[..HASH_SIZE]).expect("sibling is one hash");
        let pivot = u64::from_be_bytes(step[HASH_SIZE..].try_into().expect("pivot is u64"));
        match direction {
            NotedDirection::CurrentRight => {
                if pivot == 0 || last_right.is_some_and(|previous| pivot >= previous) {
                    return Err("InvalidRightPivot");
                }
                start.get_or_insert(pivot);
                last_right = Some(pivot);
                running = noted_node(domain, &sibling, &running, pivot);
            }
            NotedDirection::CurrentLeft => {
                if last_left.map_or(pivot != end, |previous| pivot <= previous) || pivot == u64::MAX
                {
                    return Err("InvalidLeftPivot");
                }
                last_left = Some(pivot);
                running = noted_node(domain, &running, &sibling, pivot);
            }
        }
    }
    let start = start.unwrap_or(0);
    if start >= end {
        return Err("InvalidLeafNote");
    }
    if noted_count_root(domain, &running, leaf_count) != *root {
        return Err("RootMismatch");
    }
    Ok((value, start, end))
}

#[derive(Clone, Copy)]
struct NotedLeaf {
    value: Hash,
    end: u64,
}

fn noted_leaves(leaves: &[(Hash, u64)]) -> Vec<NotedLeaf> {
    assert!(!leaves.is_empty());
    let mut end = 0_u64;
    leaves
        .iter()
        .map(|(value, size)| {
            assert!(*size > 0);
            end = end.checked_add(*size).expect("vector end fits u64");
            NotedLeaf { value: *value, end }
        })
        .collect()
}

fn noted_subtree(domain: &NotedDomain, leaves: &[NotedLeaf]) -> Hash {
    if leaves.len() == 1 {
        return noted_leaf(domain, &leaves[0].value, leaves[0].end);
    }
    let split = largest_power_of_two_below(leaves.len());
    noted_node(
        domain,
        &noted_subtree(domain, &leaves[..split]),
        &noted_subtree(domain, &leaves[split..]),
        leaves[split - 1].end,
    )
}

fn append_noted_proof(
    domain: &NotedDomain,
    leaves: &[NotedLeaf],
    leaf_index: usize,
    proof: &mut Vec<u8>,
) {
    if leaves.len() == 1 {
        proof.extend_from_slice(&leaves[0].value);
        proof.extend_from_slice(&leaves[0].end.to_be_bytes());
        return;
    }
    let split = largest_power_of_two_below(leaves.len());
    if leaf_index < split {
        append_noted_proof(domain, &leaves[..split], leaf_index, proof);
        proof.extend_from_slice(&noted_subtree(domain, &leaves[split..]));
    } else {
        append_noted_proof(domain, &leaves[split..], leaf_index - split, proof);
        proof.extend_from_slice(&noted_subtree(domain, &leaves[..split]));
    }
    proof.extend_from_slice(&leaves[split - 1].end.to_be_bytes());
}

#[derive(Clone, Copy)]
enum NotedDirection {
    CurrentLeft,
    CurrentRight,
}

fn noted_directions(leaf_index: usize, leaf_count: usize, out: &mut Vec<NotedDirection>) {
    if leaf_count == 1 {
        return;
    }
    let split = largest_power_of_two_below(leaf_count);
    if leaf_index < split {
        noted_directions(leaf_index, split, out);
        out.push(NotedDirection::CurrentLeft);
    } else {
        noted_directions(leaf_index - split, leaf_count - split, out);
        out.push(NotedDirection::CurrentRight);
    }
}

/// Tagged hash of `signer ‖ bytes` (spec §12).
pub(super) fn ingress_segment_leaf(signer: &[u8; 20], bytes: &[u8]) -> Hash {
    let mut message = Vec::with_capacity(signer.len() + bytes.len());
    message.extend_from_slice(signer);
    message.extend_from_slice(bytes);
    tagged_hash(INGRESS_SEGMENT_TAG, &message)
}

/// Ingress-tree-node tagged hash (spec §3, §12).
fn ingress_node(left: &Hash, right: &Hash) -> Hash {
    let mut message = Vec::with_capacity(2 * HASH_SIZE);
    message.extend_from_slice(left);
    message.extend_from_slice(right);
    tagged_hash(INGRESS_NODE_TAG, &message)
}

/// Signer-bound empty subtree of height `k` (spec §12).
pub(super) fn ingress_empty(signer: &[u8; 20], height: u32) -> Hash {
    if height == 0 {
        ingress_segment_leaf(signer, &[])
    } else {
        let child = ingress_empty(signer, height - 1);
        ingress_node(&child, &child)
    }
}

/// Tagged hash of `be32(c) ‖ R_c^(S)` (spec §12).
fn ingress_chunk_leaf(chunk_index: u32, signer_chunk_root: &Hash) -> Hash {
    let mut message = Vec::with_capacity(36);
    message.extend_from_slice(&chunk_index.to_be_bytes());
    message.extend_from_slice(signer_chunk_root);
    tagged_hash(INGRESS_CHUNK_TAG, &message)
}

/// Perfect signer-bound chunk root with signer-bound empty tail leaves (spec §12).
pub(super) fn ingress_chunk_root(geometry: &Geometry, signer: &[u8; 20], bytes: &[u8]) -> Hash {
    let segment_size = usize::try_from(geometry.segment_size()).expect("segment size fits usize");
    let mut level = (0..geometry.segments_per_chunk)
        .map(|segment_index| {
            let start = usize::try_from(segment_index).expect("segment index fits") * segment_size;
            if start >= bytes.len() {
                ingress_empty(signer, 0)
            } else {
                let end = (start + segment_size).min(bytes.len());
                ingress_segment_leaf(signer, &bytes[start..end])
            }
        })
        .collect::<Vec<_>>();
    while level.len() > 1 {
        level = level
            .chunks_exact(2)
            .map(|pair| ingress_node(&pair[0], &pair[1]))
            .collect();
    }
    level[0]
}

/// Root of the range tree over signer-bound chunk leaves with absolute indexes (spec §12).
pub(crate) fn ingress_range_root(chunk_start: u32, signer_chunk_roots: &[Hash]) -> Hash {
    let leaves = (chunk_start..)
        .zip(signer_chunk_roots)
        .map(|(chunk_index, root)| ingress_chunk_leaf(chunk_index, root))
        .collect::<Vec<_>>();
    ingress_tree_root(&leaves)
}

/// Signer-bound ingress root over one absolute chunk range (spec §12).
///
/// The message is `range_root ‖ D ‖ S ‖ be32(start) ‖ be32(count)`.
pub(crate) fn ingress_root(
    geometry: &Geometry,
    commitment: &Hash,
    data_size: u64,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    data: &[u8],
) -> Hash {
    assert_eq!(
        u64::try_from(data.len()).expect("data length fits u64"),
        data_size
    );
    assert!(chunk_start < chunk_end && chunk_end <= geometry.chunk_count(data_size));
    let chunk_size = usize::try_from(geometry.chunk_size).expect("chunk size fits usize");
    let signer_chunk_roots = (chunk_start..chunk_end)
        .map(|chunk_index| {
            let start = usize::try_from(chunk_index).expect("chunk index fits") * chunk_size;
            let length = usize::try_from(geometry.chunk_len(data_size, chunk_index))
                .expect("chunk length fits usize");
            ingress_chunk_root(geometry, signer, &data[start..start + length])
        })
        .collect::<Vec<_>>();
    let mut message = Vec::with_capacity(92);
    message.extend_from_slice(&ingress_range_root(chunk_start, &signer_chunk_roots));
    message.extend_from_slice(commitment);
    message.extend_from_slice(signer);
    message.extend_from_slice(&chunk_start.to_be_bytes());
    message.extend_from_slice(&(chunk_end - chunk_start).to_be_bytes());
    tagged_hash(INGRESS_ROOT_TAG, &message)
}

fn ingress_tree_root(leaves: &[Hash]) -> Hash {
    assert!(!leaves.is_empty());
    if leaves.len() == 1 {
        return leaves[0];
    }
    let left_count = largest_power_of_two_below(leaves.len());
    ingress_node(
        &ingress_tree_root(&leaves[..left_count]),
        &ingress_tree_root(&leaves[left_count..]),
    )
}

/// `L_c = chunk_leaf(c, R_c)` for every chunk root, `c` its position from 0 (spec §4).
pub(crate) fn chunk_leaves(chunk_roots: &[Hash]) -> Vec<Hash> {
    chunk_roots
        .iter()
        .enumerate()
        .map(|(chunk_index, chunk_root)| {
            chunk_leaf(
                u32::try_from(chunk_index).expect("chunk index fits u32"),
                chunk_root,
            )
        })
        .collect()
}

/// The leaf of every segment of one chunk (spec §4).
///
/// A segment past the data is `leaf("") = empty(0)`. `1 ≤ len(bytes) ≤ chunk_size`.
pub(crate) fn segment_leaves(geometry: &Geometry, chunk_bytes: &[u8]) -> Vec<Hash> {
    assert!(!chunk_bytes.is_empty());
    assert!(chunk_bytes.len() as u64 <= geometry.chunk_size);
    let segment_size = usize::try_from(geometry.segment_size()).expect("segment size fits usize");
    (0..geometry.segments_per_chunk)
        .map(|segment_index| {
            let segment_start = usize::try_from(segment_index).expect("index fits") * segment_size;
            if segment_start >= chunk_bytes.len() {
                leaf(&[])
            } else {
                let segment_end = (segment_start + segment_size).min(chunk_bytes.len());
                leaf(&chunk_bytes[segment_start..segment_end])
            }
        })
        .collect()
}

/// The chunk root `R_c`: a perfect tree over the segment leaves, built level by level (spec §4).
pub(crate) fn chunk_root(geometry: &Geometry, chunk_bytes: &[u8]) -> Hash {
    let mut level = segment_leaves(geometry, chunk_bytes);
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| node(&pair[0], &pair[1]))
            .collect();
    }
    level[0]
}

/// Root of a perfect subtree over a power-of-two number of leaves (spec §4).
fn perfect_subtree_root(leaves: &[Hash]) -> Hash {
    assert!(leaves.len().is_power_of_two());
    if leaves.len() == 1 {
        leaves[0]
    } else {
        let (left_half, right_half) = leaves.split_at(leaves.len() / 2);
        node(
            &perfect_subtree_root(left_half),
            &perfect_subtree_root(right_half),
        )
    }
}

/// The largest power of two strictly below `count` (spec §4: `k`). `count > 1`.
fn largest_power_of_two_below(count: usize) -> usize {
    assert!(count > 1);
    let mut power = 1;
    while power * 2 < count {
        power *= 2;
    }
    power
}

/// `T(L[0..C])`: the chunk-level root over the chunk leaves (spec §4).
pub(crate) fn data_root(chunk_leaves: &[Hash]) -> Hash {
    assert!(!chunk_leaves.is_empty());
    if chunk_leaves.len() == 1 {
        return chunk_leaves[0];
    }
    let left_count = largest_power_of_two_below(chunk_leaves.len());
    node(
        &data_root(&chunk_leaves[..left_count]),
        &data_root(&chunk_leaves[left_count..]),
    )
}

/// Tagged hash of `data_root ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC)` (spec §3).
pub(crate) fn data_commitment(geometry: &Geometry, root: &Hash, data_size: u64) -> Hash {
    let segments_per_chunk = u16::try_from(geometry.segments_per_chunk)
        .expect("segments_per_chunk is at most 256 (spec §2)");
    let mut message = Vec::with_capacity(50);
    message.extend_from_slice(root);
    message.extend_from_slice(&data_size.to_be_bytes());
    message.extend_from_slice(&geometry.chunk_size.to_be_bytes());
    message.extend_from_slice(&segments_per_chunk.to_be_bytes());
    tagged_hash(COMMITMENT_TAG, &message)
}

/// `path(c, L[0..C])`: the sibling hashes of chunk `c`, leaf to root (spec §4).
pub(crate) fn path(chunk_index: usize, chunk_leaves: &[Hash]) -> Vec<Hash> {
    assert!(chunk_index < chunk_leaves.len());
    if chunk_leaves.len() == 1 {
        return Vec::new();
    }
    let left_count = largest_power_of_two_below(chunk_leaves.len());
    if chunk_index < left_count {
        let mut siblings = path(chunk_index, &chunk_leaves[..left_count]);
        siblings.push(data_root(&chunk_leaves[left_count..]));
        siblings
    } else {
        let mut siblings = path(chunk_index - left_count, &chunk_leaves[left_count..]);
        siblings.push(data_root(&chunk_leaves[..left_count]));
        siblings
    }
}

/// `depth(c, C)`: the chunk-level siblings in the proof of chunk `c` (spec §5). `c < C`.
pub(crate) fn depth(mut chunk_index: u32, mut chunk_count: u32) -> u32 {
    assert!(chunk_index < chunk_count);
    let mut chunk_level_steps = 0;
    while chunk_count > 1 {
        let left_count = largest_power_of_two_below(chunk_count as usize) as u32;
        if chunk_index < left_count {
            return chunk_level_steps + 1 + left_count.trailing_zeros();
        }
        chunk_index -= left_count;
        chunk_count -= left_count;
        chunk_level_steps += 1;
    }
    chunk_level_steps
}

/// `rightmost_chunk(n) = C − 1` (spec §5).
pub(crate) fn rightmost_chunk(geometry: &Geometry, data_size: u64) -> u32 {
    geometry.chunk_count(data_size) - 1
}

/// `rightmost_segment(n) = (C − 1, s_last − 1)` (spec §5).
///
/// `s_last = ceil(chunk_len(n, C − 1) / segment_size)`.
pub(crate) fn rightmost_segment(geometry: &Geometry, data_size: u64) -> (u32, u32) {
    let chunk_index = rightmost_chunk(geometry, data_size);
    let last_data_segment_count = geometry
        .chunk_len(data_size, chunk_index)
        .div_ceil(geometry.segment_size());
    let segment_index = u32::try_from(last_data_segment_count - 1).expect("segment index fits u32");
    (chunk_index, segment_index)
}

fn concatenate(hashes: &[Hash]) -> Vec<u8> {
    hashes.concat()
}

/// `be32(c) ‖ R_c` (spec §5).
fn chunk_root_item(chunk_index: u32, chunk_root: &Hash) -> Vec<u8> {
    let mut item = chunk_index.to_be_bytes().to_vec();
    item.extend_from_slice(chunk_root);
    item
}

/// Chunk path: `be32(c) ‖ R_c ‖ path(c)` (spec §5).
pub(crate) fn chunk_proof(chunk_roots: &[Hash], chunk_index: u32) -> Vec<u8> {
    let index = usize::try_from(chunk_index).expect("index fits");
    let mut proof = chunk_root_item(chunk_index, &chunk_roots[index]);
    proof.extend(concatenate(&path(index, &chunk_leaves(chunk_roots))));
    proof
}

/// First segment of the sibling subtree at `level`: `((j >> level) ^ 1) << level` (spec §5).
fn sibling_subtree_start(segment_index: u32, level: u32) -> u32 {
    ((segment_index >> level) ^ 1) << level
}

/// The `h` in-chunk siblings of segment `j`, level 0 first (spec §4, §5).
pub(crate) fn in_chunk_siblings(
    geometry: &Geometry,
    chunk_bytes: &[u8],
    segment_index: u32,
) -> Vec<Hash> {
    let leaves = segment_leaves(geometry, chunk_bytes);
    (0..geometry.subtree_height())
        .map(|level| {
            let start = usize::try_from(sibling_subtree_start(segment_index, level))
                .expect("start fits usize");
            let width = 1_usize << level;
            perfect_subtree_root(&leaves[start..start + width])
        })
        .collect()
}

/// Single-segment proof: `be16(s)`, the in-chunk siblings, then the chunk path (spec §5).
///
/// The climb does not read `be16(s)`. Direction bits come from the checked `(c, s)`.
pub(crate) fn segment_proof(
    geometry: &Geometry,
    chunk_roots: &[Hash],
    chunk_index: u32,
    segment_index: u32,
    chunk_bytes: &[u8],
) -> Vec<u8> {
    let embedded = u16::try_from(segment_index)
        .expect("segment_index < segments_per_chunk <= 256, so it fits u16");
    let mut proof = embedded.to_be_bytes().to_vec();
    proof.extend(concatenate(&in_chunk_siblings(
        geometry,
        chunk_bytes,
        segment_index,
    )));
    proof.extend(chunk_proof(chunk_roots, chunk_index));
    proof
}

/// Segment range proof: in-chunk boundary hashes, `be32(k) ‖ R_k` for each
/// covered chunk, then the chunk-level boundary hashes (spec §5).
pub(crate) fn segment_range_proof(
    geometry: &Geometry,
    data_size: u64,
    chunk_roots: &[Hash],
    first_segment: u64,
    segment_count: u64,
    data: &[u8],
) -> Vec<u8> {
    let per_chunk = u64::from(geometry.segments_per_chunk);
    let end_segment = first_segment + segment_count;
    let first_chunk = u32::try_from(first_segment / per_chunk).expect("chunk index fits");
    let last_chunk = u32::try_from((end_segment - 1) / per_chunk).expect("chunk index fits");
    let mut hashes = Vec::new();
    for chunk_index in first_chunk..=last_chunk {
        let chunk_start = usize::try_from(u64::from(chunk_index) * geometry.chunk_size).unwrap();
        let chunk_length = usize::try_from(geometry.chunk_len(data_size, chunk_index)).unwrap();
        let leaves = segment_leaves(geometry, &data[chunk_start..chunk_start + chunk_length]);
        let global_start = u64::from(chunk_index) * per_chunk;
        let local_start = u32::try_from(first_segment.max(global_start) - global_start).unwrap();
        let local_end =
            u32::try_from(end_segment.min(global_start + per_chunk) - global_start).unwrap();
        hashes.extend(boundary_hashes(&leaves, local_start, local_end));
    }
    let mut proof = concatenate(&hashes);
    for chunk_index in first_chunk..=last_chunk {
        let index = usize::try_from(chunk_index).expect("index fits");
        proof.extend(chunk_root_item(chunk_index, &chunk_roots[index]));
    }
    proof.extend(concatenate(&boundary_hashes(
        &chunk_leaves(chunk_roots),
        first_chunk,
        last_chunk + 1,
    )));
    proof
}

fn boundary_hashes(leaves: &[Hash], mut start: u32, mut end: u32) -> Vec<Hash> {
    let mut layer = leaves.to_vec();
    let mut hashes = Vec::new();
    while layer.len() > 1 {
        let width = u32::try_from(layer.len()).expect("layer width fits u32");
        if start % 2 == 1 {
            hashes.push(layer[usize::try_from(start - 1).unwrap()]);
        }
        if end % 2 == 1 && end < width {
            hashes.push(layer[usize::try_from(end).unwrap()]);
        }
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        let mut pairs = layer.chunks_exact(2);
        for pair in &mut pairs {
            next.push(node(&pair[0], &pair[1]));
        }
        if let Some(tail) = pairs.remainder().first() {
            next.push(*tail);
        }
        layer = next;
        start /= 2;
        end = end.div_ceil(2);
    }
    hashes
}

/// Split a proof of `32 × k` bytes into its `k` hashes. The caller checked the length.
fn proof_hashes(proof: &[u8]) -> Vec<Hash> {
    proof
        .chunks_exact(HASH_SIZE)
        .map(|hash| Hash::try_from(hash).expect("chunks_exact yields whole hashes"))
        .collect()
}

/// `climb(r, c, C, hashes)`: the RFC 9162 §2.1.3.2 inclusion walk with `node()` (spec §5).
fn climb(
    start_hash: Hash,
    chunk_index: u32,
    chunk_count: u32,
    hashes: &[Hash],
) -> Result<Hash, Rejection> {
    let mut running_hash = start_hash;
    // The RFC names these `fn` and `sn`.
    let mut node_index = chunk_index;
    let mut last_index = chunk_count - 1;
    for sibling in hashes {
        if last_index == 0 {
            // Proof too long.
            return Err(Rejection::ProofLength);
        }
        if node_index % 2 == 1 || node_index == last_index {
            running_hash = node(sibling, &running_hash);
            while node_index.is_multiple_of(2) && node_index != 0 {
                node_index >>= 1;
                last_index >>= 1;
            }
        } else {
            running_hash = node(&running_hash, sibling);
        }
        node_index >>= 1;
        last_index >>= 1;
    }
    if last_index != 0 {
        // Proof too short.
        return Err(Rejection::ProofLength);
    }
    Ok(running_hash)
}

/// `1 ≤ n ≤ max`, then `C`, then `c < C` (spec §5). Returns `C`.
fn require_chunk_in_range(
    geometry: &Geometry,
    data_size: u64,
    chunk_index: u32,
) -> Result<u32, Rejection> {
    if !(1..=geometry.max_data_size()).contains(&data_size) {
        return Err(Rejection::Range);
    }
    let chunk_count = geometry.chunk_count(data_size);
    if chunk_index >= chunk_count {
        return Err(Rejection::Range);
    }
    Ok(chunk_count)
}

/// Bytes of `be32(c) ‖ R_c` (spec §5).
pub(crate) const CHUNK_ROOT_ITEM_SIZE: usize = 4 + HASH_SIZE;

/// Read `be32(c) ‖ R_c` at `offset` and require `c` to be the expected index (spec §5).
fn read_chunk_root_item(proof: &[u8], offset: usize, chunk_index: u32) -> Result<Hash, Rejection> {
    let root_start = offset + 4;
    if proof[offset..root_start] != chunk_index.to_be_bytes() {
        return Err(Rejection::ChunkIndex);
    }
    Ok(Hash::try_from(&proof[root_start..root_start + HASH_SIZE]).expect("one hash"))
}

/// `verify_chunk_root(G, D, n, c, path)` in the exact spec §5 order.
pub(crate) fn verify_chunk_root(
    geometry: &Geometry,
    commitment: &Hash,
    data_size: u64,
    chunk_index: u32,
    path: &[u8],
) -> Result<Hash, Rejection> {
    let chunk_count = require_chunk_in_range(geometry, data_size, chunk_index)?;
    let sibling_count = depth(chunk_index, chunk_count) as usize;
    if path.len() != CHUNK_ROOT_ITEM_SIZE + HASH_SIZE * sibling_count {
        return Err(Rejection::ProofLength);
    }
    let root_of_chunk = read_chunk_root_item(path, 0, chunk_index)?;
    let root = climb(
        chunk_leaf(chunk_index, &root_of_chunk),
        chunk_index,
        chunk_count,
        &proof_hashes(&path[CHUNK_ROOT_ITEM_SIZE..]),
    )?;
    if data_commitment(geometry, &root, data_size) == *commitment {
        Ok(root_of_chunk)
    } else {
        Err(Rejection::Commitment)
    }
}

/// Chunk-range part: `be32(a) ‖ R_a ‖ ... ‖ be32(z) ‖ R_z ‖` the boundary hashes of `[a, z + 1)` (spec §5).
pub(crate) fn chunk_root_range_part(
    chunk_roots: &[Hash],
    first_chunk: u32,
    chunk_count: u32,
) -> Vec<u8> {
    let end = first_chunk + chunk_count;
    let mut part = Vec::new();
    for chunk_index in first_chunk..end {
        let index = usize::try_from(chunk_index).expect("index fits");
        part.extend(chunk_root_item(chunk_index, &chunk_roots[index]));
    }
    part.extend(concatenate(&boundary_hashes(
        &chunk_leaves(chunk_roots),
        first_chunk,
        end,
    )));
    part
}

/// `verify_chunk_root_range(G, D, n, a, count, part)` in the exact spec §5 order.
pub(crate) fn verify_chunk_root_range(
    geometry: &Geometry,
    commitment: &Hash,
    data_size: u64,
    first_chunk: u32,
    chunk_count: u32,
    part: &[u8],
) -> Result<Vec<Hash>, Rejection> {
    if !(1..=geometry.max_data_size()).contains(&data_size) {
        return Err(Rejection::Range);
    }
    if chunk_count == 0 {
        return Err(Rejection::Range);
    }
    let tree_chunk_count = geometry.chunk_count(data_size);
    let Some(end) = first_chunk.checked_add(chunk_count) else {
        return Err(Rejection::Range);
    };
    if end > tree_chunk_count {
        return Err(Rejection::Range);
    }
    let items_len = CHUNK_ROOT_ITEM_SIZE * usize::try_from(chunk_count).expect("count fits usize");
    let expected_len =
        items_len + HASH_SIZE * boundary_hash_count(first_chunk, end, tree_chunk_count);
    if part.len() != expected_len {
        return Err(Rejection::ProofLength);
    }
    let mut roots = Vec::with_capacity(usize::try_from(chunk_count).expect("count fits usize"));
    for index in 0..chunk_count {
        let chunk_index = first_chunk + index;
        let offset = CHUNK_ROOT_ITEM_SIZE * usize::try_from(index).expect("index fits usize");
        roots.push(read_chunk_root_item(part, offset, chunk_index)?);
    }
    let leaves = (first_chunk..)
        .zip(&roots)
        .map(|(chunk_index, root)| chunk_leaf(chunk_index, root))
        .collect();
    let boundary = proof_hashes(&part[items_len..]);
    let mut cursor = BoundaryCursor::new(&boundary);
    let root = climb_interval(
        leaves,
        first_chunk,
        end,
        tree_chunk_count,
        None,
        &mut cursor,
    )?;
    if !cursor.is_empty() {
        return Err(Rejection::Commitment);
    }
    if data_commitment(geometry, &root, data_size) != *commitment {
        return Err(Rejection::Commitment);
    }
    Ok(roots)
}

/// `verify_chunk(G, D, n, c, bytes, path)` in the exact spec §5 order.
pub(crate) fn verify_chunk(
    geometry: &Geometry,
    commitment: &Hash,
    data_size: u64,
    chunk_index: u32,
    bytes: &[u8],
    path: &[u8],
) -> Result<(), Rejection> {
    require_chunk_in_range(geometry, data_size, chunk_index)?;
    if bytes.len() as u64 != geometry.chunk_len(data_size, chunk_index) {
        return Err(Rejection::ByteLength);
    }
    let proven = verify_chunk_root(geometry, commitment, data_size, chunk_index, path)?;
    if chunk_root(geometry, bytes) == proven {
        Ok(())
    } else {
        Err(Rejection::ChunkRoot)
    }
}

/// `verify_segment(G, D, n, c, j, bytes, proof)` in the exact spec §5 order.
pub(crate) fn verify_segment(
    geometry: &Geometry,
    commitment: &Hash,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), Rejection> {
    let chunk_count = require_chunk_in_range(geometry, data_size, chunk_index)?;
    if segment_index >= geometry.segments_per_chunk {
        return Err(Rejection::Range);
    }
    if bytes.len() as u64 != geometry.segment_len(data_size, chunk_index, segment_index) {
        return Err(Rejection::ByteLength);
    }
    let subtree_height = geometry.subtree_height();
    let in_chunk_length = HASH_SIZE * subtree_height as usize;
    let path_length = CHUNK_ROOT_ITEM_SIZE + HASH_SIZE * depth(chunk_index, chunk_count) as usize;
    if proof.len() != SEGMENT_INDEX_LEN + in_chunk_length + path_length {
        return Err(Rejection::ProofLength);
    }
    let embedded = u32::from(u16::from_be_bytes(
        proof[..SEGMENT_INDEX_LEN]
            .try_into()
            .expect("the length check proved be16(s) is present"),
    ));
    if embedded >= geometry.segments_per_chunk {
        return Err(Rejection::Range);
    }
    if embedded != segment_index {
        return Err(Rejection::SegmentIndex);
    }
    let siblings_at = SEGMENT_INDEX_LEN;
    let chunk_path_at = SEGMENT_INDEX_LEN + in_chunk_length;
    let proven = verify_chunk_root(
        geometry,
        commitment,
        data_size,
        chunk_index,
        &proof[chunk_path_at..],
    )?;
    let siblings = proof_hashes(&proof[siblings_at..chunk_path_at]);
    // `s`: a segment at or past this index is empty.
    let data_segment_count = geometry
        .chunk_len(data_size, chunk_index)
        .div_ceil(geometry.segment_size());
    let mut running_hash = leaf(bytes);
    let mut position = segment_index;
    for level in 0..subtree_height {
        let sibling = &siblings[level as usize];
        let start = sibling_subtree_start(segment_index, level);
        if u64::from(start) >= data_segment_count && *sibling != empty(level) {
            return Err(Rejection::Commitment);
        }
        running_hash = if position.is_multiple_of(2) {
            node(&running_hash, sibling)
        } else {
            node(sibling, &running_hash)
        };
        position >>= 1;
    }
    if running_hash == proven {
        Ok(())
    } else {
        Err(Rejection::ChunkRoot)
    }
}

/// `verify_segment_range(G, D, n, first, bytes, proof)` in spec §5 order.
pub(crate) fn verify_segment_range(
    geometry: &Geometry,
    commitment: &Hash,
    data_size: u64,
    first_segment: u64,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), Rejection> {
    if !(1..=geometry.max_data_size()).contains(&data_size) {
        return Err(Rejection::Range);
    }
    let actual = u64::try_from(bytes.len()).expect("slice length fits u64");
    let segment_count = if actual == 0 {
        0
    } else {
        actual.div_ceil(geometry.segment_size())
    };
    let data_segment_count = data_size.div_ceil(geometry.segment_size());
    let Some(end_segment) = first_segment.checked_add(segment_count) else {
        return Err(Rejection::Range);
    };
    if segment_count == 0 || first_segment >= data_segment_count || end_segment > data_segment_count
    {
        return Err(Rejection::Range);
    }
    let start_byte = first_segment
        .checked_mul(geometry.segment_size())
        .ok_or(Rejection::Range)?;
    let end_byte = end_segment
        .checked_mul(geometry.segment_size())
        .ok_or(Rejection::Range)?
        .min(data_size);
    if actual != end_byte - start_byte {
        return Err(Rejection::ByteLength);
    }

    let chunk_count = geometry.chunk_count(data_size);
    let per_chunk = u64::from(geometry.segments_per_chunk);
    let first_chunk = u32::try_from(first_segment / per_chunk).expect("chunk index fits");
    let last_chunk = u32::try_from((end_segment - 1) / per_chunk).expect("chunk index fits");
    let mut in_chunk_hash_count = 0_usize;
    for chunk_index in first_chunk..=last_chunk {
        let chunk_start = u64::from(chunk_index) * per_chunk;
        let local_start = u32::try_from(first_segment.max(chunk_start) - chunk_start).unwrap();
        let local_end =
            u32::try_from(end_segment.min(chunk_start + per_chunk) - chunk_start).unwrap();
        in_chunk_hash_count +=
            boundary_hash_count(local_start, local_end, geometry.segments_per_chunk);
    }
    let in_chunk_length = HASH_SIZE * in_chunk_hash_count;
    let covered_chunks = (last_chunk - first_chunk + 1) as usize;
    let items_end = in_chunk_length + CHUNK_ROOT_ITEM_SIZE * covered_chunks;
    let chunk_level_count = boundary_hash_count(first_chunk, last_chunk + 1, chunk_count);
    if proof.len() != items_end + HASH_SIZE * chunk_level_count {
        return Err(Rejection::ProofLength);
    }

    // The chunk-range part comes first: no data byte is hashed under a bad part.
    let mut proven_roots = Vec::new();
    for chunk_index in first_chunk..=last_chunk {
        let offset = in_chunk_length + CHUNK_ROOT_ITEM_SIZE * proven_roots.len();
        proven_roots.push(read_chunk_root_item(proof, offset, chunk_index)?);
    }
    let leaves = (first_chunk..)
        .zip(&proven_roots)
        .map(|(chunk_index, root)| chunk_leaf(chunk_index, root))
        .collect();
    let chunk_level_hashes = proof_hashes(&proof[items_end..]);
    let root = climb_interval(
        leaves,
        first_chunk,
        last_chunk + 1,
        chunk_count,
        None,
        &mut BoundaryCursor::new(&chunk_level_hashes),
    )?;
    if data_commitment(geometry, &root, data_size) != *commitment {
        return Err(Rejection::Commitment);
    }

    let in_chunk_hashes = proof_hashes(&proof[..in_chunk_length]);
    let mut cursor = BoundaryCursor::new(&in_chunk_hashes);
    let mut byte_offset = 0_usize;
    for (chunk_index, proven) in (first_chunk..=last_chunk).zip(&proven_roots) {
        let chunk_start = u64::from(chunk_index) * per_chunk;
        let local_start = u32::try_from(first_segment.max(chunk_start) - chunk_start).unwrap();
        let local_end =
            u32::try_from(end_segment.min(chunk_start + per_chunk) - chunk_start).unwrap();
        let mut nodes = Vec::new();
        for segment_index in local_start..local_end {
            let length =
                usize::try_from(geometry.segment_len(data_size, chunk_index, segment_index))
                    .expect("segment length fits usize");
            let end = byte_offset + length;
            nodes.push(leaf(&bytes[byte_offset..end]));
            byte_offset = end;
        }
        let data_segments = u32::try_from(
            geometry
                .chunk_len(data_size, chunk_index)
                .div_ceil(geometry.segment_size()),
        )
        .expect("data segments fit u32");
        let root = climb_interval(
            nodes,
            local_start,
            local_end,
            geometry.segments_per_chunk,
            Some(data_segments),
            &mut cursor,
        )?;
        if root != *proven {
            return Err(Rejection::ChunkRoot);
        }
    }
    assert!(cursor.is_empty(), "the proof length fixes the hash count");
    Ok(())
}

fn boundary_hash_count(mut start: u32, mut end: u32, mut width: u32) -> usize {
    let mut count = 0;
    while width > 1 {
        if start % 2 == 1 {
            count += 1;
        }
        if end % 2 == 1 && end < width {
            count += 1;
        }
        start /= 2;
        end = end.div_ceil(2);
        width = width.div_ceil(2);
    }
    count
}

struct BoundaryCursor<'a> {
    hashes: &'a [Hash],
    offset: usize,
}

impl<'a> BoundaryCursor<'a> {
    fn new(hashes: &'a [Hash]) -> Self {
        Self { hashes, offset: 0 }
    }

    fn next(&mut self) -> Result<Hash, Rejection> {
        let hash = self
            .hashes
            .get(self.offset)
            .copied()
            .ok_or(Rejection::Commitment)?;
        self.offset += 1;
        Ok(hash)
    }

    fn is_empty(&self) -> bool {
        self.offset == self.hashes.len()
    }
}

fn climb_interval(
    mut nodes: Vec<Hash>,
    mut start: u32,
    mut end: u32,
    mut width: u32,
    data_segments: Option<u32>,
    proof: &mut BoundaryCursor<'_>,
) -> Result<Hash, Rejection> {
    let mut level = 0_u32;
    while width > 1 {
        if start % 2 == 1 {
            let sibling_index = start - 1;
            let sibling = checked_boundary(proof, sibling_index, level, data_segments)?;
            nodes.insert(0, sibling);
            start -= 1;
        }
        if end % 2 == 1 && end < width {
            let sibling = checked_boundary(proof, end, level, data_segments)?;
            nodes.push(sibling);
            end += 1;
        }
        let mut parents = Vec::with_capacity(nodes.len().div_ceil(2));
        let mut pairs = nodes.chunks_exact(2);
        for pair in &mut pairs {
            parents.push(node(&pair[0], &pair[1]));
        }
        if let Some(carried) = pairs.remainder().first() {
            parents.push(*carried);
        }
        nodes = parents;
        start /= 2;
        end = end.div_ceil(2);
        width = width.div_ceil(2);
        level += 1;
    }
    if nodes.len() == 1 {
        Ok(nodes[0])
    } else {
        Err(Rejection::Commitment)
    }
}

fn checked_boundary(
    proof: &mut BoundaryCursor<'_>,
    node_index: u32,
    level: u32,
    data_segments: Option<u32>,
) -> Result<Hash, Rejection> {
    let sibling = proof.next()?;
    if let Some(data_segments) = data_segments {
        let subtree_start = node_index.checked_shl(level).ok_or(Rejection::Commitment)?;
        if subtree_start >= data_segments && sibling != empty(level) {
            return Err(Rejection::Commitment);
        }
    }
    Ok(sibling)
}
