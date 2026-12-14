//! Offset-annotated Merkle tree (spec §13).
//!
//! Each leaf has a positive size and a cumulative exclusive end. A proof opens
//! the leaf value and proves its half-open range. The caller defines the unit.

use crate::error::{NotedError, NotedVerifyError};
use std::marker::PhantomData;

use crate::hash::{
    NotedTreeDomain, TxRootDomain, checked_noted_leaf_count, noted_count_root, noted_leaf,
    noted_node,
};
use crate::shape::{SiblingSide, path_steps};
use crate::types::{HASH_SIZE, NodeHash};

/// One proof step: a 32-byte value or sibling and one big-endian `u64` note.
const STEP_SIZE: usize = HASH_SIZE + size_of::<u64>();

/// A built noted tree. Its root binds the inner root and the leaf count.
/// An empty tree has no inner node. Its root is 32 zero bytes.
#[derive(Debug)]
pub struct NotedTree<D: NotedTreeDomain> {
    inner: Option<TreeNode>,
    count_root: NotedRoot<D>,
    domain: PhantomData<D>,
}

/// A noted-tree root that can only be used with its domain.
#[derive(Debug)]
pub struct NotedRoot<D: NotedTreeDomain> {
    hash: NodeHash,
    domain: PhantomData<D>,
}

impl<D: NotedTreeDomain> Clone for NotedRoot<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: NotedTreeDomain> Copy for NotedRoot<D> {}

impl<D: NotedTreeDomain> PartialEq for NotedRoot<D> {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
    }
}

impl<D: NotedTreeDomain> Eq for NotedRoot<D> {}

impl<D: NotedTreeDomain> NotedRoot<D> {
    /// Raw root bytes for an on-wire or on-disk boundary.
    pub const fn as_bytes(&self) -> &[u8; HASH_SIZE] {
        self.hash.as_bytes()
    }

    fn from_hash(hash: NodeHash) -> Self {
        Self {
            hash,
            domain: PhantomData,
        }
    }

    /// Decode bytes supplied by a domain-specific test or vector boundary.
    /// Production callers should use a source-named constructor when one exists.
    pub fn from_untrusted_bytes(bytes: [u8; HASH_SIZE]) -> Self {
        Self::from_hash(NodeHash::from(bytes))
    }
}

impl<D: NotedTreeDomain> AsRef<[u8]> for NotedRoot<D> {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl NotedRoot<TxRootDomain> {
    /// Decode a node-ledger `tx_root` from a signed block header.
    pub fn from_header(bytes: [u8; HASH_SIZE]) -> Self {
        Self::from_hash(NodeHash::from(bytes))
    }

    /// Decode a node-ledger `tx_root` from a trusted block-index anchor.
    pub fn from_anchor(bytes: [u8; HASH_SIZE]) -> Self {
        Self::from_hash(NodeHash::from(bytes))
    }
}

/// Noted proof bytes that can only be used with their domain.
#[derive(Debug)]
pub struct NotedProof<D: NotedTreeDomain> {
    bytes: Vec<u8>,
    domain: PhantomData<D>,
}

impl<D: NotedTreeDomain> Clone for NotedProof<D> {
    fn clone(&self) -> Self {
        Self::from_bytes(self.bytes.clone())
    }
}

impl<D: NotedTreeDomain> PartialEq for NotedProof<D> {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl<D: NotedTreeDomain> Eq for NotedProof<D> {}

impl<D: NotedTreeDomain> NotedProof<D> {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            domain: PhantomData,
        }
    }

    /// Raw proof bytes for an on-wire or on-disk boundary.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Raw proof bytes as a slice.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Consume the typed proof at an on-wire or on-disk boundary.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Decode bytes supplied by a domain-specific test or vector boundary.
    /// Production callers should use a source-named constructor when one exists.
    pub fn from_untrusted_bytes(bytes: Vec<u8>) -> Self {
        Self::from_bytes(bytes)
    }
}

impl<D: NotedTreeDomain> AsRef<[u8]> for NotedProof<D> {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl<D: NotedTreeDomain> std::ops::Deref for NotedProof<D> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_bytes()
    }
}

impl<D: NotedTreeDomain> std::ops::DerefMut for NotedProof<D> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.bytes
    }
}

impl NotedProof<TxRootDomain> {
    /// Decode transaction-path bytes carried by a block PoA.
    pub fn from_block(bytes: Vec<u8>) -> Self {
        Self::from_bytes(bytes)
    }

    /// Decode transaction-path bytes carried by a receipt JSON value.
    pub fn from_receipt(bytes: Vec<u8>) -> Self {
        Self::from_bytes(bytes)
    }

    /// Decode transaction-path bytes read from a database row.
    pub fn from_database(bytes: Vec<u8>) -> Self {
        Self::from_bytes(bytes)
    }
}

/// The leaf and half-open range opened by a noted proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotedPath {
    /// The 32-byte leaf value.
    pub value: [u8; HASH_SIZE],
    /// The leaf's first offset in the caller-defined unit.
    pub start: u64,
    /// The cumulative exclusive end of the leaf.
    pub end: u64,
}

#[derive(Debug)]
struct TreeNode {
    hash: NodeHash,
    end: u64,
    leaf_count: usize,
    kind: TreeNodeKind,
}

#[derive(Debug)]
enum TreeNodeKind {
    Leaf {
        value: [u8; HASH_SIZE],
    },
    Branch {
        left: Box<TreeNode>,
        right: Box<TreeNode>,
    },
}

impl<D: NotedTreeDomain> NotedTree<D> {
    /// Build a tree from complete domain entries in order.
    ///
    /// An empty list has a root of 32 zero bytes. The count wrapper is not
    /// applied. The builder rejects a size of 0 at any position, a leaf count
    /// above `u32::MAX`, and a cumulative end that does not fit in `u64`
    /// (spec §13).
    pub fn from_entries(entries: &[D::Entry]) -> Result<Self, NotedError> {
        if entries.is_empty() {
            return Ok(Self {
                inner: None,
                count_root: NotedRoot::from_hash(noted_count_root::<D>(
                    &NodeHash::from([0; HASH_SIZE]),
                    0,
                )?),
                domain: PhantomData,
            });
        }
        checked_noted_leaf_count(entries.len())?;
        let mut end = 0_u64;
        let mut nodes = Vec::with_capacity(entries.len());
        for (leaf_index, entry) in entries.iter().enumerate() {
            let value = D::leaf_value(entry);
            let size = D::leaf_size(entry)?;
            if size == 0 {
                return Err(NotedError::ZeroSizeLeaf { leaf_index });
            }
            end = end
                .checked_add(size)
                .ok_or(NotedError::OffsetOverflow { leaf_index })?;
            nodes.push(TreeNode {
                hash: noted_leaf::<D>(&value, end),
                end,
                leaf_count: 1,
                kind: TreeNodeKind::Leaf { value },
            });
        }
        while nodes.len() > 1 {
            nodes = build_layer::<D>(nodes);
        }
        let inner = nodes.pop().expect("the input has at least one leaf");
        let count_root =
            NotedRoot::from_hash(noted_count_root::<D>(&inner.hash, inner.leaf_count)?);
        Ok(Self {
            inner: Some(inner),
            count_root,
            domain: PhantomData,
        })
    }

    /// Return the tree root.
    pub fn root(&self) -> NotedRoot<D> {
        self.count_root
    }

    /// Return the number of leaves.
    pub fn leaf_count(&self) -> usize {
        self.inner
            .as_ref()
            .map(|inner| inner.leaf_count)
            .unwrap_or(0)
    }

    /// Return the leaf-to-root proof for `leaf_index` (spec §13).
    pub fn proof(&self, leaf_index: usize) -> Result<NotedProof<D>, NotedError> {
        let Some(inner) = &self.inner else {
            return Err(NotedError::LeafIndexOutOfRange {
                leaf_index,
                leaf_count: 0,
            });
        };
        if leaf_index >= inner.leaf_count {
            return Err(NotedError::LeafIndexOutOfRange {
                leaf_index,
                leaf_count: inner.leaf_count,
            });
        }
        let depth = path_steps(leaf_index, inner.leaf_count)
            .expect("the index is below the non-zero leaf count")
            .count();
        let capacity = (depth + 1)
            .checked_mul(STEP_SIZE)
            .expect("a proof for a materialized tree fits usize");
        let mut proof = Vec::with_capacity(capacity);
        append_proof(inner, leaf_index, &mut proof);
        debug_assert_eq!(proof.len(), capacity);
        Ok(NotedProof::from_bytes(proof))
    }
}

/// Verify a typed noted proof against the entry selected by its domain.
///
/// The domain is inferred from `root`, `proof`, and `entry`; callers cannot
/// select a different hash domain while keeping those values typed.
///
/// ```compile_fail
/// use irys_data_tree::{
///     NotedError, NotedProof, NotedRoot, NotedTreeDomain, TaggedHashDomain,
///     TxRootDomain, TxRootEntry, verify_noted_path,
/// };
///
/// enum OtherDomain {}
/// impl NotedTreeDomain for OtherDomain {
///     type Entry = TxRootEntry;
///     fn leaf_value(_: &Self::Entry) -> [u8; 32] { [0; 32] }
///     fn leaf_size(_: &Self::Entry) -> Result<u64, NotedError> { Ok(1) }
///     fn leaf_hash_domain() -> &'static TaggedHashDomain {
///         static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/other/leaf/v1");
///         &DOMAIN
///     }
///     fn node_hash_domain() -> &'static TaggedHashDomain {
///         static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/other/node/v1");
///         &DOMAIN
///     }
///     fn count_hash_domain() -> &'static TaggedHashDomain {
///         static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/other/count/v1");
///         &DOMAIN
///     }
/// }
/// let root: NotedRoot<TxRootDomain> = NotedRoot::from_header([0; 32]);
/// let proof: NotedProof<TxRootDomain> = NotedProof::from_receipt(Vec::new());
/// let entry = TxRootEntry {
///     ledger_id: 0, tx_id: [0; 32], data_tree_root: [0; 32], data_size: 1,
///     prefix_size: 0, metadata_format: 0, chunk_size: 1,
/// };
/// let other_root: &NotedRoot<OtherDomain> = &root;
/// verify_noted_path(other_root, 0, 1, &proof, &entry);
/// ```
pub fn verify_noted_path<D: NotedTreeDomain>(
    root: &NotedRoot<D>,
    leaf_index: usize,
    leaf_count: usize,
    proof: &NotedProof<D>,
    entry: &D::Entry,
) -> Result<std::ops::Range<u64>, NotedVerifyError> {
    let opened = validate_noted_path::<D>(&root.hash, leaf_index, leaf_count, proof.as_bytes())?;
    let expected = D::leaf_value(entry);
    if opened.value != expected {
        return Err(NotedVerifyError::EntryMismatch {
            expected,
            actual: opened.value,
        });
    }
    let expected = D::leaf_size(entry)?;
    let actual = opened.end - opened.start;
    if actual != expected {
        return Err(NotedVerifyError::RangeWidthMismatch {
            expected,
            actual,
            actual_start: opened.start,
            actual_end: opened.end,
        });
    }
    Ok(opened.start..opened.end)
}

/// Check a leaf-to-root noted proof against `root` (spec §13).
///
/// Directions come only from `leaf_index` and `leaf_count`. Pivots are checked
/// as range notes. They never select a direction.
pub(crate) fn validate_noted_path<D: NotedTreeDomain>(
    root: &NodeHash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
) -> Result<NotedPath, NotedError> {
    if leaf_count == 0 {
        let empty_root = noted_count_root::<D>(&NodeHash::from([0; HASH_SIZE]), 0)?;
        if *root != empty_root {
            return Err(NotedError::RootMismatch);
        }
        return Err(NotedError::LeafIndexOutOfRange {
            leaf_index,
            leaf_count,
        });
    }
    checked_noted_leaf_count(leaf_count)?;
    let mut steps = path_steps(leaf_index, leaf_count).ok_or(NotedError::LeafIndexOutOfRange {
        leaf_index,
        leaf_count,
    })?;
    let depth = steps.clone().count();
    let expected = depth
        .checked_add(1)
        .and_then(|count| count.checked_mul(STEP_SIZE))
        .unwrap_or(usize::MAX);
    if proof.len() != expected {
        return Err(NotedError::InvalidProofLength {
            expected,
            actual: proof.len(),
        });
    }

    let (leaf, siblings) = proof.split_at(STEP_SIZE);
    let (value, end) = decode_step(leaf);
    if end == 0 {
        return Err(NotedError::InvalidLeafNote);
    }
    let mut running_hash = noted_leaf::<D>(&value, end);
    let mut start = None;
    let mut previous_right_pivot = None;
    let mut previous_left_pivot = None;

    for (step, side) in siblings.chunks_exact(STEP_SIZE).zip(&mut steps) {
        let (sibling, pivot) = decode_step(step);
        let sibling = NodeHash::from(sibling);
        match side {
            SiblingSide::Left => {
                if pivot == 0 || previous_right_pivot.is_some_and(|previous| pivot >= previous) {
                    return Err(NotedError::InvalidRightPivot);
                }
                start.get_or_insert(pivot);
                previous_right_pivot = Some(pivot);
                running_hash = noted_node::<D>(&sibling, &running_hash, pivot);
            }
            SiblingSide::Right => {
                let valid = match previous_left_pivot {
                    None => pivot == end,
                    Some(previous) => pivot > previous,
                };
                if !valid || pivot == u64::MAX {
                    return Err(NotedError::InvalidLeftPivot);
                }
                previous_left_pivot = Some(pivot);
                running_hash = noted_node::<D>(&running_hash, &sibling, pivot);
            }
        }
    }

    let start = start.unwrap_or(0);
    if start >= end {
        return Err(NotedError::InvalidLeafNote);
    }
    if noted_count_root::<D>(&running_hash, leaf_count)? != *root {
        return Err(NotedError::RootMismatch);
    }
    Ok(NotedPath { value, start, end })
}

fn build_layer<D: NotedTreeDomain>(nodes: Vec<TreeNode>) -> Vec<TreeNode> {
    let mut next = Vec::with_capacity(nodes.len().div_ceil(2));
    let mut nodes = nodes.into_iter();
    while let Some(left) = nodes.next() {
        if let Some(right) = nodes.next() {
            next.push(branch::<D>(left, right));
        } else {
            next.push(left);
        }
    }
    next
}

fn branch<D: NotedTreeDomain>(left: TreeNode, right: TreeNode) -> TreeNode {
    let hash = noted_node::<D>(&left.hash, &right.hash, left.end);
    let end = right.end;
    let leaf_count = left
        .leaf_count
        .checked_add(right.leaf_count)
        .expect("the leaf count is the input slice length");
    TreeNode {
        hash,
        end,
        leaf_count,
        kind: TreeNodeKind::Branch {
            left: Box::new(left),
            right: Box::new(right),
        },
    }
}

fn append_proof(node: &TreeNode, leaf_index: usize, proof: &mut Vec<u8>) {
    match &node.kind {
        TreeNodeKind::Leaf { value } => {
            proof.extend_from_slice(value);
            proof.extend_from_slice(&node.end.to_be_bytes());
        }
        TreeNodeKind::Branch { left, right } => {
            if leaf_index < left.leaf_count {
                append_proof(left, leaf_index, proof);
                proof.extend_from_slice(right.hash.as_bytes());
            } else {
                append_proof(right, leaf_index - left.leaf_count, proof);
                proof.extend_from_slice(left.hash.as_bytes());
            }
            proof.extend_from_slice(&left.end.to_be_bytes());
        }
    }
}

fn decode_step(step: &[u8]) -> ([u8; HASH_SIZE], u64) {
    let (hash, note) = step.split_at(HASH_SIZE);
    (
        hash.try_into().expect("a checked proof step has one hash"),
        u64::from_be_bytes(note.try_into().expect("a checked proof step has one u64")),
    )
}
