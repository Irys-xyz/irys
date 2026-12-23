//! Merkle sum tree (spec §13).
//!
//! Each leaf commits to `(value, width)` with a positive width, and each
//! internal node commits to `(left_hash, left_width, right_hash, right_width)`
//! with subtree width `left_width + right_width`. A proof contains only the
//! `depth` 40-byte sibling steps `(sibling_hash, be64(sibling_width))` and
//! yields both the leaf's half-open range and the tree's total width. The
//! caller defines the unit.

use crate::error::{TxRootError, TxRootVerifyError};
use std::marker::PhantomData;

use crate::hash::{
    TxRootDomain, TxRootTreeDomain, checked_tx_root_leaf_count, tx_root_count_root, tx_root_leaf,
    tx_root_node,
};
use crate::shape::{SiblingSide, path_steps};
use crate::types::{HASH_SIZE, NodeHash};

/// One proof step: a 32-byte sibling hash and its big-endian `u64` subtree width.
const STEP_SIZE: usize = HASH_SIZE + size_of::<u64>();

/// The hashed form of one leaf: what the Merkle sum tree needs, without its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxRootLeaf {
    /// Domain-tagged leaf hash (`tx_root_leaf::<D>(&entry_hash, width)`).
    pub leaf_hash: [u8; HASH_SIZE],
    /// Positive leaf width in the domain's unit (chunk count for [`TxRootDomain`]).
    pub width: u64,
}

impl TxRootLeaf {
    /// Hash complete domain entries in order.
    pub fn from_entries<D: TxRootTreeDomain>(
        entries: &[D::Entry],
    ) -> Result<Vec<Self>, TxRootError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        checked_tx_root_leaf_count(entries.len())?;
        let mut total_width = 0_u64;
        let mut leaves = Vec::with_capacity(entries.len());
        for (leaf_index, entry) in entries.iter().enumerate() {
            let value = D::leaf_value(entry);
            let width = D::leaf_size(entry)?;
            if width == 0 {
                return Err(TxRootError::ZeroSizeLeaf { leaf_index });
            }
            total_width = total_width
                .checked_add(width)
                .ok_or(TxRootError::OffsetOverflow { leaf_index })?;
            leaves.push(Self {
                leaf_hash: *tx_root_leaf::<D>(&value, width).as_bytes(),
                width,
            });
        }
        Ok(leaves)
    }
}

/// A built transaction-root tree. Its root binds the inner Merkle sum tree root and leaf count.
/// An empty tree has no inner node. Its root is 32 zero bytes and its total width is 0.
#[derive(Debug)]
pub struct TxRootTree<D: TxRootTreeDomain = TxRootDomain> {
    inner: Option<TreeNode>,
    count_root: TxRoot<D>,
    domain: PhantomData<D>,
}

/// A transaction-root tree root that can only be used with its domain.
#[derive(Debug)]
pub struct TxRoot<D: TxRootTreeDomain = TxRootDomain> {
    hash: NodeHash,
    domain: PhantomData<D>,
}

impl<D: TxRootTreeDomain> Clone for TxRoot<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: TxRootTreeDomain> Copy for TxRoot<D> {}

impl<D: TxRootTreeDomain> PartialEq for TxRoot<D> {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
    }
}

impl<D: TxRootTreeDomain> Eq for TxRoot<D> {}

impl<D: TxRootTreeDomain> TxRoot<D> {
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

impl<D: TxRootTreeDomain> AsRef<[u8]> for TxRoot<D> {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl TxRoot<TxRootDomain> {
    /// Decode a node-ledger `tx_root` from a signed block header.
    pub fn from_header(bytes: [u8; HASH_SIZE]) -> Self {
        Self::from_hash(NodeHash::from(bytes))
    }

    /// Decode a node-ledger `tx_root` from a trusted block-index anchor.
    pub fn from_anchor(bytes: [u8; HASH_SIZE]) -> Self {
        Self::from_hash(NodeHash::from(bytes))
    }
}

/// Transaction-root proof bytes that can only be used with their domain.
#[derive(Debug)]
pub struct TxRootPath<D: TxRootTreeDomain = TxRootDomain> {
    bytes: Vec<u8>,
    domain: PhantomData<D>,
}

impl<D: TxRootTreeDomain> Clone for TxRootPath<D> {
    fn clone(&self) -> Self {
        Self::from_bytes(self.bytes.clone())
    }
}

impl<D: TxRootTreeDomain> PartialEq for TxRootPath<D> {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl<D: TxRootTreeDomain> Eq for TxRootPath<D> {}

impl<D: TxRootTreeDomain> TxRootPath<D> {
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

impl<D: TxRootTreeDomain> AsRef<[u8]> for TxRootPath<D> {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl<D: TxRootTreeDomain> std::ops::Deref for TxRootPath<D> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_bytes()
    }
}

impl TxRootPath<TxRootDomain> {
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

/// The half-open range and tree total width opened by a transaction-root proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxRootOpening {
    /// The leaf's first offset in the caller-defined unit.
    pub start: u64,
    /// The exclusive end of the leaf (`start + leaf_width`).
    pub end: u64,
    /// The total width of all leaves in the tree.
    pub total_width: u64,
}

#[derive(Debug)]
struct TreeNode {
    hash: NodeHash,
    width: u64,
    leaf_count: usize,
    kind: TreeNodeKind,
}

#[derive(Debug)]
enum TreeNodeKind {
    Leaf,
    Branch {
        left: Box<TreeNode>,
        right: Box<TreeNode>,
    },
}

impl<D: TxRootTreeDomain> TxRootTree<D> {
    /// Build a tree from complete domain entries in order.
    ///
    /// An empty list has a root of 32 zero bytes. The count wrapper is not
    /// applied. The builder rejects a size of 0 at any position, a leaf count
    /// above `u32::MAX`, and a total width that does not fit in `u64`
    /// (spec §13).
    pub fn from_entries(entries: &[D::Entry]) -> Result<Self, TxRootError> {
        Self::from_leaves(&TxRootLeaf::from_entries::<D>(entries)?)
    }

    /// Build the same tree from leaves that were hashed earlier.
    ///
    /// Compare [`Self::root`] with a trusted root before using a path: the
    /// leaves carry no proof of their own.
    ///
    /// For a 1-leaf singleton tree, no internal node is hashed, so the count
    /// root consumes only `(leaf_hash, leaf_count)` and not `width`. Callers
    /// verifying a singleton from saved leaves must still check the target
    /// leaf's `width` against the trusted entry rather than relying on
    /// [`Self::root`] alone.
    pub fn from_leaves(leaves: &[TxRootLeaf]) -> Result<Self, TxRootError> {
        if leaves.is_empty() {
            return Ok(Self {
                inner: None,
                count_root: TxRoot::from_hash(tx_root_count_root::<D>(
                    &NodeHash::from([0; HASH_SIZE]),
                    0,
                )?),
                domain: PhantomData,
            });
        }
        checked_tx_root_leaf_count(leaves.len())?;
        let mut total_width = 0_u64;
        let mut nodes = Vec::with_capacity(leaves.len());
        for (leaf_index, &TxRootLeaf { leaf_hash, width }) in leaves.iter().enumerate() {
            if width == 0 {
                return Err(TxRootError::ZeroSizeLeaf { leaf_index });
            }
            total_width = total_width
                .checked_add(width)
                .ok_or(TxRootError::OffsetOverflow { leaf_index })?;
            nodes.push(TreeNode {
                hash: NodeHash::from(leaf_hash),
                width,
                leaf_count: 1,
                kind: TreeNodeKind::Leaf,
            });
        }
        while nodes.len() > 1 {
            nodes = build_layer::<D>(nodes);
        }
        let inner = nodes.pop().expect("the input has at least one leaf");
        debug_assert_eq!(inner.width, total_width);
        let count_root = TxRoot::from_hash(tx_root_count_root::<D>(&inner.hash, inner.leaf_count)?);
        Ok(Self {
            inner: Some(inner),
            count_root,
            domain: PhantomData,
        })
    }

    /// Return the tree root.
    pub fn root(&self) -> TxRoot<D> {
        self.count_root
    }

    /// Return the number of leaves.
    pub fn leaf_count(&self) -> usize {
        self.inner
            .as_ref()
            .map(|inner| inner.leaf_count)
            .unwrap_or(0)
    }

    /// Return the total width of all leaves in the tree (0 for an empty tree).
    pub fn total_width(&self) -> u64 {
        self.inner.as_ref().map(|inner| inner.width).unwrap_or(0)
    }

    /// Return the leaf-to-root proof for `leaf_index` (spec §13).
    ///
    /// Contains only the `depth` 40-byte sibling steps `(sibling_hash, be64(sibling_width))`.
    /// For a single-leaf tree (`leaf_count == 1`), `depth == 0` and the proof is 0 bytes.
    pub fn proof(&self, leaf_index: usize) -> Result<TxRootPath<D>, TxRootError> {
        let Some(inner) = &self.inner else {
            return Err(TxRootError::LeafIndexOutOfRange {
                leaf_index,
                leaf_count: 0,
            });
        };
        if leaf_index >= inner.leaf_count {
            return Err(TxRootError::LeafIndexOutOfRange {
                leaf_index,
                leaf_count: inner.leaf_count,
            });
        }
        let depth = path_steps(leaf_index, inner.leaf_count)
            .expect("the index is below the non-zero leaf count")
            .count();
        let capacity = depth
            .checked_mul(STEP_SIZE)
            .expect("a proof for a materialized tree fits usize");
        let mut proof = Vec::with_capacity(capacity);
        append_proof(inner, leaf_index, &mut proof);
        debug_assert_eq!(proof.len(), capacity);
        Ok(TxRootPath::from_bytes(proof))
    }
}

/// Verify a typed transaction-root proof against the entry selected by its domain.
///
/// The domain is inferred from `root`, `proof`, and `entry`; callers cannot
/// select a different hash domain while keeping those values typed.
///
/// Returns `(leaf_range, total_width)` derived directly from the Merkle sum
/// tree proof.
pub fn verify_tx_root_path<D: TxRootTreeDomain>(
    root: &TxRoot<D>,
    leaf_index: usize,
    leaf_count: usize,
    proof: &TxRootPath<D>,
    entry: &D::Entry,
) -> Result<(std::ops::Range<u64>, u64), TxRootVerifyError> {
    let entry_hash = D::leaf_value(entry);
    let leaf_width = D::leaf_size(entry)?;
    let opened = validate_tx_root_path::<D>(
        &root.hash,
        leaf_index,
        leaf_count,
        proof.as_bytes(),
        &entry_hash,
        leaf_width,
    )?;
    Ok((opened.start..opened.end, opened.total_width))
}

/// Check a leaf-to-root transaction-root proof against `root` (spec §13).
///
/// Directions come only from `leaf_index` and `leaf_count`. Subtree widths
/// are summed with checked arithmetic and bound into every internal node hash.
pub(crate) fn validate_tx_root_path<D: TxRootTreeDomain>(
    root: &NodeHash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
    entry_hash: &[u8; HASH_SIZE],
    leaf_width: u64,
) -> Result<TxRootOpening, TxRootError> {
    if leaf_count == 0 {
        let empty_root = tx_root_count_root::<D>(&NodeHash::from([0; HASH_SIZE]), 0)?;
        if *root != empty_root {
            return Err(TxRootError::RootMismatch);
        }
        return Err(TxRootError::LeafIndexOutOfRange {
            leaf_index,
            leaf_count,
        });
    }
    checked_tx_root_leaf_count(leaf_count)?;
    let mut steps = path_steps(leaf_index, leaf_count).ok_or(TxRootError::LeafIndexOutOfRange {
        leaf_index,
        leaf_count,
    })?;
    if leaf_width == 0 {
        return Err(TxRootError::ZeroSizeLeaf { leaf_index });
    }
    let depth = steps.clone().count();
    let expected = depth.saturating_mul(STEP_SIZE);
    if proof.len() != expected {
        return Err(TxRootError::InvalidProofLength {
            expected,
            actual: proof.len(),
        });
    }

    let mut running_hash = tx_root_leaf::<D>(entry_hash, leaf_width);
    let mut total_width = leaf_width;
    let mut start = 0_u64;

    for (step, side) in proof.chunks_exact(STEP_SIZE).zip(&mut steps) {
        let (sibling_bytes, sibling_width) = decode_step(step);
        if sibling_width == 0 {
            return Err(TxRootError::ZeroSiblingWidth);
        }
        let sibling_hash = NodeHash::from(sibling_bytes);
        match side {
            SiblingSide::Left => {
                start = start
                    .checked_add(sibling_width)
                    .ok_or(TxRootError::WidthOverflow)?;
                running_hash =
                    tx_root_node::<D>(&sibling_hash, sibling_width, &running_hash, total_width);
            }
            SiblingSide::Right => {
                running_hash =
                    tx_root_node::<D>(&running_hash, total_width, &sibling_hash, sibling_width);
            }
        }
        total_width = total_width
            .checked_add(sibling_width)
            .ok_or(TxRootError::WidthOverflow)?;
    }

    let end = start
        .checked_add(leaf_width)
        .ok_or(TxRootError::WidthOverflow)?;
    debug_assert!(end <= total_width);
    if tx_root_count_root::<D>(&running_hash, leaf_count)? != *root {
        return Err(TxRootError::RootMismatch);
    }
    Ok(TxRootOpening {
        start,
        end,
        total_width,
    })
}

fn build_layer<D: TxRootTreeDomain>(nodes: Vec<TreeNode>) -> Vec<TreeNode> {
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

fn branch<D: TxRootTreeDomain>(left: TreeNode, right: TreeNode) -> TreeNode {
    let hash = tx_root_node::<D>(&left.hash, left.width, &right.hash, right.width);
    let width = left
        .width
        .checked_add(right.width)
        .expect("total width was already checked in from_entries");
    let leaf_count = left
        .leaf_count
        .checked_add(right.leaf_count)
        .expect("the leaf count is the input slice length");
    TreeNode {
        hash,
        width,
        leaf_count,
        kind: TreeNodeKind::Branch {
            left: Box::new(left),
            right: Box::new(right),
        },
    }
}

fn append_proof(node: &TreeNode, leaf_index: usize, proof: &mut Vec<u8>) {
    match &node.kind {
        TreeNodeKind::Leaf => {}
        TreeNodeKind::Branch { left, right } => {
            if leaf_index < left.leaf_count {
                append_proof(left, leaf_index, proof);
                proof.extend_from_slice(right.hash.as_bytes());
                proof.extend_from_slice(&right.width.to_be_bytes());
            } else {
                append_proof(right, leaf_index - left.leaf_count, proof);
                proof.extend_from_slice(left.hash.as_bytes());
                proof.extend_from_slice(&left.width.to_be_bytes());
            }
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
