//! Validates merkle tree proofs for Irys transaction data and proof chunks

use crate::Base64;
use crate::H256;
use crate::IrysAddress;
use crate::TxChunkOffset;
use borsh::BorshDeserialize as _;
use borsh_derive::BorshDeserialize;
use eyre::Error;
use eyre::OptionExt as _;
use eyre::eyre;
use sha2::{Digest as _, Sha256};
use tracing::debug;

/// Single struct used for original data chunks (Leaves) and branch nodes (hashes of pairs of child nodes).
#[derive(Debug, PartialEq, Clone)]
pub struct Node {
    pub id: [u8; HASH_SIZE],
    pub data_hash: Option<[u8; HASH_SIZE]>,
    pub min_byte_range: usize,
    pub max_byte_range: usize,
    pub left_child: Option<Box<Self>>,
    pub right_child: Option<Box<Self>>,
}

/// Minimal in-memory representation of a miner-specific ingress Merkle leaf.
/// Persisted compact state stores only the ingress data hash; callers derive
/// this identity and boundary from that hash and authoritative transaction
/// metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngressMerkleLeaf {
    pub id: H256,
    pub max_byte_range: u64,
}

#[derive(Debug, Clone, Copy)]
struct IngressMerklePeak {
    id: [u8; HASH_SIZE],
    min_byte_range: usize,
    max_byte_range: usize,
}

/// Incrementally builds an ingress Merkle root without retaining its leaves.
#[derive(Debug, Default)]
pub struct IngressMerkleHasher {
    peaks: [Option<IngressMerklePeak>; 32],
    leaf_count: u32,
    last_max_byte_range: usize,
}

impl IngressMerkleHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, leaf: IngressMerkleLeaf) -> Result<(), Error> {
        let max_byte_range: usize = leaf
            .max_byte_range
            .try_into()
            .map_err(|_| eyre!("ingress leaf byte range exceeds usize"))?;
        eyre::ensure!(
            max_byte_range > self.last_max_byte_range,
            "ingress leaf boundaries must be strictly increasing: {} then {}",
            self.last_max_byte_range,
            max_byte_range
        );
        let next_count = self
            .leaf_count
            .checked_add(1)
            .ok_or_else(|| eyre!("ingress Merkle tree exceeds u32 leaves"))?;
        let mut peak = IngressMerklePeak {
            id: leaf.id.0,
            min_byte_range: self.last_max_byte_range,
            max_byte_range,
        };
        let mut level = 0_usize;
        while let Some(left) = self.peaks[level].take() {
            peak = merge_ingress_peaks(left, peak);
            level += 1;
            eyre::ensure!(level < self.peaks.len(), "ingress Merkle tree is too large");
        }
        self.peaks[level] = Some(peak);
        self.leaf_count = next_count;
        self.last_max_byte_range = max_byte_range;
        Ok(())
    }

    pub fn finish(self) -> Result<Node, Error> {
        eyre::ensure!(self.leaf_count > 0, "At least one data node is required");
        let peak = self
            .peaks
            .into_iter()
            .flatten()
            .reduce(|right, left| merge_ingress_peaks(left, right))
            .expect("a non-empty frontier has a peak");
        Ok(Node {
            id: peak.id,
            data_hash: None,
            min_byte_range: peak.min_byte_range,
            max_byte_range: peak.max_byte_range,
            left_child: None,
            right_child: None,
        })
    }
}

fn merge_ingress_peaks(left: IngressMerklePeak, right: IngressMerklePeak) -> IngressMerklePeak {
    let pivot_note = left.max_byte_range.to_note_vec();
    IngressMerklePeak {
        id: hash_all_sha256(vec![&left.id, &right.id, &pivot_note]),
        min_byte_range: left.min_byte_range,
        max_byte_range: right.max_byte_range,
    }
}

/// Returns the exact transaction-relative byte range assigned to a chunk
/// position under the protocol's fixed-size chunking rule.
pub fn expected_chunk_byte_range(
    tx_offset: TxChunkOffset,
    data_size: u64,
    chunk_size: u64,
) -> Result<(u64, u64), Error> {
    eyre::ensure!(data_size > 0, "data size must be non-zero");
    eyre::ensure!(chunk_size > 0, "chunk size must be non-zero");
    let min = u64::from(*tx_offset)
        .checked_mul(chunk_size)
        .ok_or_else(|| eyre!("chunk byte range overflow"))?;
    eyre::ensure!(min < data_size, "chunk offset is past the data size");
    let max = min
        .checked_add(chunk_size)
        .ok_or_else(|| eyre!("chunk byte range overflow"))?
        .min(data_size);
    Ok((min, max))
}

/// Check that an unpacked chunk is self-consistent: its data path opens
/// chunk `tx_offset` of the commitment its own `data_tree_root` and
/// `data_size` give under `geometry`. Ingress can return `Ok` without this
/// check (a recent-chunk hit keys only the chunk key, not the body), so
/// peer-supplied bodies must pass it first.
///
/// The commitment comes from the chunk message, so a pass is only a filter:
/// an anchored check against a signature-checked header must follow before
/// the chunk is trusted.
pub fn validate_unpacked_chunk(
    chunk: &crate::UnpackedChunk,
    geometry: &crate::data_tree::Geometry,
) -> eyre::Result<()> {
    crate::data_tree::verify_data_chunk(
        geometry,
        chunk.data_commitment(geometry),
        chunk.data_size,
        chunk.tx_offset,
        &chunk.bytes.0,
        &chunk.data_path.0,
    )
    .map_err(|error| eyre!("peer chunk failed verification: {error}"))
}

/// Concatenated ids and max byte ranges for full set of nodes for an original data chunk, starting with the root.
#[derive(Debug, PartialEq, Clone)]
pub struct Proof {
    pub last_byte_index: usize,
    pub proof: Vec<u8>,
}
/// Populated with data from deserialized [`Proof`] for original data chunk (Leaf [`Node`]).
#[repr(C)]
#[derive(BorshDeserialize, Debug, PartialEq, Clone)]
pub struct LeafProof {
    data_hash: [u8; HASH_SIZE],
    notepad: [u8; NOTE_SIZE - 8],
    offset: [u8; 8],
}

/// Populated with data from deserialized [`Proof`] for branch [`Node`] (hash of pair of child nodes).
#[derive(BorshDeserialize, Debug, PartialEq, Clone)]
pub struct BranchProof {
    left_id: [u8; HASH_SIZE],
    right_id: [u8; HASH_SIZE],
    notepad: [u8; NOTE_SIZE - 8],
    offset: [u8; 8],
}

/// Includes methods to deserialize [`Proof`]s.
pub trait ProofDeserialize<T> {
    fn try_from_proof_slice(slice: &[u8]) -> Result<T, Error>;
    fn offset(&self) -> usize;
    fn hash(&self) -> Option<[u8; HASH_SIZE]>;
}

impl ProofDeserialize<Self> for LeafProof {
    fn try_from_proof_slice(slice: &[u8]) -> Result<Self, Error> {
        let proof = Self::try_from_slice(slice)?;
        Ok(proof)
    }
    fn offset(&self) -> usize {
        usize::from_be_bytes(self.offset)
    }

    fn hash(&self) -> Option<[u8; HASH_SIZE]> {
        Some(self.data_hash)
    }
}

impl ProofDeserialize<Self> for BranchProof {
    fn try_from_proof_slice(slice: &[u8]) -> Result<Self, Error> {
        let proof = Self::try_from_slice(slice)?;
        Ok(proof)
    }
    fn offset(&self) -> usize {
        usize::from_be_bytes(self.offset)
    }
    fn hash(&self) -> Option<[u8; HASH_SIZE]> {
        None
    }
}

pub const HASH_SIZE: usize = 32;
const NOTE_SIZE: usize = 32;

/// Includes a function to convert a number to a Vec of 32 bytes per spec.
pub trait Helpers<T> {
    fn to_note_vec(&self) -> Vec<u8>;
}

impl Helpers<Self> for usize {
    fn to_note_vec(&self) -> Vec<u8> {
        let mut note = vec![0; NOTE_SIZE - 8];
        note.extend((*self as u64).to_be_bytes());
        note
    }
}

#[derive(Debug)]
pub struct ValidatePathResult {
    pub leaf_hash: [u8; HASH_SIZE],
    pub min_byte_range: u128,
    pub max_byte_range: u128,
    pub is_rightmost_chunk: bool,
}

pub fn get_leaf_proof(path_buff: &Base64) -> Result<LeafProof, Error> {
    // Basic size checks to avoid underflow and malformed proofs
    let total_len = path_buff.len();
    let leaf_len = HASH_SIZE + NOTE_SIZE;
    eyre::ensure!(total_len >= leaf_len, "Invalid proof: too short");
    let (_, leaf) = path_buff.split_at(total_len - leaf_len);
    let leaf_proof = LeafProof::try_from_proof_slice(leaf)?;
    Ok(leaf_proof)
}

const LEAF_PROOF_LEN: usize = HASH_SIZE + NOTE_SIZE;
const BRANCH_PROOF_LEN: usize = HASH_SIZE * 2 + NOTE_SIZE;

/// A proof buffer that fails here is invalid for every target. Returns the
/// length of the branch section, which precedes the leaf.
///
/// Size and alignment only. Hash and range checks stay in [`validate_path`],
/// because those depend on the target byte.
pub fn ensure_proof_layout(path_buff: &[u8]) -> Result<usize, Error> {
    let branches_len = path_buff
        .len()
        .checked_sub(LEAF_PROOF_LEN)
        .ok_or_else(|| eyre!("Invalid proof: too short"))?;
    eyre::ensure!(
        branches_len.is_multiple_of(BRANCH_PROOF_LEN),
        "Invalid proof: misaligned branch length"
    );
    Ok(branches_len)
}

pub fn validate_path(
    root_hash: [u8; HASH_SIZE],
    path_buff: &Base64,
    target_byte_position: u128,
) -> Result<ValidatePathResult, Error> {
    let branches_len = ensure_proof_layout(&path_buff.0)?;

    // Split proof into branches and leaf. Leaf is the final proof and branches
    // are ordered from root to leaf.
    let (branches, leaf) = path_buff.split_at(branches_len);

    // Deserialize proof.
    let branch_proofs: Vec<BranchProof> = branches
        .chunks(BRANCH_PROOF_LEN)
        .map(BranchProof::try_from_proof_slice)
        .collect::<Result<Vec<_>, _>>()?;
    let leaf_proof = LeafProof::try_from_proof_slice(leaf)?;

    let mut min_byte_range: u128 = 0;
    let mut expected_path_hash = root_hash;
    let mut is_rightmost_chunk = true;

    // Validate branches.
    for branch_proof in branch_proofs.iter() {
        // Calculate the path_hash from the proof elements.
        let path_hash = hash_all_sha256(vec![
            &branch_proof.left_id,
            &branch_proof.right_id,
            &branch_proof.offset().to_note_vec(),
        ]);

        // Proof is invalid if the calculated path_hash doesn't match expected
        if path_hash != expected_path_hash {
            return Err(eyre!("Invalid Branch Proof"));
        }

        let pivot = branch_proof.offset() as u128;
        let is_right_of_pivot = target_byte_position >= pivot;

        // Choose the next expected_path_hash based on whether the target_byte_position
        // is to the left or right of the branch_proof's pivot value
        expected_path_hash = if is_right_of_pivot {
            branch_proof.right_id
        } else {
            branch_proof.left_id
        };

        // Keep track of min byte range as we traverse down the branches
        if is_right_of_pivot {
            min_byte_range = pivot;
        } else {
            is_rightmost_chunk = false;
        }

        debug!(
            "BranchProof: left: {}{}, right: {}{},pivot: {} => path_hash: {}",
            if is_right_of_pivot { "" } else { "✅" },
            base64_url::encode(&branch_proof.left_id),
            if is_right_of_pivot { "✅" } else { "" },
            base64_url::encode(&branch_proof.right_id),
            branch_proof.offset(),
            base64_url::encode(&path_hash)
        );
    }

    let leaf_node_id = hash_all_sha256(vec![
        &leaf_proof.data_hash,
        &leaf_proof.offset().to_note_vec(),
    ]);
    let path_hash_matches_leaf = leaf_node_id == expected_path_hash;

    debug!(
        "  LeafProof: data_hash: {}, max_byte_range: {}",
        base64_url::encode(&leaf_proof.data_hash),
        usize::from_be_bytes(leaf_proof.offset)
    );

    if !path_hash_matches_leaf {
        return Err(eyre!(
            "Invalid Leaf Proof: hash mismatch, expected: {:?}, got: {:?}",
            base64_url::encode(&expected_path_hash),
            base64_url::encode(&leaf_proof.data_hash)
        ));
    }

    // Proof nodes (including leaf nodes) always contain their max byte range
    let max_byte_range = leaf_proof.offset() as u128;

    // Ensure the provided target_byte_position lies within [min_byte_range, max_byte_range] inclusive.
    // Note: Accepts max_byte_range even though it's outside the chunk data range [min, max),
    // allowing validation at chunk boundaries and EOF positions.
    if !(min_byte_range..=max_byte_range).contains(&target_byte_position) {
        return Err(eyre!("Invalid target_byte_position: out of bounds"));
    }

    Ok(ValidatePathResult {
        leaf_hash: leaf_proof.data_hash,
        min_byte_range,
        max_byte_range,
        is_rightmost_chunk,
    })
}

/// Utility method for logging a proof out to the terminal.
pub fn print_debug(
    proof: &[u8],
    target_byte_position: u128,
) -> Result<([u8; 32], u128, u128), Error> {
    // Split proof into branches and leaf. Leaf is at the end and branches are
    // ordered from root to leaf.
    let branches_len = ensure_proof_layout(proof)?;
    let (branches, leaf) = proof.split_at(branches_len);

    // Deserialize proof.
    let branch_proofs: Vec<BranchProof> = branches
        .chunks(BRANCH_PROOF_LEN)
        .map(BranchProof::try_from_proof_slice)
        .collect::<Result<Vec<_>, _>>()?;
    let leaf_proof = LeafProof::try_from_proof_slice(leaf)?;

    let mut min_byte_range: u128 = 0;

    // Validate branches.
    for branch_proof in branch_proofs.iter() {
        // Calculate the id from the proof.
        let path_hash = hash_all_sha256(vec![
            &branch_proof.left_id,
            &branch_proof.right_id,
            &branch_proof.offset().to_note_vec(),
        ]);

        let pivot = branch_proof.offset() as u128;
        let is_right_of_pivot = target_byte_position >= pivot;

        // Keep track of byte ranges as we traverse down the proof
        if is_right_of_pivot {
            min_byte_range = pivot;
        }

        debug!(
            "BranchProof: left: {}{}, right: {}{},pivot: {} => path_hash: {}",
            if is_right_of_pivot { "" } else { "✅" },
            base64_url::encode(&branch_proof.left_id),
            if is_right_of_pivot { "✅" } else { "" },
            base64_url::encode(&branch_proof.right_id),
            branch_proof.offset(),
            base64_url::encode(&path_hash)
        );
    }
    debug!(
        "  LeafProof: data_hash: {:?}, max_byte_range: {}",
        base64_url::encode(&leaf_proof.data_hash),
        usize::from_be_bytes(leaf_proof.offset)
    );

    let max_byte_range = leaf_proof.offset() as u128;
    Ok((leaf_proof.data_hash, min_byte_range, max_byte_range))
}

/// Generates the address-bound ingress leaves: each chunk's data hash
/// interleaves the provided address.
pub fn generate_ingress_leaves<C: AsRef<[u8]>>(
    chunks: impl Iterator<Item = eyre::Result<C>>,
    address: IrysAddress,
) -> Result<Vec<Node>, Error> {
    let mut leaves = Vec::<Node>::new();
    let mut min_byte_range = 0;
    for chunk in chunks {
        let chunk = chunk?;
        let bytes = chunk.as_ref();
        let max_byte_range = min_byte_range + bytes.len();
        let ingress_data_hash = generate_ingress_data_hash(bytes, address);
        let compact_leaf = generate_ingress_leaf_from_data_hash(
            ingress_data_hash,
            max_byte_range
                .try_into()
                .map_err(|_| eyre!("ingress leaf byte range exceeds u64"))?,
        )?;

        leaves.push(Node {
            id: compact_leaf.id.0,
            data_hash: Some(ingress_data_hash.0),
            min_byte_range,
            max_byte_range,
            left_child: None,
            right_child: None,
        });

        min_byte_range += bytes.len();
    }
    Ok(leaves)
}

pub fn ingress_leaves_for_range<C: AsRef<[u8]>>(
    chunks: impl Iterator<Item = eyre::Result<C>>,
    address: IrysAddress,
    chunk_start: u32,
    data_size: u64,
    chunk_size: u64,
) -> Result<Vec<IngressMerkleLeaf>, Error> {
    chunks
        .enumerate()
        .map(|(range_offset, chunk)| {
            let chunk = chunk?;
            let chunk_index = chunk_start
                .checked_add(
                    u32::try_from(range_offset)
                        .map_err(|_| eyre!("ingress proof range exceeds u32"))?,
                )
                .ok_or_else(|| eyre!("ingress proof chunk index overflow"))?;
            let (chunk_byte_start, chunk_byte_end) =
                expected_chunk_byte_range(chunk_index.into(), data_size, chunk_size)?;
            let expected_length: usize = (chunk_byte_end - chunk_byte_start)
                .try_into()
                .map_err(|_| eyre!("ingress chunk length exceeds usize"))?;
            eyre::ensure!(
                chunk.as_ref().len() == expected_length,
                "ingress chunk length does not match its transaction position"
            );
            generate_ingress_leaf_from_data_hash(
                generate_ingress_data_hash(chunk, address),
                chunk_byte_end,
            )
        })
        .collect()
}

/// Computes the miner-specific hash that cannot be reconstructed after the
/// chunk body is reclaimed.
pub fn generate_ingress_data_hash(chunk: impl AsRef<[u8]>, address: IrysAddress) -> H256 {
    H256(hash_ingress_sha256(chunk.as_ref(), address))
}

/// Constructs an ingress leaf from its miner-specific data hash and an
/// authoritative transaction-relative byte boundary.
pub fn generate_ingress_leaf_from_data_hash(
    ingress_data_hash: H256,
    max_byte_range: u64,
) -> Result<IngressMerkleLeaf, Error> {
    let max_byte_range_usize: usize = max_byte_range
        .try_into()
        .map_err(|_| eyre!("ingress leaf byte range exceeds usize"))?;
    let id = hash_all_sha256(vec![
        &ingress_data_hash.0,
        &max_byte_range_usize.to_note_vec(),
    ]);
    Ok(IngressMerkleLeaf {
        id: H256(id),
        max_byte_range,
    })
}

/// Rebuilds the existing ingress Merkle root from ordered compact leaves.
///
/// Callers that know the transaction size/chunk size must additionally verify
/// that every expected position is present and has its exact expected byte
/// boundary before calling this helper. This function still rejects duplicate
/// or decreasing boundaries so malformed persisted state cannot be folded into
/// a root silently.
pub fn generate_ingress_root_from_leaves(
    leaves: impl IntoIterator<Item = IngressMerkleLeaf>,
) -> Result<Node, Error> {
    let mut min_byte_range = 0_usize;
    let nodes = leaves
        .into_iter()
        .map(|leaf| {
            let max_byte_range: usize = leaf
                .max_byte_range
                .try_into()
                .map_err(|_| eyre!("ingress leaf byte range exceeds usize"))?;
            if max_byte_range <= min_byte_range {
                return Err(eyre!(
                    "ingress leaf boundaries must be strictly increasing: {} then {}",
                    min_byte_range,
                    max_byte_range
                ));
            }
            let node = Node {
                id: leaf.id.0,
                // Compact leaves intentionally omit the intermediate data hash.
                // `generate_data_root` only consumes leaf ids and byte ranges.
                data_hash: None,
                min_byte_range,
                max_byte_range,
                left_child: None,
                right_child: None,
            };
            min_byte_range = max_byte_range;
            Ok(node)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    generate_data_root(nodes)
}

pub struct DataRootLeaf {
    pub data_root: H256,
    pub tx_size: usize,
}

/// Generates merkle leaves from data roots
pub fn generate_leaves_from_data_roots(data_roots: &[DataRootLeaf]) -> Result<Vec<Node>, Error> {
    let mut leaves = Vec::<Node>::new();
    let mut min_byte_range = 0;
    for data_root in data_roots.iter() {
        let data_root_hash = &data_root.data_root.0;
        let max_byte_range = min_byte_range + data_root.tx_size;
        let max_byte_range_bytes = max_byte_range.to_note_vec();
        let id = hash_all_sha256(vec![data_root_hash, &max_byte_range_bytes]);

        leaves.push(Node {
            id,
            data_hash: Some(*data_root_hash),
            min_byte_range,
            max_byte_range,
            left_child: None,
            right_child: None,
        });

        min_byte_range = max_byte_range;
    }
    Ok(leaves)
}

/// Hashes together a single branch node from a pair of child nodes.
pub fn hash_branch(left: Node, right: Node) -> Result<Node, Error> {
    // pivot = left child’s exclusive upper bound used in branch hashing
    let pivot_note = left.max_byte_range.to_note_vec();
    let id = hash_all_sha256(vec![&left.id, &right.id, &pivot_note]);
    Ok(Node {
        id,
        data_hash: None,
        min_byte_range: left.min_byte_range,
        max_byte_range: right.max_byte_range,
        left_child: Some(Box::new(left)),
        right_child: Some(Box::new(right)),
    })
}

/// Builds one layer of branch nodes from a layer of child nodes.
pub fn build_layer(nodes: Vec<Node>) -> Result<Vec<Node>, Error> {
    let mut layer =
        Vec::<Node>::with_capacity(nodes.len() / 2 + !nodes.len().is_multiple_of(2) as usize);
    let mut nodes_iter = nodes.into_iter();
    while let Some(left) = nodes_iter.next() {
        if let Some(right) = nodes_iter.next() {
            layer.push(hash_branch(left, right).unwrap());
        } else {
            layer.push(left);
        }
    }
    Ok(layer)
}

/// Builds all layers from leaves up to single root node.
pub fn generate_data_root(mut nodes: Vec<Node>) -> Result<Node, Error> {
    while nodes.len() > 1 {
        nodes = build_layer(nodes)?;
    }
    let root = nodes
        .pop()
        .ok_or_eyre("At least one data node is required")?;
    Ok(root)
}

/// Calculates [`Proof`] for each data chunk contained in root [`Node`].
pub fn resolve_proofs(node: Node, proof: Option<Proof>) -> Result<Vec<Proof>, Error> {
    let mut proof = if let Some(proof) = proof {
        proof
    } else {
        Proof {
            last_byte_index: 0,
            proof: Vec::new(),
        }
    };
    match node {
        // Leaf
        Node {
            data_hash: Some(data_hash),
            max_byte_range,
            left_child: None,
            right_child: None,
            ..
        } => {
            proof.last_byte_index = max_byte_range - 1;
            proof.proof.extend(data_hash);
            proof.proof.extend(max_byte_range.to_note_vec());
            Ok(vec![proof])
        }
        // Branch
        Node {
            data_hash: None,
            min_byte_range: _,
            left_child: Some(left_child),
            right_child: Some(right_child),
            ..
        } => {
            proof.proof.extend(left_child.id);
            proof.proof.extend(right_child.id);
            proof.proof.extend(left_child.max_byte_range.to_note_vec());

            let mut left_proof = resolve_proofs(*left_child, Some(proof.clone()))?;
            let right_proof = resolve_proofs(*right_child, Some(proof))?;
            left_proof.extend(right_proof);
            Ok(left_proof)
        }
        _ => unreachable!(),
    }
}

pub fn hash_sha256(message: &[u8]) -> [u8; 32] {
    Sha256::digest(message).into()
}

pub fn hash_ingress_sha256(message: &[u8], address: IrysAddress) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(message);
    hasher.update(address.as_slice());
    hasher.finalize().into()
}

/// Returns a SHA256 hash of the the concatenated SHA256 hashes of a vector of messages.
pub fn hash_all_sha256(messages: Vec<&[u8]>) -> [u8; 32] {
    let hash: Vec<u8> = messages.into_iter().flat_map(hash_sha256).collect();
    hash_sha256(&hash)
}

#[cfg(test)]
mod tests {
    use super::ProofDeserialize as _;
    use super::*;

    #[test]
    fn incremental_ingress_hasher_matches_layer_builder() -> eyre::Result<()> {
        for count in [1_usize, 2, 3, 4, 5, 7, 8, 9, 31, 32, 33, 257] {
            let leaves = (0..count)
                .map(|index| IngressMerkleLeaf {
                    id: H256::from_low_u64_be(index as u64 + 1),
                    max_byte_range: (index as u64 + 1) * 32,
                })
                .collect::<Vec<_>>();
            let expected = generate_ingress_root_from_leaves(leaves.iter().copied())?;
            let mut hasher = IngressMerkleHasher::new();
            for leaf in leaves {
                hasher.push(leaf)?;
            }
            let actual = hasher.finish()?;
            assert_eq!(actual.id, expected.id, "leaf count {count}");
            assert_eq!(actual.min_byte_range, expected.min_byte_range);
            assert_eq!(actual.max_byte_range, expected.max_byte_range);
        }
        Ok(())
    }

    #[test]
    fn incremental_ingress_hasher_rejects_empty_and_nonincreasing_inputs() {
        assert!(IngressMerkleHasher::new().finish().is_err());

        let mut hasher = IngressMerkleHasher::new();
        hasher
            .push(IngressMerkleLeaf {
                id: H256::repeat_byte(1),
                max_byte_range: 32,
            })
            .expect("first leaf");
        assert!(
            hasher
                .push(IngressMerkleLeaf {
                    id: H256::repeat_byte(2),
                    max_byte_range: 32,
                })
                .is_err()
        );
    }

    #[test]
    fn incremental_ingress_hasher_matches_a_transaction_subrange() -> eyre::Result<()> {
        let leaves = (2_u64..7)
            .map(|index| IngressMerkleLeaf {
                id: H256::from_low_u64_be(index + 1),
                max_byte_range: (index + 1) * 32,
            })
            .collect::<Vec<_>>();
        let expected = generate_ingress_root_from_leaves(leaves.iter().copied())?;
        let mut hasher = IngressMerkleHasher::new();
        for leaf in leaves {
            hasher.push(leaf)?;
        }
        assert_eq!(hasher.finish()?.id, expected.id);
        Ok(())
    }

    #[test]
    fn expected_chunk_ranges_include_a_partial_tail() {
        assert_eq!(
            expected_chunk_byte_range(TxChunkOffset::from(0), 71, 32).unwrap(),
            (0, 32)
        );
        assert_eq!(
            expected_chunk_byte_range(TxChunkOffset::from(1), 71, 32).unwrap(),
            (32, 64)
        );
        assert_eq!(
            expected_chunk_byte_range(TxChunkOffset::from(2), 71, 32).unwrap(),
            (64, 71)
        );
        assert!(expected_chunk_byte_range(TxChunkOffset::from(3), 71, 32).is_err());
    }

    #[test]
    fn validate_is_rightmost_chunk() {
        // Build a minimal two-leaf tree and verify parent node metadata and proof encoding semantics.
        // Create two simple leaves using data roots to avoid chunked input complexity
        let leaves = generate_leaves_from_data_roots(&[
            DataRootLeaf {
                data_root: H256([1_u8; HASH_SIZE]),
                tx_size: 5,
            },
            DataRootLeaf {
                data_root: H256([2_u8; HASH_SIZE]),
                tx_size: 7,
            },
        ])
        .expect("expected valid leaves");

        let leaf_node1 = leaves[0].clone();
        let leaf_node2 = leaves[1].clone();

        let root = generate_data_root(vec![leaf_node1, leaf_node2]).expect("expected data root");
        let proofs = resolve_proofs(root.clone(), None).expect("expected proofs");

        let proof1 = Base64::from(proofs[0].proof.clone());
        let proof2 = Base64::from(proofs[1].proof.clone());

        let left_result =
            validate_path(root.id, &proof1, 0).expect("left leaf should validate at offset: 0");
        let right_result =
            validate_path(root.id, &proof2, 7).expect("left leaf should validate at offset: 7");

        // Rightmost chunk detection
        assert!(!left_result.is_rightmost_chunk);
        assert!(right_result.is_rightmost_chunk);

        // Last byte offset validation
        assert_eq!(left_result.max_byte_range, 5);
        assert_eq!(right_result.max_byte_range, 5 + 7);

        // Build a 3 leaf data_root to validate we can still detect the rightmost chunk in an unbalanced binary tree
        let leaves = generate_leaves_from_data_roots(&[
            DataRootLeaf {
                data_root: H256([1_u8; HASH_SIZE]),
                tx_size: 5,
            },
            DataRootLeaf {
                data_root: H256([2_u8; HASH_SIZE]),
                tx_size: 7,
            },
            DataRootLeaf {
                data_root: H256([3_u8; HASH_SIZE]),
                tx_size: 11,
            },
        ])
        .expect("expected valid leaves");

        let leaf_node1 = leaves[0].clone();
        let leaf_node2 = leaves[1].clone();
        let leaf_node3 = leaves[2].clone();

        let root = generate_data_root(vec![leaf_node1, leaf_node2, leaf_node3])
            .expect("expected data root");
        let proofs = resolve_proofs(root.clone(), None).expect("expected proofs");

        let proof1 = Base64::from(proofs[0].proof.clone());
        let proof2 = Base64::from(proofs[1].proof.clone());
        let proof3 = Base64::from(proofs[2].proof.clone());

        let left_result =
            validate_path(root.id, &proof1, 0).expect("left leaf should validate at offset: 0");
        let center_result =
            validate_path(root.id, &proof2, 7).expect("left leaf should validate at offset: 7");
        let right_result =
            validate_path(root.id, &proof3, 23).expect("left leaf should validate at offset: 23");

        // Rightmost chunk detection
        assert!(!left_result.is_rightmost_chunk);
        assert!(!center_result.is_rightmost_chunk);
        assert!(right_result.is_rightmost_chunk);

        // Last byte offset validation
        assert_eq!(left_result.max_byte_range, 5);
        assert_eq!(center_result.max_byte_range, 5 + 7);
        assert_eq!(right_result.max_byte_range, 5 + 7 + 11);
    }

    #[test]
    fn branch_metadata_invariants_and_proof_offset() {
        // Build a minimal two-leaf tree and verify parent node metadata and proof encoding semantics.
        // Create two simple leaves using data roots to avoid chunked input complexity
        let leaves = generate_leaves_from_data_roots(&[
            DataRootLeaf {
                data_root: H256([1_u8; HASH_SIZE]),
                tx_size: 5,
            },
            DataRootLeaf {
                data_root: H256([2_u8; HASH_SIZE]),
                tx_size: 7,
            },
        ])
        .expect("expected valid leaves");

        assert_eq!(leaves.len(), 2);

        let left = leaves[0].clone();
        let right = leaves[1].clone();

        // The branch pivot is the left child's exclusive upper bound (left.max_byte_range).
        // Capture expected boundaries
        let expected_left_min = left.min_byte_range;
        let expected_left_max = left.max_byte_range;
        let expected_right_max = right.max_byte_range;

        // Verify the branch spans [left.min_byte_range, right.max_byte_range].
        // 1) Verify branch node metadata invariants
        let branch = hash_branch(left.clone(), right.clone()).expect("expected node");
        assert_eq!(
            branch.min_byte_range, expected_left_min,
            "branch.min_byte_range must equal left.min_byte_range"
        );
        assert_eq!(
            branch.max_byte_range, expected_right_max,
            "branch.max_byte_range must equal right.max_byte_range"
        );

        // Proofs must encode the branch pivot (left_child.max_byte_range) used to recompute the branch id.
        // 2) Verify proofs encode left child's max_byte_range as the branch offset
        let root = generate_data_root(vec![left, right]).expect("expected data root");
        let proofs = resolve_proofs(root, None).expect("expected proofs");
        assert_eq!(proofs.len(), 2, "should produce one proof per leaf");

        for proof in proofs {
            // For a single-branch tree, the proof contains:
            // - branch: (left_id, right_id, pivot)
            // - leaf: (data_hash, leaf offset)
            // Split the proof into branch portion and leaf portion
            let branch_bytes_len = HASH_SIZE * 2 + NOTE_SIZE;
            assert!(
                proof.proof.len() >= branch_bytes_len + HASH_SIZE + NOTE_SIZE,
                "proof should contain at least one branch (96 bytes) and a leaf (64 bytes)"
            );

            let (branches, _leaf) = proof
                .proof
                .split_at(proof.proof.len() - HASH_SIZE - NOTE_SIZE);
            assert_eq!(
                branches.len(),
                branch_bytes_len,
                "with two leaves there is exactly one branch in the path"
            );

            // Deserialize and assert pivot == left.max_byte_range to guarantee proof correctness.
            // Deserialize the branch and ensure the encoded max_byte_range equals left.max_byte_range
            let branch_proof =
                BranchProof::try_from_proof_slice(branches).expect("expected BranchProof");
            assert_eq!(
                branch_proof.offset(),
                expected_left_max,
                "branch proof max_byte_range must equal left_child.max_byte_range"
            );
        }
    }

    #[test]
    fn validate_path_accepts_in_bounds_edges() {
        // Build a simple two-leaf tree: left size = 5 bytes, right size = 7 bytes
        // So the branch pivot is 5, and the right leaf's max_byte_range is 12.
        let leaves = generate_leaves_from_data_roots(&[
            DataRootLeaf {
                data_root: H256([9_u8; HASH_SIZE]),
                tx_size: 5,
            },
            DataRootLeaf {
                data_root: H256([8_u8; HASH_SIZE]),
                tx_size: 7,
            },
        ])
        .expect("expected valid leaves");
        let root = generate_data_root(leaves).expect("expected root");
        let root_id = root.id;
        let proofs = resolve_proofs(root, None).expect("expected proofs");
        assert_eq!(proofs.len(), 2, "expected one proof per leaf");

        // Classify the two leaf proofs by their max_byte_range (min = left, max = right)
        let leaf_infos: Vec<(&Proof, usize)> = proofs
            .iter()
            .map(|p| {
                let lp = get_leaf_proof(&Base64(p.proof.clone())).expect("expected LeafProof");
                (p, lp.offset())
            })
            .collect();
        assert_eq!(leaf_infos.len(), 2, "expected one proof per leaf");
        let (left_proof, left_offset, right_proof, right_offset) =
            if leaf_infos[0].1 <= leaf_infos[1].1 {
                (
                    leaf_infos[0].0,
                    leaf_infos[0].1,
                    leaf_infos[1].0,
                    leaf_infos[1].1,
                )
            } else {
                (
                    leaf_infos[1].0,
                    leaf_infos[1].1,
                    leaf_infos[0].0,
                    leaf_infos[0].1,
                )
            };

        // Validate left leaf with an in-bounds target (e.g. 0)
        let left_encoded = Base64(left_proof.proof.clone());
        let left_result =
            validate_path(root_id, &left_encoded, 0).expect("left leaf should validate at 0");
        assert_eq!(left_result.min_byte_range, 0);
        assert_eq!(left_result.max_byte_range, left_offset as u128);

        // Validate right leaf at both inclusive bounds: left_offset and right_offset
        let right_encoded = Base64(right_proof.proof.clone());

        let at_left_edge = validate_path(root_id, &right_encoded, left_offset as u128)
            .expect("right leaf at left_offset");
        assert_eq!(at_left_edge.min_byte_range, left_offset as u128);
        assert_eq!(at_left_edge.max_byte_range, right_offset as u128);

        let at_right_edge = validate_path(root_id, &right_encoded, right_offset as u128)
            .expect("right leaf at max_byte_range");
        assert_eq!(at_right_edge.min_byte_range, left_offset as u128);
        assert_eq!(at_right_edge.max_byte_range, right_offset as u128);
    }

    #[test]
    fn validate_path_rejects_above_max_byte_range() {
        // Same two-leaf setup as previous test
        let leaves = generate_leaves_from_data_roots(&[
            DataRootLeaf {
                data_root: H256([7_u8; HASH_SIZE]),
                tx_size: 5,
            },
            DataRootLeaf {
                data_root: H256([6_u8; HASH_SIZE]),
                tx_size: 7,
            },
        ])
        .expect("expected valid leaves");
        let root = generate_data_root(leaves).expect("expected root");
        let root_id = root.id;
        let proofs = resolve_proofs(root, None).expect("expected proofs");

        // Pick the leaf with max_byte_range and compute an out-of-bounds target (max_byte_range + 1)
        let (right_proof, max_byte_range) = proofs
            .iter()
            .map(|p| {
                let lp = get_leaf_proof(&Base64(p.proof.clone())).expect("LeafProof");
                (p, lp.offset())
            })
            .max_by_key(|(_, off)| *off)
            .expect("expected right proof");
        let encoded = Base64(right_proof.proof.clone());
        let oob_target = (max_byte_range as u128) + 1;

        let err = validate_path(root_id, &encoded, oob_target)
            .expect_err("target above max_byte_range must be rejected")
            .to_string();
        assert!(
            err.contains("Invalid target_byte_position: out of bounds"),
            "expected 'Invalid target_byte_position: out of bounds', got: {err}"
        );
    }

    #[test]
    fn generate_data_root_rejects_empty_input() {
        let err = generate_data_root(vec![])
            .expect_err("empty input should be rejected")
            .to_string();
        assert!(
            err.contains("At least one data node is required"),
            "unexpected error: {err}"
        );
    }

    fn single_chunk(bytes: Vec<u8>) -> (crate::UnpackedChunk, crate::data_tree::Geometry) {
        let config = crate::ConsensusConfig::testing();
        let geometry = config.data_tree_geometry().expect("testing geometry");
        let signer = crate::irys::IrysSigner::random_signer(&config);
        let tx = signer
            .create_transaction(bytes, H256::zero())
            .expect("transaction");
        let chunk = tx
            .data_chunks()
            .expect("chunks")
            .into_iter()
            .next()
            .expect("one chunk");
        (chunk, geometry)
    }

    #[test]
    fn validate_unpacked_chunk_accepts_a_consistent_chunk() {
        let (chunk, geometry) = single_chunk(vec![7_u8; 32]);
        validate_unpacked_chunk(&chunk, &geometry).expect("valid chunk");
    }

    #[test]
    fn validate_unpacked_chunk_rejects_a_wrong_length_body() {
        let (mut chunk, geometry) = single_chunk(vec![7_u8; 32]);
        chunk.bytes = vec![7_u8; 31].into();
        assert!(validate_unpacked_chunk(&chunk, &geometry).is_err());
    }

    #[test]
    fn validate_unpacked_chunk_rejects_a_body_that_does_not_hash_to_the_leaf() {
        let (mut chunk, geometry) = single_chunk(vec![7_u8; 32]);
        chunk.bytes = vec![8_u8; 32].into();
        assert!(validate_unpacked_chunk(&chunk, &geometry).is_err());
    }
}

#[cfg(test)]
mod prop_merkle_tests {
    use super::*;
    use proptest::prelude::*;

    fn pairs_to_leaves(pairs: &[([u8; 32], usize)]) -> Vec<DataRootLeaf> {
        pairs
            .iter()
            .map(|(hash, size)| DataRootLeaf {
                data_root: H256(*hash),
                tx_size: *size,
            })
            .collect()
    }

    fn arb_leaf_pairs(
        min_count: usize,
        max_count: usize,
    ) -> impl Strategy<Value = Vec<([u8; 32], usize)>> {
        prop::collection::vec(
            (proptest::array::uniform32(any::<u8>()), 1_usize..1024_usize),
            min_count..=max_count,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn prop_all_proofs_validate_against_root(
            pairs in arb_leaf_pairs(1, 8),
        ) {
            let leaf_data = pairs_to_leaves(&pairs);
            let leaves = generate_leaves_from_data_roots(&leaf_data).unwrap();
            let root = generate_data_root(leaves).unwrap();
            let root_id = root.id;
            let proofs = resolve_proofs(root, None).unwrap();

            prop_assert_eq!(proofs.len(), leaf_data.len());

            let mut cumulative_size: usize = 0;
            for (i, proof) in proofs.iter().enumerate() {
                let encoded = Base64(proof.proof.clone()); // clone: test code
                let target = u128::from(u64::try_from(cumulative_size).unwrap());
                let result = validate_path(root_id, &encoded, target);
                prop_assert!(
                    result.is_ok(),
                    "proof {} failed validation at target {}: {:?}",
                    i, target, result.err()
                );
                cumulative_size += leaf_data[i].tx_size;
            }
        }

        #[test]
        fn prop_proof_count_equals_leaf_count(
            pairs in arb_leaf_pairs(1, 16),
        ) {
            let leaf_data = pairs_to_leaves(&pairs);
            let leaves = generate_leaves_from_data_roots(&leaf_data).unwrap();
            let root = generate_data_root(leaves).unwrap();
            let proofs = resolve_proofs(root, None).unwrap();
            prop_assert_eq!(proofs.len(), leaf_data.len());
        }

        #[test]
        fn prop_data_root_deterministic(
            pairs in arb_leaf_pairs(1, 8),
        ) {
            let leaf_data = pairs_to_leaves(&pairs);
            let leaves1 = generate_leaves_from_data_roots(&leaf_data).unwrap();
            let leaves2 = generate_leaves_from_data_roots(&leaf_data).unwrap();
            let root1 = generate_data_root(leaves1).unwrap();
            let root2 = generate_data_root(leaves2).unwrap();
            prop_assert_eq!(root1.id, root2.id);
        }

        #[test]
        fn prop_different_data_different_roots(
            pairs_a in arb_leaf_pairs(1, 4),
            pairs_b in arb_leaf_pairs(1, 4),
        ) {
            if pairs_a == pairs_b {
                return Ok(());
            }

            let leaves_a = generate_leaves_from_data_roots(&pairs_to_leaves(&pairs_a)).unwrap();
            let leaves_b = generate_leaves_from_data_roots(&pairs_to_leaves(&pairs_b)).unwrap();
            let root_a = generate_data_root(leaves_a).unwrap();
            let root_b = generate_data_root(leaves_b).unwrap();
            prop_assert_ne!(root_a.id, root_b.id);
        }

        #[test]
        fn prop_wrong_root_rejects(
            pairs in arb_leaf_pairs(1, 4),
            fake_root in proptest::array::uniform32(any::<u8>()),
        ) {
            let leaf_data = pairs_to_leaves(&pairs);
            let leaves = generate_leaves_from_data_roots(&leaf_data).unwrap();
            let root = generate_data_root(leaves).unwrap();
            if fake_root == root.id {
                return Ok(());
            }
            let proofs = resolve_proofs(root, None).unwrap();
            let encoded = Base64(proofs[0].proof.clone()); // clone: test code
            let result = validate_path(fake_root, &encoded, 0);
            prop_assert!(result.is_err());
        }

        #[test]
        fn prop_leaf_byte_ranges_contiguous(
            pairs in arb_leaf_pairs(1, 8),
        ) {
            let leaf_data = pairs_to_leaves(&pairs);
            let leaves = generate_leaves_from_data_roots(&leaf_data).unwrap();

            let mut expected_min: usize = 0;
            for (i, leaf) in leaves.iter().enumerate() {
                prop_assert_eq!(
                    leaf.min_byte_range, expected_min,
                    "leaf {} min_byte_range mismatch", i
                );
                prop_assert_eq!(
                    leaf.max_byte_range, expected_min + leaf_data[i].tx_size,
                    "leaf {} max_byte_range mismatch", i
                );
                expected_min = leaf.max_byte_range;
            }

            let total_size: usize = leaf_data.iter().map(|d| d.tx_size).sum();
            prop_assert_eq!(expected_min, total_size);
        }

        #[test]
        fn prop_single_leaf_is_root(
            hash in proptest::array::uniform32(any::<u8>()),
            size in 1_usize..1024_usize,
        ) {
            let leaf_data = vec![DataRootLeaf {
                data_root: H256(hash),
                tx_size: size,
            }];
            let leaves = generate_leaves_from_data_roots(&leaf_data).unwrap();
            let leaf_id = leaves[0].id;
            let root = generate_data_root(leaves).unwrap();
            prop_assert_eq!(root.id, leaf_id);
        }
    }
}
