//! Streaming signer-bound ingress tree (spec §12).

use crate::error::{BuildError, ChunkLengthError, SizeError};
use crate::geometry::Geometry;
use crate::hash::{ingress_chunk_leaf, ingress_node, ingress_root, ingress_segment_leaf};
use crate::types::{
    CHUNK_ROOT_ITEM_SIZE, DataCommitment, HASH_SIZE, IngressPath, IngressRoot, NodeHash,
};

/// Streams one fixed signer-bound chunk range with `O(log range_chunk_count)` memory.
#[derive(Debug, Clone)]
pub struct IngressTreeBuilder {
    geometry: Geometry,
    commitment: DataCommitment,
    data_size: u64,
    signer: [u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    pushed: u32,
    frontier: Vec<Option<NodeHash>>,
    signer_empties: Option<Vec<NodeHash>>,
}

impl IngressTreeBuilder {
    /// Fix the upload identity, signer, geometry, and non-empty half-open range.
    pub fn new(
        geometry: Geometry,
        commitment: DataCommitment,
        data_size: u64,
        signer: [u8; 20],
        chunk_start: u32,
        chunk_end: u32,
    ) -> Result<Self, BuildError> {
        validate_range(&geometry, data_size, chunk_start, chunk_end)?;
        Ok(Self {
            geometry,
            commitment,
            data_size,
            signer,
            chunk_start,
            chunk_end,
            pushed: 0,
            frontier: Vec::new(),
            signer_empties: None,
        })
    }

    /// Hash one exact-length chunk into its signer-bound chunk root and append it.
    pub fn push_chunk(&mut self, bytes: &[u8]) -> Result<(), BuildError> {
        let chunk_length = u64::try_from(bytes.len()).expect("byte length fits u64");
        let chunk_index = self.prepare_push(chunk_length)?;
        let geometry = self.geometry;
        let signer = self.signer;
        let signer_empties = self
            .signer_empties
            .get_or_insert_with(|| signer_empty_table(&geometry, &signer));
        let signer_chunk_root =
            signer_chunk_root_with_empties(&geometry, &signer, signer_empties, bytes);
        self.commit_push(chunk_index, signer_chunk_root);
        Ok(())
    }

    /// Append a caller-computed signer-bound chunk root with its exact chunk length.
    ///
    /// The caller must compute the root from chunk bytes it verified against
    /// this builder's data commitment (spec §12).
    pub fn push_signer_chunk_root(
        &mut self,
        signer_chunk_root: NodeHash,
        chunk_length: u64,
    ) -> Result<(), BuildError> {
        let chunk_index = self.prepare_push(chunk_length)?;
        self.commit_push(chunk_index, signer_chunk_root);
        Ok(())
    }

    /// Fold the remaining RFC-shaped peaks and apply the final ingress-root hash.
    pub fn finish(self) -> Result<IngressRoot, BuildError> {
        let expected = self.range_chunk_count();
        if self.pushed != expected {
            return Err(BuildError::WrongChunkCount {
                expected,
                actual: self.pushed,
            });
        }

        let mut range_root = None;
        for peak in self.frontier.into_iter().flatten() {
            range_root = Some(match range_root {
                Some(right) => ingress_node(&peak, &right),
                None => peak,
            });
        }
        let range_root = range_root.expect("a non-empty complete range has a frontier root");
        Ok(ingress_root(
            &range_root,
            &self.commitment,
            &self.signer,
            self.chunk_start,
            expected,
        ))
    }

    fn prepare_push(&self, actual: u64) -> Result<u32, BuildError> {
        let expected_count = self.range_chunk_count();
        if self.pushed >= expected_count {
            let Some(actual) = self.pushed.checked_add(1) else {
                return Err(BuildError::TooManyChunks);
            };
            return Err(BuildError::WrongChunkCount {
                expected: expected_count,
                actual,
            });
        }
        let chunk_index = self
            .chunk_start
            .checked_add(self.pushed)
            .expect("the validated range end fits u32");
        let expected = self.geometry.chunk_len(self.data_size, chunk_index)?;
        if actual != expected {
            return Err(BuildError::InvalidChunkLength { expected, actual });
        }
        Ok(chunk_index)
    }

    fn commit_push(&mut self, chunk_index: u32, signer_chunk_root: NodeHash) {
        let mut current = ingress_chunk_leaf(chunk_index, &signer_chunk_root);
        let mut level = 0_usize;
        loop {
            if level == self.frontier.len() {
                self.frontier.push(Some(current));
                break;
            }
            match self.frontier[level].take() {
                Some(left) => {
                    current = ingress_node(&left, &current);
                    level += 1;
                }
                None => {
                    self.frontier[level] = Some(current);
                    break;
                }
            }
        }
        self.pushed = self
            .pushed
            .checked_add(1)
            .expect("range chunk count fits u32");
    }

    fn range_chunk_count(&self) -> u32 {
        self.chunk_end
            .checked_sub(self.chunk_start)
            .expect("construction validates chunk_start < chunk_end")
    }
}

fn validate_range(
    geometry: &Geometry,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
) -> Result<(), SizeError> {
    let chunk_count = geometry.chunk_count(data_size)?;
    if chunk_start >= chunk_end || chunk_end > chunk_count {
        return Err(SizeError::ChunkRangeOutOfRange {
            chunk_start,
            chunk_end,
            chunk_count,
        });
    }
    Ok(())
}

/// Build the ingress chunk path of one chunk from the signer chunk roots of its
/// whole range, with no chunk bytes (spec §12).
///
/// `signer_chunk_roots[i]` is the signer chunk root of chunk `chunk_start + i`.
/// The function cannot check the roots. A path built from wrong roots fails
/// verification.
pub fn ingress_path_from_chunk_roots(
    chunk_start: u32,
    signer_chunk_roots: &[NodeHash],
    chunk_index: u32,
) -> Result<IngressPath, SizeError> {
    let chunk_end = u32::try_from(signer_chunk_roots.len())
        .ok()
        .and_then(|chunk_count| chunk_start.checked_add(chunk_count));
    let (Some(chunk_end), true) = (
        chunk_end,
        chunk_index >= chunk_start && chunk_end.is_some_and(|end| chunk_index < end),
    ) else {
        return Err(SizeError::ChunkIndexOutsideRange {
            chunk_index,
            chunk_start,
            chunk_count: signer_chunk_roots.len(),
        });
    };
    let mut layer: Vec<NodeHash> = (chunk_start..chunk_end)
        .zip(signer_chunk_roots)
        .map(|(index, root)| ingress_chunk_leaf(index, root))
        .collect();
    let mut node_index = usize::try_from(chunk_index - chunk_start).expect("index fits usize");
    let mut path = Vec::with_capacity(CHUNK_ROOT_ITEM_SIZE);
    path.extend_from_slice(&chunk_index.to_be_bytes());
    path.extend_from_slice(signer_chunk_roots[node_index].as_bytes());
    while layer.len() > 1 {
        // A missing sibling is an unpaired node that is carried up (spec §4).
        if let Some(sibling) = layer.get(node_index ^ 1) {
            path.extend_from_slice(sibling.as_bytes());
        }
        layer = layer
            .chunks(2)
            .map(|pair| match pair {
                [left, right] => ingress_node(left, right),
                carried => carried[0],
            })
            .collect();
        node_index >>= 1;
    }
    debug_assert!((path.len() - CHUNK_ROOT_ITEM_SIZE).is_multiple_of(HASH_SIZE));
    Ok(IngressPath::from_generated(path))
}

pub(crate) fn signer_empty_table(geometry: &Geometry, signer: &[u8; 20]) -> Vec<NodeHash> {
    let table_length = usize::try_from(geometry.height()).expect("height fits usize") + 1;
    let mut table = Vec::with_capacity(table_length);
    table.push(ingress_segment_leaf(signer, b""));
    for height in 1..table_length {
        table.push(ingress_node(&table[height - 1], &table[height - 1]));
    }
    table
}

/// Compute the signer-bound root of one chunk, with canonical empty segments.
///
/// `bytes` must be in `1..=chunk_size`. A longer slice is an error. It is not
/// truncated.
pub fn signer_chunk_root(
    geometry: &Geometry,
    signer: &[u8; 20],
    bytes: &[u8],
) -> Result<NodeHash, ChunkLengthError> {
    let chunk_length = u64::try_from(bytes.len()).expect("byte length fits u64");
    if chunk_length == 0 {
        return Err(ChunkLengthError::Empty);
    }
    if chunk_length > geometry.chunk_size() {
        return Err(ChunkLengthError::TooLong {
            chunk_length,
            chunk_size: geometry.chunk_size(),
        });
    }
    let signer_empties = signer_empty_table(geometry, signer);
    Ok(signer_chunk_root_with_empties(
        geometry,
        signer,
        &signer_empties,
        bytes,
    ))
}

/// Root of a chunk whose length is already in `1..=chunk_size`.
///
/// The streaming builder checks the length before this call. Bytes past
/// `chunk_size` are not part of the hash, so an unchecked caller must not use it.
fn signer_chunk_root_with_empties(
    geometry: &Geometry,
    signer: &[u8; 20],
    signer_empties: &[NodeHash],
    bytes: &[u8],
) -> NodeHash {
    signer_subtree(
        geometry,
        signer,
        signer_empties,
        bytes,
        0,
        geometry.height(),
    )
}

fn signer_subtree(
    geometry: &Geometry,
    signer: &[u8; 20],
    signer_empties: &[NodeHash],
    bytes: &[u8],
    start_leaf: u32,
    subtree_height: u32,
) -> NodeHash {
    let chunk_length = u64::try_from(bytes.len()).expect("byte length fits u64");
    let range_start = u64::from(start_leaf)
        .checked_mul(geometry.segment_size())
        .expect("segment start is below chunk_size");
    if range_start >= chunk_length {
        return signer_empties[usize::try_from(subtree_height).expect("subtree height fits usize")];
    }
    if subtree_height == 0 {
        let end = range_start
            .checked_add(geometry.segment_size())
            .expect("segment end fits u64")
            .min(chunk_length);
        let start = usize::try_from(range_start).expect("slice start fits usize");
        let end = usize::try_from(end).expect("slice end fits usize");
        return ingress_segment_leaf(signer, &bytes[start..end]);
    }

    let half_leaf_count = 1_u32 << (subtree_height - 1);
    let left = signer_subtree(
        geometry,
        signer,
        signer_empties,
        bytes,
        start_leaf,
        subtree_height - 1,
    );
    let right_start = start_leaf
        .checked_add(half_leaf_count)
        .expect("right subtree starts within the chunk");
    let right = signer_subtree(
        geometry,
        signer,
        signer_empties,
        bytes,
        right_start,
        subtree_height - 1,
    );
    ingress_node(&left, &right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signer_chunk_root_rejects_a_length_outside_one_chunk() {
        let geometry = Geometry::TESTING;
        assert_eq!(geometry.chunk_size(), 32);
        let signer = [0x51; 20];
        assert_eq!(
            signer_chunk_root(&geometry, &signer, &[]).unwrap_err(),
            crate::error::ChunkLengthError::Empty
        );

        let exact = vec![0xab; 32];
        let root = signer_chunk_root(&geometry, &signer, &exact).expect("chunk_size fits");
        assert_ne!(root, NodeHash::from([0; 32]));

        let mut over = exact;
        over.push(0xcd);
        assert_eq!(
            signer_chunk_root(&geometry, &signer, &over).unwrap_err(),
            crate::error::ChunkLengthError::TooLong {
                chunk_length: 33,
                chunk_size: 32,
            }
        );
    }

    #[test]
    fn signer_empty_table_matches_the_public_formula() {
        let geometry = Geometry::MAINNET;
        let signer = [0x51; 20];
        let table = signer_empty_table(&geometry, &signer);
        for height in 0..=geometry.height() {
            assert_eq!(
                table[usize::try_from(height).unwrap()],
                crate::hash::ingress_empty(
                    &signer,
                    crate::geometry::SubtreeHeight::new(height).unwrap(),
                )
            );
        }
    }

    #[test]
    fn byte_pushes_lazily_reuse_signer_empties() {
        let geometry = Geometry::TESTING;
        let signer = [0x51; 20];
        let mut builder = IngressTreeBuilder::new(
            geometry,
            DataCommitment::from([0x52; 32]),
            geometry.chunk_size() * 3,
            signer,
            0,
            3,
        )
        .unwrap();

        assert!(builder.signer_empties.is_none());
        builder
            .push_signer_chunk_root(NodeHash::from([0x53; 32]), geometry.chunk_size())
            .unwrap();
        assert!(builder.signer_empties.is_none());

        let bytes = vec![0x54; usize::try_from(geometry.chunk_size()).unwrap()];
        builder.push_chunk(&bytes).unwrap();
        let table = builder.signer_empties.as_ref().unwrap();
        let table_address = table.as_ptr();
        let table_contents = table.clone();

        builder.push_chunk(&bytes).unwrap();
        let reused = builder.signer_empties.as_ref().unwrap();
        assert_eq!(reused.as_ptr(), table_address);
        assert_eq!(reused, &table_contents);
    }
}
