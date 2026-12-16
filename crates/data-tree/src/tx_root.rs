//! Plain RFC 9162 transaction tree (spec §13.5).

use std::ops::Range;

use crate::error::TxRootError;
use crate::hash::{
    TxRootEntry, checked_tx_chunk_count, tx_entry_hash, tx_root_count, tx_root_leaf, tx_root_node,
};
use crate::shape::{SiblingSide, path_steps};
use crate::types::{HASH_SIZE, NodeHash};

const PATH_HEADER_SIZE: usize = size_of::<u64>() * 2;

/// The hashed form of one transaction: what the tree needs, without its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxRootLeaf {
    /// Tagged hash of the transaction entry.
    pub entry_hash: [u8; HASH_SIZE],
    /// Block-relative exclusive chunk end. The start is the previous leaf's end.
    pub end: u64,
}

impl TxRootLeaf {
    /// Hash complete entries in transaction order.
    pub fn from_entries(entries: &[TxRootEntry]) -> Result<Vec<Self>, TxRootError> {
        let mut start = 0_u64;
        entries
            .iter()
            .map(|entry| {
                let width = checked_tx_chunk_count(entry.data_size, entry.chunk_size)?;
                start = start
                    .checked_add(width)
                    .ok_or(TxRootError::ChunkRangeOverflow { start, width })?;
                Ok(Self {
                    entry_hash: tx_entry_hash(entry),
                    end: start,
                })
            })
            .collect()
    }
}

/// A plain RFC 9162 tree for one block ledger entry.
#[derive(Debug)]
pub struct TxRootTree {
    inner: Option<TreeNode>,
    root: NodeHash,
    block_total_chunks: u64,
}

#[derive(Debug)]
struct TreeNode {
    hash: NodeHash,
    leaf_count: usize,
    kind: TreeNodeKind,
}

#[derive(Debug)]
enum TreeNodeKind {
    Leaf {
        start: u64,
    },
    Branch {
        left: Box<TreeNode>,
        right: Box<TreeNode>,
    },
}

impl TxRootTree {
    /// Build a transaction tree from complete entries in transaction order.
    pub fn from_entries(entries: &[TxRootEntry]) -> Result<Self, TxRootError> {
        Self::from_leaves(&TxRootLeaf::from_entries(entries)?)
    }

    /// Build the same tree from leaves that were hashed earlier.
    ///
    /// Compare [`Self::root`] with a trusted root before using a path: the
    /// leaves carry no proof of their own.
    pub fn from_leaves(leaves: &[TxRootLeaf]) -> Result<Self, TxRootError> {
        if leaves.is_empty() {
            return Ok(Self {
                inner: None,
                root: NodeHash::from([0; HASH_SIZE]),
                block_total_chunks: 0,
            });
        }
        if u32::try_from(leaves.len()).is_err() {
            return Err(TxRootError::LeafCountOutOfRange {
                leaf_count: leaves.len(),
            });
        }

        let mut start = 0_u64;
        let mut nodes = Vec::with_capacity(leaves.len());
        for &TxRootLeaf { entry_hash, end } in leaves {
            if end <= start {
                return Err(TxRootError::EmptyLeafRange { start, end });
            }
            nodes.push(TreeNode {
                hash: tx_root_leaf(&entry_hash, start, end),
                leaf_count: 1,
                kind: TreeNodeKind::Leaf { start },
            });
            start = end;
        }
        while nodes.len() > 1 {
            nodes = build_layer(nodes);
        }
        let inner = nodes.pop().expect("a non-empty tree has an inner root");
        let root = tx_root_count(&inner.hash, inner.leaf_count, start)?;
        Ok(Self {
            inner: Some(inner),
            root,
            block_total_chunks: start,
        })
    }

    /// Return the count-wrapped transaction root.
    pub const fn root(&self) -> NodeHash {
        self.root
    }

    /// Return the number of transactions.
    pub fn leaf_count(&self) -> usize {
        self.inner.as_ref().map_or(0, |node| node.leaf_count)
    }

    /// Return the block-relative total chunk count bound by the root.
    pub const fn block_total_chunks(&self) -> u64 {
        self.block_total_chunks
    }

    /// Return `be64(start) ‖ be64(total) ‖ siblings` for one transaction.
    pub fn proof(&self, leaf_index: usize) -> Result<Vec<u8>, TxRootError> {
        let leaf_count = self.leaf_count();
        let Some(inner) = &self.inner else {
            return Err(TxRootError::LeafIndexOutOfRange {
                leaf_index,
                leaf_count,
            });
        };
        let depth = path_steps(leaf_index, leaf_count)
            .ok_or(TxRootError::LeafIndexOutOfRange {
                leaf_index,
                leaf_count,
            })?
            .count();
        let mut siblings = Vec::with_capacity(depth * HASH_SIZE);
        let start = append_proof(inner, leaf_index, &mut siblings);
        let mut proof = Vec::with_capacity(PATH_HEADER_SIZE + siblings.len());
        proof.extend_from_slice(&start.to_be_bytes());
        proof.extend_from_slice(&self.block_total_chunks.to_be_bytes());
        proof.extend_from_slice(&siblings);
        Ok(proof)
    }
}

/// Verify a transaction path and return its range and authenticated block total.
pub fn verify_tx_root_path(
    root: &NodeHash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
    entry: &TxRootEntry,
) -> Result<(Range<u64>, u64), TxRootError> {
    if leaf_count == 0 || u32::try_from(leaf_count).is_err() {
        return Err(TxRootError::LeafCountOutOfRange { leaf_count });
    }
    let steps = path_steps(leaf_index, leaf_count).ok_or(TxRootError::LeafIndexOutOfRange {
        leaf_index,
        leaf_count,
    })?;
    let expected = PATH_HEADER_SIZE + steps.clone().count() * HASH_SIZE;
    if proof.len() != expected {
        return Err(TxRootError::InvalidProofLength {
            expected,
            actual: proof.len(),
        });
    }

    let width = checked_tx_chunk_count(entry.data_size, entry.chunk_size)?;
    let start = u64::from_be_bytes(proof[..8].try_into().expect("checked path header"));
    let block_total = u64::from_be_bytes(proof[8..16].try_into().expect("checked path header"));
    let end = start
        .checked_add(width)
        .ok_or(TxRootError::ChunkRangeOverflow { start, width })?;
    if end > block_total {
        return Err(TxRootError::EndPastBlockTotal { end, block_total });
    }
    if leaf_index == 0 && start != 0 {
        return Err(TxRootError::FirstLeafStartMismatch { actual: start });
    }
    if leaf_index == leaf_count - 1 && end != block_total {
        return Err(TxRootError::LastLeafEndMismatch {
            expected: block_total,
            actual: end,
        });
    }

    let mut running = tx_root_leaf(&tx_entry_hash(entry), start, end);
    for (sibling, side) in proof[PATH_HEADER_SIZE..].chunks_exact(HASH_SIZE).zip(steps) {
        let sibling =
            NodeHash::from(<[u8; HASH_SIZE]>::try_from(sibling).expect("checked sibling length"));
        running = match side {
            SiblingSide::Left => tx_root_node(&sibling, &running),
            SiblingSide::Right => tx_root_node(&running, &sibling),
        };
    }
    if tx_root_count(&running, leaf_count, block_total)? != *root {
        return Err(TxRootError::RootMismatch);
    }
    Ok((start..end, block_total))
}

/// Verify a path and require its authenticated start to equal a trusted offset.
pub fn verify_tx_root_path_at_offset(
    root: &NodeHash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
    entry: &TxRootEntry,
    trusted_start: u64,
) -> Result<(Range<u64>, u64), TxRootError> {
    let (range, block_total) = verify_tx_root_path(root, leaf_index, leaf_count, proof, entry)?;
    if range.start != trusted_start {
        return Err(TxRootError::TrustedOffsetMismatch {
            expected: trusted_start,
            actual: range.start,
        });
    }
    Ok((range, block_total))
}

fn build_layer(nodes: Vec<TreeNode>) -> Vec<TreeNode> {
    let mut next = Vec::with_capacity(nodes.len().div_ceil(2));
    let mut nodes = nodes.into_iter();
    while let Some(left) = nodes.next() {
        if let Some(right) = nodes.next() {
            next.push(TreeNode {
                hash: tx_root_node(&left.hash, &right.hash),
                leaf_count: left.leaf_count + right.leaf_count,
                kind: TreeNodeKind::Branch {
                    left: Box::new(left),
                    right: Box::new(right),
                },
            });
        } else {
            next.push(left);
        }
    }
    next
}

fn append_proof(node: &TreeNode, leaf_index: usize, siblings: &mut Vec<u8>) -> u64 {
    match &node.kind {
        TreeNodeKind::Leaf { start } => *start,
        TreeNodeKind::Branch { left, right } => {
            if leaf_index < left.leaf_count {
                let start = append_proof(left, leaf_index, siblings);
                siblings.extend_from_slice(right.hash.as_bytes());
                start
            } else {
                let start = append_proof(right, leaf_index - left.leaf_count, siblings);
                siblings.extend_from_slice(left.hash.as_bytes());
                start
            }
        }
    }
}
