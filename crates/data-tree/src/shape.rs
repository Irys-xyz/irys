//! Chunk-tree shape: `depth` and the RFC 9162 inclusion walk (spec §4, §5).

use crate::hash::node;
use crate::types::{HASH_SIZE, NodeHash};

/// Position of a proof sibling relative to the current node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SiblingSide {
    Left,
    Right,
}

/// RFC 9162 inclusion-walk directions, from the leaf to the root.
#[derive(Clone)]
pub(crate) struct PathSteps {
    node_index: usize,
    last_index: usize,
}

impl Iterator for PathSteps {
    type Item = SiblingSide;

    fn next(&mut self) -> Option<Self::Item> {
        if self.last_index == 0 {
            return None;
        }
        let side = if self.node_index & 1 == 1 || self.node_index == self.last_index {
            while self.node_index & 1 == 0 && self.node_index != 0 {
                self.node_index >>= 1;
                self.last_index >>= 1;
            }
            SiblingSide::Left
        } else {
            SiblingSide::Right
        };
        self.node_index >>= 1;
        self.last_index >>= 1;
        Some(side)
    }
}

/// Return the RFC 9162 path walk for a valid leaf index and leaf count.
pub(crate) fn path_steps(leaf_index: usize, leaf_count: usize) -> Option<PathSteps> {
    if leaf_count == 0 || leaf_index >= leaf_count {
        return None;
    }
    Some(PathSteps {
        node_index: leaf_index,
        last_index: leaf_count - 1,
    })
}

/// Chunk-level siblings in the proof of chunk `c` (spec §5).
///
/// Defined for `c < C`. Returns `None` when `chunk_count` is 0 or
/// `chunk_index >= chunk_count`. The length of a proof comes from this
/// function, not from a builder stack (spec §4).
///
/// `c` is `chunk_index`. `C` is `chunk_count`.
pub fn depth(chunk_index: u32, chunk_count: u32) -> Option<u32> {
    let steps = path_steps(chunk_index as usize, chunk_count as usize)?;
    u32::try_from(steps.count()).ok()
}

/// Longest chunk path: chunk 0 at `MAX_CHUNK_COUNT` (spec §5).
///
/// `36 + 32 × depth(0, MAX_CHUNK_COUNT)`. Callers that reject a longer slice
/// before they copy it use this one value.
pub fn max_chunk_path_len() -> usize {
    let max_depth = depth(0, crate::geometry::MAX_CHUNK_COUNT)
        .expect("chunk 0 of the maximum chunk count has a depth");
    crate::types::CHUNK_ROOT_ITEM_SIZE
        + usize::try_from(max_depth).expect("depth fits usize") * HASH_SIZE
}

/// A chunk path is `be32(c) ‖ R_c` plus `depth` sibling hashes (spec §5).
///
/// The longest path is [`max_chunk_path_len`].
pub fn is_chunk_path_length(len: usize) -> bool {
    let min_length = crate::types::CHUNK_ROOT_ITEM_SIZE;
    let max_length = max_chunk_path_len();
    (min_length..=max_length).contains(&len) && (len - min_length).is_multiple_of(HASH_SIZE)
}

/// RFC 9162 §2.1.3.2 inclusion walk. `node()` is the hash (spec §5).
///
/// `node_index` is the RFC's `fn`. `last_index` is the RFC's `sn`.
/// `running_hash` starts as the chunk-level leaf (`r` in spec §5).
///
/// Returns `None` for a bad index (`chunk_count` is 0 or `chunk_index` is not
/// below `chunk_count`), a length that is not a multiple of [`HASH_SIZE`], or
/// a sibling count other than `depth`. A sibling list of that length returns
/// `Some`. The caller compares that hash with the anchored commitment.
///
/// `c` is `chunk_index`.
pub(crate) fn climb(
    mut running_hash: NodeHash,
    chunk_index: u32,
    chunk_count: u32,
    proof: &[u8],
) -> Option<NodeHash> {
    if chunk_count == 0 || chunk_index >= chunk_count || !proof.len().is_multiple_of(HASH_SIZE) {
        return None;
    }
    let mut steps = path_steps(chunk_index as usize, chunk_count as usize)?;
    for sibling in proof.chunks_exact(HASH_SIZE) {
        let side = steps.next()?;
        let bytes = <[u8; HASH_SIZE]>::try_from(sibling)
            .expect("chunks_exact yields HASH_SIZE-byte slices");
        let sibling = NodeHash::from(bytes);
        running_hash = match side {
            SiblingSide::Left => node(&sibling, &running_hash),
            SiblingSide::Right => node(&running_hash, &sibling),
        };
    }
    if steps.next().is_some() {
        return None;
    }
    Some(running_hash)
}
