use super::{
    chunk_root_item, verify_ingress_chunk, verify_ingress_chunk_root, verify_ingress_segment,
};
use crate::error::{BuildError, SizeError, VerifyError};
use crate::geometry::{Geometry, SubtreeHeight};
use crate::hash::{
    chunk_leaf, data_commitment, empty, ingress_chunk_leaf, ingress_empty, ingress_node,
    ingress_root as hash_ingress_root, ingress_segment_leaf,
};
use crate::types::{
    CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataRoot, HASH_SIZE, IngressRoot, NodeHash,
};
use crate::{DataTree, IngressTreeBuilder, depth, ingress_path_from_chunk_roots};
use sha2::{Digest as _, Sha256};

const SIGNER: [u8; 20] = [0x31; 20];

fn chunks(geometry: Geometry, data_size: u64) -> Vec<Vec<u8>> {
    let data = super::pattern(usize::try_from(data_size).unwrap());
    (0..geometry.chunk_count(data_size).unwrap())
        .map(|chunk_index| {
            let start = usize::try_from(u64::from(chunk_index) * geometry.chunk_size()).unwrap();
            let length =
                usize::try_from(geometry.chunk_len(data_size, chunk_index).unwrap()).unwrap();
            data[start..start + length].to_vec()
        })
        .collect()
}

fn signer_chunk_root(geometry: Geometry, signer: &[u8; 20], bytes: &[u8]) -> NodeHash {
    let segment_size = usize::try_from(geometry.segment_size()).unwrap();
    let mut layer = (0..geometry.segments_per_chunk())
        .map(|segment_index| {
            let start = usize::try_from(segment_index).unwrap() * segment_size;
            if start >= bytes.len() {
                ingress_empty(signer, SubtreeHeight::new(0).unwrap())
            } else {
                let end = start.saturating_add(segment_size).min(bytes.len());
                ingress_segment_leaf(signer, &bytes[start..end])
            }
        })
        .collect::<Vec<_>>();
    while layer.len() > 1 {
        layer = layer
            .chunks_exact(2)
            .map(|pair| ingress_node(&pair[0], &pair[1]))
            .collect();
    }
    layer[0]
}

fn rfc_root(mut layer: Vec<NodeHash>) -> NodeHash {
    assert!(!layer.is_empty());
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            next.push(if pair.len() == 2 {
                ingress_node(&pair[0], &pair[1])
            } else {
                pair[0]
            });
        }
        layer = next;
    }
    layer[0]
}

fn rfc_path(leaves: &[NodeHash], index: usize) -> Vec<NodeHash> {
    assert!(index < leaves.len());
    if leaves.len() == 1 {
        return Vec::new();
    }
    let split = 1_usize << (usize::BITS - 1 - (leaves.len() - 1).leading_zeros());
    if index < split {
        let mut path = rfc_path(&leaves[..split], index);
        path.push(rfc_root(leaves[split..].to_vec()));
        path
    } else {
        let mut path = rfc_path(&leaves[split..], index - split);
        path.push(rfc_root(leaves[..split].to_vec()));
        path
    }
}

fn ingress_leaves(
    geometry: Geometry,
    signer: &[u8; 20],
    chunks: &[Vec<u8>],
    chunk_start: u32,
    chunk_end: u32,
) -> Vec<NodeHash> {
    (chunk_start..chunk_end)
        .map(|chunk_index| {
            ingress_chunk_leaf(
                chunk_index,
                &signer_chunk_root(
                    geometry,
                    signer,
                    &chunks[usize::try_from(chunk_index).unwrap()],
                ),
            )
        })
        .collect()
}

/// spec §12.3, from the formula and the literal name.
fn reference_final_root(
    range_root: &NodeHash,
    commitment: &DataCommitment,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_count: u32,
) -> IngressRoot {
    let tag_hash = Sha256::digest(b"irys/l1/ingress-root/v2");
    let mut hasher = Sha256::new();
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    hasher.update(range_root.as_bytes());
    hasher.update(commitment.as_bytes());
    hasher.update(signer);
    hasher.update(chunk_start.to_be_bytes());
    hasher.update(chunk_count.to_be_bytes());
    IngressRoot::from(<[u8; HASH_SIZE]>::from(hasher.finalize()))
}

fn reference_root(
    geometry: Geometry,
    commitment: &DataCommitment,
    signer: &[u8; 20],
    chunks: &[Vec<u8>],
    chunk_start: u32,
    chunk_end: u32,
) -> IngressRoot {
    let range_root = rfc_root(ingress_leaves(
        geometry,
        signer,
        chunks,
        chunk_start,
        chunk_end,
    ));
    reference_final_root(
        &range_root,
        commitment,
        signer,
        chunk_start,
        chunk_end - chunk_start,
    )
}

fn build_root(
    geometry: Geometry,
    commitment: DataCommitment,
    data_size: u64,
    signer: [u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunks: &[Vec<u8>],
) -> IngressRoot {
    let mut builder = IngressTreeBuilder::new(
        geometry,
        commitment,
        data_size,
        signer,
        chunk_start,
        chunk_end,
    )
    .unwrap();
    for chunk_index in chunk_start..chunk_end {
        builder
            .push_chunk(&chunks[usize::try_from(chunk_index).unwrap()])
            .unwrap();
    }
    builder.finish().unwrap()
}

#[test]
fn builder_matches_reference_for_rfc_shapes() {
    for geometry in [Geometry::TESTING, Geometry::MAINNET] {
        for chunk_count in [1_u32, 2, 3, 4, 5, 8, 9, 16, 17] {
            let data_size = u64::from(chunk_count) * geometry.chunk_size();
            let chunks = chunks(geometry, data_size);
            let data = chunks.concat();
            let commitment = DataTree::from_bytes(geometry, &data)
                .unwrap()
                .data_commitment();
            assert_eq!(
                build_root(
                    geometry,
                    commitment,
                    data_size,
                    SIGNER,
                    0,
                    chunk_count,
                    &chunks,
                ),
                reference_root(geometry, &commitment, &SIGNER, &chunks, 0, chunk_count,),
                "geometry={geometry:?}, chunk_count={chunk_count}",
            );
        }
    }
}

#[test]
fn middle_range_and_short_final_chunk_match_reference() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size() * 6 - 13;
    let chunks = chunks(geometry, data_size);
    let commitment = DataTree::from_bytes(geometry, &chunks.concat())
        .unwrap()
        .data_commitment();
    let actual = build_root(geometry, commitment, data_size, SIGNER, 1, 6, &chunks);
    let expected = reference_root(geometry, &commitment, &SIGNER, &chunks, 1, 6);
    assert_eq!(actual, expected);
    assert_ne!(
        signer_chunk_root(geometry, &SIGNER, chunks.last().unwrap()),
        signer_chunk_root(geometry, &[0x32; 20], chunks.last().unwrap())
    );
}

#[test]
fn roots_streamed_from_bytes_and_chunk_roots_are_equal() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size() * 5 - 3;
    let chunks = chunks(geometry, data_size);
    let commitment = DataTree::from_bytes(geometry, &chunks.concat())
        .unwrap()
        .data_commitment();
    let from_bytes = build_root(geometry, commitment, data_size, SIGNER, 0, 5, &chunks);
    let mut from_roots =
        IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, 0, 5).unwrap();
    for bytes in &chunks {
        from_roots
            .push_signer_chunk_root(
                signer_chunk_root(geometry, &SIGNER, bytes),
                u64::try_from(bytes.len()).unwrap(),
            )
            .unwrap();
    }
    assert_eq!(from_roots.finish().unwrap(), from_bytes);
}

#[test]
fn builder_rejects_bad_ranges_counts_and_lengths() {
    let geometry = Geometry::TESTING;
    let data_size = 65;
    let data = super::pattern(usize::try_from(data_size).unwrap());
    let commitment = DataTree::from_bytes(geometry, &data)
        .unwrap()
        .data_commitment();
    for (start, end) in [(0, 0), (2, 2), (2, 1), (0, 4)] {
        assert!(matches!(
            IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, start, end),
            Err(BuildError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }

    let chunks = chunks(geometry, data_size);
    let mut missing =
        IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, 0, 3).unwrap();
    missing.push_chunk(&chunks[0]).unwrap();
    assert!(matches!(
        missing.finish(),
        Err(BuildError::WrongChunkCount {
            expected: 3,
            actual: 1
        })
    ));

    let mut wrong_length =
        IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, 0, 3).unwrap();
    assert!(matches!(
        wrong_length.push_chunk(&chunks[0][..31]),
        Err(BuildError::InvalidChunkLength {
            expected: 32,
            actual: 31
        })
    ));
    assert!(matches!(
        wrong_length.push_signer_chunk_root(NodeHash::from([7; HASH_SIZE]), 31),
        Err(BuildError::InvalidChunkLength {
            expected: 32,
            actual: 31
        })
    ));

    for bytes in &chunks {
        wrong_length.push_chunk(bytes).unwrap();
    }
    assert!(matches!(
        wrong_length.push_chunk(&[0; 1]),
        Err(BuildError::WrongChunkCount {
            expected: 3,
            actual: 4
        })
    ));
    assert!(matches!(
        wrong_length.push_signer_chunk_root(NodeHash::from([8; HASH_SIZE]), 1),
        Err(BuildError::WrongChunkCount {
            expected: 3,
            actual: 4
        })
    ));

    assert_eq!(
        IngressTreeBuilder::new(geometry, commitment, 0, SIGNER, 0, 1).unwrap_err(),
        BuildError::Size(SizeError::DataSizeOutOfRange {
            data_size: 0,
            max_data_size: geometry.max_data_size(),
        })
    );
    assert_eq!(
        IngressTreeBuilder::new(
            geometry,
            commitment,
            geometry.max_data_size() + 1,
            SIGNER,
            0,
            1,
        )
        .unwrap_err(),
        BuildError::Size(SizeError::DataSizeOutOfRange {
            data_size: geometry.max_data_size() + 1,
            max_data_size: geometry.max_data_size(),
        })
    );

    let short_data_size = geometry.chunk_size() + 1;
    let short_data = super::pattern(usize::try_from(short_data_size).unwrap());
    let short_commitment = DataTree::from_bytes(geometry, &short_data)
        .unwrap()
        .data_commitment();
    let mut padded =
        IngressTreeBuilder::new(geometry, short_commitment, short_data_size, SIGNER, 1, 2).unwrap();
    assert_eq!(
        padded.push_chunk(&[short_data[32], 0, 0, 0, 0, 0, 0, 0]),
        Err(BuildError::InvalidChunkLength {
            expected: 1,
            actual: 8,
        })
    );
}

struct OpeningFixture {
    geometry: Geometry,
    data_size: u64,
    chunks: Vec<Vec<u8>>,
    tree: DataTree,
    commitment: DataCommitment,
    ingress_root: IngressRoot,
    chunk_start: u32,
    chunk_end: u32,
}

impl OpeningFixture {
    fn new() -> Self {
        let geometry = Geometry::TESTING;
        let data_size = geometry.chunk_size() * 5 - 15;
        Self::with(geometry, data_size, 1, 5)
    }

    fn with(geometry: Geometry, data_size: u64, chunk_start: u32, chunk_end: u32) -> Self {
        let chunks = chunks(geometry, data_size);
        let tree = DataTree::from_bytes(geometry, &chunks.concat()).unwrap();
        let commitment = tree.data_commitment();
        let ingress_root = build_root(
            geometry,
            commitment,
            data_size,
            SIGNER,
            chunk_start,
            chunk_end,
            &chunks,
        );
        Self {
            geometry,
            data_size,
            chunks,
            tree,
            commitment,
            ingress_root,
            chunk_start,
            chunk_end,
        }
    }

    fn signer_root(&self, chunk_index: u32) -> NodeHash {
        signer_chunk_root(
            self.geometry,
            &SIGNER,
            &self.chunks[usize::try_from(chunk_index).unwrap()],
        )
    }

    fn ingress_chunk_path(&self, chunk_index: u32) -> Vec<u8> {
        let leaves = ingress_leaves(
            self.geometry,
            &SIGNER,
            &self.chunks,
            self.chunk_start,
            self.chunk_end,
        );
        let relative = usize::try_from(chunk_index - self.chunk_start).unwrap();
        let mut path = chunk_root_item(chunk_index, &self.signer_root(chunk_index));
        for hash in rfc_path(&leaves, relative) {
            path.extend_from_slice(hash.as_bytes());
        }
        path
    }

    fn ingress_segment_path(&self, chunk_index: u32, segment_index: u32) -> Vec<u8> {
        let bytes = &self.chunks[usize::try_from(chunk_index).unwrap()];
        let segment_size = usize::try_from(self.geometry.segment_size()).unwrap();
        let mut layer = (0..self.geometry.segments_per_chunk())
            .map(|index| {
                let start = usize::try_from(index).unwrap() * segment_size;
                if start >= bytes.len() {
                    ingress_empty(&SIGNER, SubtreeHeight::new(0).unwrap())
                } else {
                    let end = start.saturating_add(segment_size).min(bytes.len());
                    ingress_segment_leaf(&SIGNER, &bytes[start..end])
                }
            })
            .collect::<Vec<_>>();
        let mut index = usize::try_from(segment_index).unwrap();
        let mut path = Vec::new();
        while layer.len() > 1 {
            path.extend_from_slice(layer[index ^ 1].as_bytes());
            layer = layer
                .chunks_exact(2)
                .map(|pair| ingress_node(&pair[0], &pair[1]))
                .collect();
            index >>= 1;
        }
        path.extend(self.ingress_chunk_path(chunk_index));
        path
    }
}

/// The ingress root that a segment path opens when no sibling is pinned, and the
/// path with the rebuilt signer chunk root.
fn open_malformed_segment_path(
    fixture: &OpeningFixture,
    chunk_index: u32,
    segment_index: u32,
    segment: &[u8],
    ingress_path: &[u8],
) -> (IngressRoot, Vec<u8>) {
    let in_chunk_bytes = usize::try_from(fixture.geometry.height()).unwrap() * HASH_SIZE;
    let mut chunk_root = ingress_segment_leaf(&SIGNER, segment);
    let mut node_index = segment_index;
    for sibling in ingress_path[..in_chunk_bytes].chunks_exact(HASH_SIZE) {
        let sibling = NodeHash::from(<[u8; HASH_SIZE]>::try_from(sibling).unwrap());
        chunk_root = if node_index & 1 == 0 {
            ingress_node(&chunk_root, &sibling)
        } else {
            ingress_node(&sibling, &chunk_root)
        };
        node_index >>= 1;
    }
    let mut leaves = ingress_leaves(
        fixture.geometry,
        &SIGNER,
        &fixture.chunks,
        fixture.chunk_start,
        fixture.chunk_end,
    );
    leaves[usize::try_from(chunk_index - fixture.chunk_start).unwrap()] =
        ingress_chunk_leaf(chunk_index, &chunk_root);
    let mut path = ingress_path.to_vec();
    path[in_chunk_bytes..in_chunk_bytes + CHUNK_ROOT_ITEM_SIZE]
        .copy_from_slice(&chunk_root_item(chunk_index, &chunk_root));
    let root = reference_final_root(
        &rfc_root(leaves),
        &fixture.commitment,
        &SIGNER,
        fixture.chunk_start,
        fixture.chunk_end - fixture.chunk_start,
    );
    (root, path)
}

fn assert_malicious_empty_sibling_rejected(
    fixture: &OpeningFixture,
    chunk_index: u32,
    segment_index: u32,
    level: u32,
    replacement: NodeHash,
) {
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    let segment_size = usize::try_from(fixture.geometry.segment_size()).unwrap();
    let start = usize::try_from(segment_index).unwrap() * segment_size;
    let length = usize::try_from(
        fixture
            .geometry
            .segment_len(fixture.data_size, chunk_index, segment_index)
            .unwrap(),
    )
    .unwrap();
    let segment = &chunk[start..start + length];
    let data_path = fixture
        .tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap();
    let mut ingress_path = fixture.ingress_segment_path(chunk_index, segment_index);
    let offset = usize::try_from(level).unwrap() * HASH_SIZE;
    ingress_path[offset..offset + HASH_SIZE].copy_from_slice(replacement.as_bytes());
    let (malicious_root, ingress_path) =
        open_malformed_segment_path(fixture, chunk_index, segment_index, segment, &ingress_path);
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &malicious_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
}

#[test]
fn ingress_segment_pins_wholly_empty_siblings_to_the_signer() {
    let level_zero = OpeningFixture::new();
    let other_signer = [0x32; 20];
    for replacement in [
        NodeHash::from([0x7b; HASH_SIZE]),
        empty(SubtreeHeight::new(0).unwrap()),
        ingress_empty(&other_signer, SubtreeHeight::new(0).unwrap()),
    ] {
        assert_malicious_empty_sibling_rejected(&level_zero, 4, 2, 0, replacement);
    }

    let higher_level = OpeningFixture::with(Geometry::TESTING, 1, 0, 1);
    for replacement in [
        NodeHash::from([0x7c; HASH_SIZE]),
        empty(SubtreeHeight::new(1).unwrap()),
        ingress_empty(&other_signer, SubtreeHeight::new(1).unwrap()),
    ] {
        assert_malicious_empty_sibling_rejected(&higher_level, 0, 0, 1, replacement);
    }
}

#[test]
fn paired_chunk_and_segment_openings_verify_both_roots() {
    let fixture = OpeningFixture::new();
    let chunk_index = 2;
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    verify_ingress_chunk(
        &fixture.geometry,
        &fixture.commitment,
        fixture.data_size,
        &fixture.ingress_root,
        &SIGNER,
        fixture.chunk_start,
        fixture.chunk_end,
        chunk_index,
        chunk,
        &fixture.tree.chunk_proof(chunk_index).unwrap(),
        &fixture.ingress_chunk_path(chunk_index),
    )
    .unwrap();

    let chunk_index = 4;
    let segment_index = 1;
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    let segment_size = usize::try_from(fixture.geometry.segment_size()).unwrap();
    let start = usize::try_from(segment_index).unwrap() * segment_size;
    let length = usize::try_from(
        fixture
            .geometry
            .segment_len(fixture.data_size, chunk_index, segment_index)
            .unwrap(),
    )
    .unwrap();
    verify_ingress_segment(
        &fixture.geometry,
        &fixture.commitment,
        fixture.data_size,
        &fixture.ingress_root,
        &SIGNER,
        fixture.chunk_start,
        fixture.chunk_end,
        chunk_index,
        segment_index,
        &chunk[start..start + length],
        &fixture
            .tree
            .segment_proof(chunk_index, segment_index, chunk)
            .unwrap(),
        &fixture.ingress_segment_path(chunk_index, segment_index),
    )
    .unwrap();
}

#[test]
fn one_chunk_ingress_path_is_the_index_and_the_signer_root() {
    let geometry = Geometry::TESTING;
    let data_size = 7;
    let chunks = chunks(geometry, data_size);
    let tree = DataTree::from_bytes(geometry, &chunks[0]).unwrap();
    let commitment = tree.data_commitment();
    let root = build_root(geometry, commitment, data_size, SIGNER, 0, 1, &chunks);
    let ingress_path = chunk_root_item(0, &signer_chunk_root(geometry, &SIGNER, &chunks[0]));
    verify_ingress_chunk(
        &geometry,
        &commitment,
        data_size,
        &root,
        &SIGNER,
        0,
        1,
        0,
        &chunks[0],
        &tree.chunk_proof(0).unwrap(),
        &ingress_path,
    )
    .unwrap();

    let segment_index = 0;
    let segment_length =
        usize::try_from(geometry.segment_len(data_size, 0, segment_index).unwrap()).unwrap();
    let data_path = tree.segment_proof(0, segment_index, &chunks[0]).unwrap();
    let ingress_path =
        OpeningFixture::with(geometry, data_size, 0, 1).ingress_segment_path(0, segment_index);
    verify_ingress_segment(
        &geometry,
        &commitment,
        data_size,
        &root,
        &SIGNER,
        0,
        1,
        0,
        segment_index,
        &chunks[0][..segment_length],
        &data_path,
        &ingress_path,
    )
    .unwrap();
    assert_eq!(
        verify_ingress_segment(
            &geometry,
            &commitment,
            data_size,
            &root,
            &SIGNER,
            0,
            1,
            0,
            segment_index,
            &chunks[0][..segment_length],
            &data_path,
            &ingress_path[..ingress_path.len() - HASH_SIZE],
        ),
        Err(VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE
                + usize::try_from(geometry.height()).unwrap() * HASH_SIZE,
            actual: ingress_path.len() - HASH_SIZE,
        })
    );
}

fn assert_chunk_fails(fixture: &OpeningFixture, mutate: impl FnOnce(&mut ChunkAttempt)) {
    let mut attempt = chunk_attempt(fixture, 2);
    mutate(&mut attempt);
    assert!(chunk_result(&attempt).is_err());
}

struct ChunkAttempt {
    geometry: Geometry,
    commitment: DataCommitment,
    data_size: u64,
    ingress_root: IngressRoot,
    signer: [u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    bytes: Vec<u8>,
    data_path: Vec<u8>,
    ingress_path: Vec<u8>,
}

#[test]
fn chunk_opening_rejects_all_bound_fields_and_path_defects() {
    let fixture = OpeningFixture::new();
    assert_chunk_fails(&fixture, |attempt| attempt.signer[0] ^= 1);
    assert_chunk_fails(&fixture, |attempt| attempt.data_size = 0);
    assert_chunk_fails(&fixture, |attempt| {
        attempt.commitment = DataCommitment::from([0x71; HASH_SIZE]);
    });
    assert_chunk_fails(&fixture, |attempt| attempt.chunk_start = 0);
    assert_chunk_fails(&fixture, |attempt| attempt.chunk_end = 4);
    assert_chunk_fails(&fixture, |attempt| {
        attempt.geometry = Geometry::new(32, 2).unwrap()
    });
    assert_chunk_fails(&fixture, |attempt| attempt.chunk_index = 0);
    assert_chunk_fails(&fixture, |attempt| {
        let _ = attempt.bytes.pop();
    });
    assert_chunk_fails(&fixture, |attempt| attempt.data_path.truncate(HASH_SIZE));
    assert_chunk_fails(&fixture, |attempt| attempt.data_path.extend([0; HASH_SIZE]));
    assert_chunk_fails(&fixture, |attempt| attempt.ingress_path.truncate(HASH_SIZE));
    assert_chunk_fails(&fixture, |attempt| {
        attempt.ingress_path.extend([0; HASH_SIZE])
    });
    assert_chunk_fails(&fixture, |attempt| attempt.data_path[0] ^= 1);
    assert_chunk_fails(&fixture, |attempt| {
        let last = attempt.ingress_path.len() - 1;
        attempt.ingress_path[last] ^= 1;
    });
}

#[test]
fn segment_opening_rejects_padding_segment_other_chunk_and_corrupted_paths() {
    let fixture = OpeningFixture::new();
    let chunk_index = 4;
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    let padding_index = 3;
    let data_path = fixture
        .tree
        .segment_proof(chunk_index, padding_index, chunk)
        .unwrap();
    let ingress_path = fixture.ingress_segment_path(chunk_index, padding_index);
    assert!(matches!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            padding_index,
            &[],
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange { .. }))
    ));

    let segment_index = 1;
    let segment_length = usize::try_from(
        fixture
            .geometry
            .segment_len(fixture.data_size, chunk_index, segment_index)
            .unwrap(),
    )
    .unwrap();
    let segment_start = usize::try_from(segment_index).unwrap()
        * usize::try_from(fixture.geometry.segment_size()).unwrap();
    let segment = &chunk[segment_start..segment_start + segment_length];
    let other_segment = &fixture.chunks[3][segment_start..segment_start + segment_length];
    let other_chunk_data_path = fixture
        .tree
        .segment_proof(3, segment_index, &fixture.chunks[3])
        .unwrap();
    assert!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            other_segment,
            &other_chunk_data_path,
            &fixture.ingress_segment_path(chunk_index, segment_index),
        )
        .is_err()
    );

    let data_path = fixture
        .tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap();
    let mut ingress_path = fixture.ingress_segment_path(chunk_index, segment_index);
    ingress_path[HASH_SIZE] ^= 1;
    assert!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            &data_path,
            &ingress_path,
        )
        .is_err()
    );

    let valid_ingress_path = fixture.ingress_segment_path(chunk_index, segment_index);
    let rejects_paths = |data_path: &[u8], ingress_path: &[u8]| {
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            data_path,
            ingress_path,
        )
        .is_err()
    };
    let mut truncated_data_path = data_path.clone().into_bytes();
    truncated_data_path.truncate(truncated_data_path.len() - HASH_SIZE);
    assert!(rejects_paths(&truncated_data_path, &valid_ingress_path));
    let mut extra_data_path = data_path.clone().into_bytes();
    extra_data_path.extend([0; HASH_SIZE]);
    assert!(rejects_paths(&extra_data_path, &valid_ingress_path));
    let mut truncated_ingress_path = valid_ingress_path.clone();
    truncated_ingress_path.truncate(truncated_ingress_path.len() - HASH_SIZE);
    assert!(rejects_paths(&data_path, &truncated_ingress_path));
    let mut extra_ingress_path = valid_ingress_path;
    extra_ingress_path.extend([0; HASH_SIZE]);
    assert!(rejects_paths(&data_path, &extra_ingress_path));

    let mut other_chunk_data_path = other_chunk_data_path.into_bytes();
    other_chunk_data_path.push(0);
    assert!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            &other_chunk_data_path,
            &fixture.ingress_segment_path(chunk_index, segment_index),
        )
        .is_err()
    );
}

#[test]
fn segment_opening_checks_data_indexes_before_hashing_ingress_root() {
    let fixture = OpeningFixture::new();
    let chunk_index = 4;
    let segment_index = 0;
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    let segment_length = usize::try_from(
        fixture
            .geometry
            .segment_len(fixture.data_size, chunk_index, segment_index)
            .unwrap(),
    )
    .unwrap();
    let segment = &chunk[..segment_length];
    let valid_data_path = fixture
        .tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap();
    let in_chunk_bytes = usize::try_from(fixture.geometry.height()).unwrap() * HASH_SIZE;

    // Corrupt one byte of the signer chunk root inside `ingress_path`, keeping
    // both lengths and the ingress chunk index valid.
    let mut bad_signer_root_ingress_path = fixture.ingress_segment_path(chunk_index, segment_index);
    bad_signer_root_ingress_path[in_chunk_bytes + size_of::<u32>()] ^= 1;

    // Mismatched in-range `be16(s)` must report `SegmentIndexMismatch`, not `CommitmentMismatch`.
    let mut mismatched_segment = valid_data_path.clone().into_bytes();
    mismatched_segment[..crate::SEGMENT_INDEX_LEN].copy_from_slice(&1_u16.to_be_bytes());
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            &mismatched_segment,
            &bad_signer_root_ingress_path,
        ),
        Err(VerifyError::SegmentIndexMismatch {
            expected: segment_index,
            actual: 1,
        })
    );

    // Out-of-range `be16(s) == SPC` must report `SegmentIndexOutOfRange`, not `CommitmentMismatch`.
    let spc = fixture.geometry.segments_per_chunk();
    let mut oob_segment = valid_data_path.clone().into_bytes();
    oob_segment[..crate::SEGMENT_INDEX_LEN]
        .copy_from_slice(&u16::try_from(spc).unwrap().to_be_bytes());
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            &oob_segment,
            &bad_signer_root_ingress_path,
        ),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: spc,
            segments_per_chunk: spc,
        }))
    );

    // Wrong data `be32(c)` with a bad signer root must report `ChunkIndexMismatch`,
    // not `CommitmentMismatch`.
    let mut wrong_data_chunk = valid_data_path.into_bytes();
    let data_chunk_index_offset = crate::SEGMENT_INDEX_LEN + in_chunk_bytes;
    wrong_data_chunk[data_chunk_index_offset..data_chunk_index_offset + size_of::<u32>()]
        .copy_from_slice(&(chunk_index + 1).to_be_bytes());
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            segment,
            &wrong_data_chunk,
            &bad_signer_root_ingress_path,
        ),
        Err(VerifyError::ChunkIndexMismatch {
            expected: chunk_index,
            actual: chunk_index + 1,
        })
    );
}

#[test]
fn primitive_hashes_are_signer_index_geometry_and_range_bound() {
    let geometry = Geometry::TESTING;
    let data_size = 65;
    let data = super::pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    assert_ne!(
        ingress_segment_leaf(&SIGNER, b"segment"),
        ingress_segment_leaf(&[0x32; 20], b"segment")
    );
    let root = NodeHash::from([0x44; HASH_SIZE]);
    assert_ne!(ingress_chunk_leaf(0, &root), ingress_chunk_leaf(1, &root));

    let expected = hash_ingress_root(&root, &commitment, &SIGNER, 0, 2);
    assert_eq!(
        expected,
        reference_final_root(&root, &commitment, &SIGNER, 0, 2)
    );
    // The size and the geometry are bound through the commitment (spec §12.3).
    let other_geometry = Geometry::new(32, 2).unwrap();
    let other_chunk_size = Geometry::new(16, 4).unwrap();
    let commitments = [
        DataCommitment::from([0x45; HASH_SIZE]),
        data_commitment(&geometry, &tree.data_root(), data_size + 1),
        data_commitment(&other_geometry, &tree.data_root(), data_size),
        data_commitment(&other_chunk_size, &tree.data_root(), data_size),
    ];
    for other in &commitments {
        assert_ne!(expected, hash_ingress_root(&root, other, &SIGNER, 0, 2));
    }
    for (signer, chunk_start, chunk_count) in [([0x32; 20], 0, 2), (SIGNER, 1, 2), (SIGNER, 0, 3)] {
        assert_ne!(
            expected,
            hash_ingress_root(&root, &commitment, &signer, chunk_start, chunk_count)
        );
    }
    let other_range_root = NodeHash::from([0x46; HASH_SIZE]);
    assert_ne!(
        expected,
        hash_ingress_root(&other_range_root, &commitment, &SIGNER, 0, 2)
    );
}

#[test]
fn ingress_path_opens_the_signer_root_without_bytes() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size() * 9 - 15;
    for (chunk_start, chunk_end) in [(0, 9), (0, 1), (8, 9), (1, 4), (2, 9), (3, 8)] {
        let fixture = OpeningFixture::with(geometry, data_size, chunk_start, chunk_end);
        let signer_roots: Vec<NodeHash> = (chunk_start..chunk_end)
            .map(|chunk_index| fixture.signer_root(chunk_index))
            .collect();
        for chunk_index in chunk_start..chunk_end {
            let path =
                ingress_path_from_chunk_roots(chunk_start, &signer_roots, chunk_index).unwrap();
            assert_eq!(path.as_bytes(), fixture.ingress_chunk_path(chunk_index));
            assert_eq!(
                verify_ingress_chunk_root(
                    &geometry,
                    &fixture.tree.data_root(),
                    data_size,
                    &fixture.ingress_root,
                    &SIGNER,
                    chunk_start,
                    chunk_end,
                    chunk_index,
                    &path,
                ),
                Ok(fixture.signer_root(chunk_index)),
                "[{chunk_start}, {chunk_end}) c = {chunk_index}"
            );
        }
        for outside in [chunk_start.wrapping_sub(1), chunk_end] {
            assert_eq!(
                ingress_path_from_chunk_roots(chunk_start, &signer_roots, outside),
                Err(SizeError::ChunkIndexOutsideRange {
                    chunk_index: outside,
                    chunk_start,
                    chunk_count: signer_roots.len(),
                })
            );
        }
    }
    // A range that ends past `u32::MAX` has no chunk index for its last root.
    let two_roots = [NodeHash::from([1; HASH_SIZE]); 2];
    assert!(ingress_path_from_chunk_roots(u32::MAX, &two_roots, u32::MAX).is_err());
}

#[test]
fn ingress_path_without_bytes_rejects_every_changed_field() {
    let fixture = OpeningFixture::new();
    let root = fixture.tree.data_root();
    let path = fixture.ingress_chunk_path(2);
    let check = |root: &DataRoot,
                 data_size: u64,
                 ingress_root: &IngressRoot,
                 signer: &[u8; 20],
                 (chunk_start, chunk_end): (u32, u32),
                 chunk_index: u32,
                 path: &[u8]| {
        verify_ingress_chunk_root(
            &fixture.geometry,
            root,
            data_size,
            ingress_root,
            signer,
            chunk_start,
            chunk_end,
            chunk_index,
            path,
        )
    };
    let size = fixture.data_size;
    let ingress_root = &fixture.ingress_root;
    let mismatch = Err(VerifyError::CommitmentMismatch);
    check(&root, size, ingress_root, &SIGNER, (1, 5), 2, &path).unwrap();

    let other_root = DataRoot::from([9; HASH_SIZE]);
    let other_ingress = IngressRoot::from([9; HASH_SIZE]);
    let other_signer = [0x32; 20];
    assert_eq!(
        check(&other_root, size, ingress_root, &SIGNER, (1, 5), 2, &path),
        mismatch
    );
    assert_eq!(
        check(&root, size - 1, ingress_root, &SIGNER, (1, 5), 2, &path),
        mismatch
    );
    assert_eq!(
        check(&root, size, &other_ingress, &SIGNER, (1, 5), 2, &path),
        mismatch
    );
    assert_eq!(
        check(&root, size, ingress_root, &other_signer, (1, 5), 2, &path),
        mismatch
    );
    // A range with the same length of path, then one with another.
    assert_eq!(
        check(&root, size, ingress_root, &SIGNER, (0, 4), 2, &path),
        mismatch
    );
    assert!(matches!(
        check(&root, size, ingress_root, &SIGNER, (2, 3), 2, &path),
        Err(VerifyError::InvalidProofLength { .. })
    ));
    for range in [(2, 2), (4, 1), (1, 6)] {
        assert!(matches!(
            check(&root, size, ingress_root, &SIGNER, range, 2, &path),
            Err(VerifyError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }
    assert_eq!(
        check(&root, size, ingress_root, &SIGNER, (1, 5), 0, &path),
        mismatch,
        "the chunk is outside the range"
    );
    assert_eq!(
        check(&root, size, ingress_root, &SIGNER, (1, 5), 3, &path),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 3,
            actual: 2
        })
    );
    for bad_size in [0, fixture.geometry.max_data_size() + 1] {
        assert!(matches!(
            check(&root, bad_size, ingress_root, &SIGNER, (1, 5), 2, &path),
            Err(VerifyError::Size(SizeError::DataSizeOutOfRange { .. }))
        ));
    }
    for byte_index in 0..path.len() {
        let mut flipped = path.clone();
        flipped[byte_index] ^= 1;
        assert!(
            check(&root, size, ingress_root, &SIGNER, (1, 5), 2, &flipped).is_err(),
            "byte {byte_index}"
        );
    }
    for length in [
        0,
        path.len() - HASH_SIZE,
        path.len() - 4,
        path.len() + HASH_SIZE,
    ] {
        let mut resized = path.clone();
        resized.resize(length, 0);
        assert_eq!(
            check(&root, size, ingress_root, &SIGNER, (1, 5), 2, &resized),
            Err(VerifyError::InvalidProofLength {
                expected: path.len(),
                actual: length
            })
        );
    }
    // Same chunk size, another segment count. The path length stays.
    // The commitment does not.
    let other_geometry = Geometry::new(32, 2).unwrap();
    assert_eq!(
        verify_ingress_chunk_root(
            &other_geometry,
            &root,
            size,
            ingress_root,
            &SIGNER,
            1,
            5,
            2,
            &path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
}

#[test]
fn ingress_path_lengths_use_geometry_and_rfc_depth() {
    let fixture = OpeningFixture::new();
    let relative = 3;
    let count = fixture.chunk_end - fixture.chunk_start;
    assert_eq!(
        fixture.ingress_chunk_path(4).len(),
        CHUNK_ROOT_ITEM_SIZE
            + usize::try_from(depth(relative, count).unwrap()).unwrap() * HASH_SIZE
    );
    assert_eq!(
        fixture.ingress_segment_path(4, 1).len(),
        CHUNK_ROOT_ITEM_SIZE
            + usize::try_from(fixture.geometry.height() + depth(relative, count).unwrap()).unwrap()
                * HASH_SIZE
    );
}

fn chunk_result(attempt: &ChunkAttempt) -> Result<(), VerifyError> {
    verify_ingress_chunk(
        &attempt.geometry,
        &attempt.commitment,
        attempt.data_size,
        &attempt.ingress_root,
        &attempt.signer,
        attempt.chunk_start,
        attempt.chunk_end,
        attempt.chunk_index,
        &attempt.bytes,
        &attempt.data_path,
        &attempt.ingress_path,
    )
}

fn chunk_attempt(fixture: &OpeningFixture, chunk_index: u32) -> ChunkAttempt {
    ChunkAttempt {
        geometry: fixture.geometry,
        commitment: fixture.commitment,
        data_size: fixture.data_size,
        ingress_root: fixture.ingress_root,
        signer: SIGNER,
        chunk_start: fixture.chunk_start,
        chunk_end: fixture.chunk_end,
        chunk_index,
        bytes: fixture.chunks[usize::try_from(chunk_index).unwrap()].clone(),
        data_path: fixture.tree.chunk_proof(chunk_index).unwrap().into_bytes(),
        ingress_path: fixture.ingress_chunk_path(chunk_index),
    }
}

#[test]
fn chunk_opening_rejects_exact_negative_cases() {
    let fixture = OpeningFixture::new();

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.signer[0] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.bytes[0] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::ChunkRootMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_root = IngressRoot::from([0x91; HASH_SIZE]);
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_path[3] ^= 1;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 3
        })
    );

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_path[size_of::<u32>()] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    let last = attempt.ingress_path.len() - 1;
    attempt.ingress_path[last] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_path[3] ^= 1;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 3
        })
    );

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_path[size_of::<u32>()] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_size -= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_size = 0;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: 0,
            max_data_size: fixture.geometry.max_data_size(),
        }))
    );

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_size = fixture.geometry.max_data_size() + 1;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: fixture.geometry.max_data_size() + 1,
            max_data_size: fixture.geometry.max_data_size(),
        }))
    );

    for (chunk_start, chunk_end) in [(1, 1), (4, 2), (1, 6)] {
        let mut attempt = chunk_attempt(&fixture, 2);
        attempt.chunk_start = chunk_start;
        attempt.chunk_end = chunk_end;
        assert!(matches!(
            chunk_result(&attempt),
            Err(VerifyError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.chunk_index = 5;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 5,
            chunk_count: 5,
        }))
    );

    let mut attempt = chunk_attempt(&fixture, 1);
    attempt.chunk_index = 2;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 1
        })
    );

    let outside_range =
        OpeningFixture::with(Geometry::TESTING, Geometry::TESTING.chunk_size() * 6, 1, 4);
    let mut attempt = chunk_attempt(&outside_range, 2);
    attempt.chunk_index = 4;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let segment_size = usize::try_from(outside_range.geometry.segment_size()).unwrap();
    assert_eq!(
        verify_ingress_segment(
            &outside_range.geometry,
            &outside_range.commitment,
            outside_range.data_size,
            &outside_range.ingress_root,
            &SIGNER,
            outside_range.chunk_start,
            outside_range.chunk_end,
            4,
            0,
            &outside_range.chunks[2][..segment_size],
            &outside_range
                .tree
                .segment_proof(2, 0, &outside_range.chunks[2])
                .unwrap(),
            &outside_range.ingress_segment_path(2, 0),
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.chunk_start = 0;
    attempt.chunk_end = 4;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    for ingress in [false, true] {
        for extra in [false, true] {
            let mut attempt = chunk_attempt(&fixture, 2);
            let path = if ingress {
                &mut attempt.ingress_path
            } else {
                &mut attempt.data_path
            };
            let expected = path.len();
            let actual = if extra {
                path.extend([0; HASH_SIZE]);
                expected + HASH_SIZE
            } else {
                path.truncate(expected - HASH_SIZE);
                expected - HASH_SIZE
            };
            assert_eq!(
                chunk_result(&attempt),
                Err(VerifyError::InvalidProofLength { expected, actual })
            );
        }
    }

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_path.push(0);
    assert!(matches!(
        chunk_result(&attempt),
        Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE == 5
    ));
    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_path.push(0);
    assert!(matches!(
        chunk_result(&attempt),
        Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE == 5
    ));

    let one = OpeningFixture::with(Geometry::TESTING, 7, 0, 1);
    let mut attempt = chunk_attempt(&one, 0);
    attempt.ingress_path.clear();
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE,
            actual: 0,
        })
    );
}

#[test]
fn paired_openings_bind_the_commitment_even_for_identical_opened_bytes() {
    let fixture = OpeningFixture::new();
    let mut other_data = fixture.chunks.concat();
    other_data[0] ^= 1;
    let other_tree = DataTree::from_bytes(fixture.geometry, &other_data).unwrap();
    let other_commitment = other_tree.data_commitment();

    let mut chunk = chunk_attempt(&fixture, 2);
    chunk.commitment = other_commitment;
    chunk.data_path = other_tree.chunk_proof(2).unwrap().into_bytes();
    assert_eq!(chunk_result(&chunk), Err(VerifyError::CommitmentMismatch));

    let chunk_index = 2;
    let segment_index = 1;
    let bytes = &fixture.chunks[2][8..16];
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &other_commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            chunk_index,
            segment_index,
            bytes,
            &other_tree
                .segment_proof(chunk_index, segment_index, &fixture.chunks[2])
                .unwrap(),
            &fixture.ingress_segment_path(chunk_index, segment_index),
        ),
        Err(VerifyError::CommitmentMismatch)
    );
}

#[test]
fn segment_opening_rejects_exact_negative_cases() {
    let fixture = OpeningFixture::new();
    let chunk_index = 2;
    let segment_index = 0;
    let segment = &fixture.chunks[2][..8];
    let data_path = fixture
        .tree
        .segment_proof(chunk_index, segment_index, &fixture.chunks[2])
        .unwrap()
        .into_bytes();
    let ingress_path = fixture.ingress_segment_path(chunk_index, segment_index);
    let check = |signer: &[u8; 20],
                 data_size: u64,
                 root: &IngressRoot,
                 start: u32,
                 end: u32,
                 chunk: u32,
                 segment_index: u32,
                 bytes: &[u8],
                 data_path: &[u8],
                 ingress_path: &[u8]| {
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            data_size,
            root,
            signer,
            start,
            end,
            chunk,
            segment_index,
            bytes,
            data_path,
            ingress_path,
        )
    };

    assert_eq!(
        verify_ingress_segment(
            &Geometry::new(32, 2).unwrap(),
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            1,
            5,
            2,
            0,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::InvalidSegmentLength {
            expected: 16,
            actual: 8,
        })
    );

    for bad_size in [0, fixture.geometry.max_data_size() + 1] {
        assert_eq!(
            check(
                &SIGNER,
                bad_size,
                &fixture.ingress_root,
                1,
                5,
                2,
                0,
                segment,
                &data_path,
                &ingress_path,
            ),
            Err(VerifyError::Size(SizeError::DataSizeOutOfRange {
                data_size: bad_size,
                max_data_size: fixture.geometry.max_data_size(),
            }))
        );
    }
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size - 1,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            5,
            0,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 5,
            chunk_count: 5,
        }))
    );

    assert_eq!(
        check(
            &[0x32; 20],
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &IngressRoot::from([0x93; HASH_SIZE]),
            1,
            5,
            2,
            0,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    let mut corrupted = data_path.clone();
    // The first in-chunk sibling. Byte 0 is `be16(s)`, not a sibling.
    corrupted[crate::SEGMENT_INDEX_LEN] ^= 1;
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            segment,
            &corrupted,
            &ingress_path,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
    let mut corrupted = ingress_path.clone();
    corrupted[usize::try_from(fixture.geometry.height()).unwrap() * HASH_SIZE + 3] ^= 1;
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            segment,
            &data_path,
            &corrupted,
        ),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 3
        })
    );
    let mut corrupted = ingress_path.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 1;
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            segment,
            &data_path,
            &corrupted,
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    let mut altered = segment.to_vec();
    altered[0] ^= 1;
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            &altered,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );

    let other_path = fixture
        .tree
        .segment_proof(1, 0, &fixture.chunks[1])
        .unwrap();
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            0,
            &fixture.chunks[1][..8],
            &other_path,
            &fixture.ingress_segment_path(1, 0),
        ),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 1
        })
    );
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            1,
            5,
            2,
            1,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::SegmentIndexMismatch {
            expected: 1,
            actual: 0
        })
    );
    for bad_index in [fixture.geometry.segments_per_chunk(), u32::MAX] {
        assert_eq!(
            check(
                &SIGNER,
                fixture.data_size,
                &fixture.ingress_root,
                1,
                5,
                2,
                bad_index,
                segment,
                &data_path,
                &ingress_path,
            ),
            Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
                segment_index: bad_index,
                segments_per_chunk: fixture.geometry.segments_per_chunk(),
            }))
        );
    }

    for (start, end) in [(1, 1), (4, 2), (1, 6)] {
        assert!(matches!(
            check(
                &SIGNER,
                fixture.data_size,
                &fixture.ingress_root,
                start,
                end,
                2,
                0,
                segment,
                &data_path,
                &ingress_path,
            ),
            Err(VerifyError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }
    assert_eq!(
        check(
            &SIGNER,
            fixture.data_size,
            &fixture.ingress_root,
            0,
            4,
            2,
            0,
            segment,
            &data_path,
            &ingress_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    for corrupt_ingress_path in [false, true] {
        let mut bad_data = data_path.clone();
        let mut bad_ingress = ingress_path.clone();
        if corrupt_ingress_path {
            bad_ingress.push(0);
        } else {
            bad_data.push(0);
        }
        assert!(matches!(
            check(
                &SIGNER,
                fixture.data_size,
                &fixture.ingress_root,
                1,
                5,
                2,
                0,
                segment,
                &bad_data,
                &bad_ingress,
            ),
            Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE
                == if corrupt_ingress_path {
                    (CHUNK_ROOT_ITEM_SIZE + 1) % HASH_SIZE
                } else {
                    (CHUNK_ROOT_ITEM_SIZE + crate::SEGMENT_INDEX_LEN + 1) % HASH_SIZE
                }
        ));
    }

    for ingress in [false, true] {
        for extra in [false, true] {
            let mut bad_data = data_path.clone();
            let mut bad_ingress = ingress_path.clone();
            let path = if ingress {
                &mut bad_ingress
            } else {
                &mut bad_data
            };
            let expected = path.len();
            let actual = if extra {
                path.extend([0; HASH_SIZE]);
                expected + HASH_SIZE
            } else {
                path.truncate(expected - HASH_SIZE);
                expected - HASH_SIZE
            };
            assert_eq!(
                check(
                    &SIGNER,
                    fixture.data_size,
                    &fixture.ingress_root,
                    1,
                    5,
                    2,
                    0,
                    segment,
                    &bad_data,
                    &bad_ingress,
                ),
                Err(VerifyError::InvalidProofLength { expected, actual })
            );
        }
    }

    let short_index = 4;
    let short_segment = 2;
    let short_chunk = &fixture.chunks[4];
    let short_data_path = fixture
        .tree
        .segment_proof(short_index, short_segment, short_chunk)
        .unwrap();
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &fixture.ingress_root,
            &SIGNER,
            1,
            5,
            short_index,
            short_segment,
            &[0; 8],
            &short_data_path,
            &fixture.ingress_segment_path(short_index, short_segment),
        ),
        Err(VerifyError::InvalidSegmentLength {
            expected: 1,
            actual: 8,
        })
    );
}

fn assert_paired_opening(
    geometry: Geometry,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    segment_index: u32,
) {
    let fixture = OpeningFixture::with(geometry, data_size, chunk_start, chunk_end);
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    verify_ingress_chunk(
        &geometry,
        &fixture.commitment,
        data_size,
        &fixture.ingress_root,
        &SIGNER,
        chunk_start,
        chunk_end,
        chunk_index,
        chunk,
        &fixture.tree.chunk_proof(chunk_index).unwrap(),
        &fixture.ingress_chunk_path(chunk_index),
    )
    .unwrap();
    let segment_size = usize::try_from(geometry.segment_size()).unwrap();
    let start = usize::try_from(segment_index).unwrap() * segment_size;
    let length = usize::try_from(
        geometry
            .segment_len(data_size, chunk_index, segment_index)
            .unwrap(),
    )
    .unwrap();
    verify_ingress_segment(
        &geometry,
        &fixture.commitment,
        data_size,
        &fixture.ingress_root,
        &SIGNER,
        chunk_start,
        chunk_end,
        chunk_index,
        segment_index,
        &chunk[start..start + length],
        &fixture
            .tree
            .segment_proof(chunk_index, segment_index, chunk)
            .unwrap(),
        &fixture.ingress_segment_path(chunk_index, segment_index),
    )
    .unwrap();
}

#[test]
fn paired_openings_cover_mainnet_odd_ranges_and_geometry_heights() {
    assert_paired_opening(
        Geometry::MAINNET,
        Geometry::MAINNET.chunk_size() * 3 - 17,
        0,
        3,
        2,
        1,
    );
    let one = Geometry::new(8, 1).unwrap();
    assert_paired_opening(one, 23, 0, 3, 2, 0);
    let many = Geometry::new(256, 256).unwrap();
    assert_paired_opening(many, 3 * 256 - 1, 0, 3, 2, 254);
}

#[test]
fn ingress_boundaries_cover_max_indexes_and_sizes() {
    let max_index = Geometry::new(4, 1).unwrap();
    let data_size = max_index.max_data_size();
    let commitment = DataCommitment::from([0x44; HASH_SIZE]);
    let start = u32::MAX - 1;
    let end = u32::MAX;
    for rejected_size in [0, data_size + 1] {
        assert_eq!(
            IngressTreeBuilder::new(max_index, commitment, rejected_size, SIGNER, start, end)
                .unwrap_err(),
            BuildError::Size(SizeError::DataSizeOutOfRange {
                data_size: rejected_size,
                max_data_size: data_size,
            })
        );
    }
    let mut builder =
        IngressTreeBuilder::new(max_index, commitment, data_size, SIGNER, start, end).unwrap();
    builder
        .push_signer_chunk_root(NodeHash::from([0x55; HASH_SIZE]), 4)
        .unwrap();
    builder.finish().unwrap();

    // The largest chunk size whose `MAX_CHUNK_COUNT` chunks still fit `u64`.
    let near_u64 = Geometry::new(u64::MAX / u64::from(crate::MAX_CHUNK_COUNT), 1).unwrap();
    let first_chunk_len = near_u64.chunk_size();
    for data_size in [u64::MAX - 1, u64::MAX] {
        let mut builder =
            IngressTreeBuilder::new(near_u64, commitment, data_size, SIGNER, 0, 1).unwrap();
        builder
            .push_signer_chunk_root(NodeHash::from([0x56; HASH_SIZE]), first_chunk_len)
            .unwrap();
        builder.finish().unwrap();
        assert_eq!(
            verify_ingress_chunk(
                &near_u64,
                &commitment,
                data_size,
                &IngressRoot::from([0x57; HASH_SIZE]),
                &SIGNER,
                0,
                1,
                0,
                &[],
                &[],
                &[],
            ),
            Err(VerifyError::InvalidChunkLength {
                expected: first_chunk_len,
                actual: 0,
            })
        );
        assert_eq!(
            verify_ingress_segment(
                &near_u64,
                &commitment,
                data_size,
                &IngressRoot::from([0x57; HASH_SIZE]),
                &SIGNER,
                0,
                1,
                0,
                0,
                &[],
                &[],
                &[],
            ),
            Err(VerifyError::InvalidSegmentLength {
                expected: first_chunk_len,
                actual: 0,
            })
        );
    }
}

#[test]
fn maximum_chunk_index_paired_opening_matches_expected_root() {
    let geometry = Geometry::new(4, 1).unwrap();
    let data_size = geometry.max_data_size();
    let chunk_count = geometry.chunk_count(data_size).unwrap();
    let chunk_index = chunk_count - 1;
    let chunk = [0x61, 0x62, 0x63, 0x64];

    let sibling_count = depth(chunk_index, chunk_count).unwrap();
    let mut data_siblings = Vec::new();
    for level in 0..sibling_count {
        let byte = u8::try_from(level + 1).unwrap();
        data_siblings.extend_from_slice(&[byte; HASH_SIZE]);
    }
    let chunk_root = crate::chunk_root(&geometry, &chunk).unwrap();
    let data_leaf = chunk_leaf(chunk_index, &chunk_root);
    let data_root =
        crate::shape::climb(data_leaf, chunk_index, chunk_count, &data_siblings).unwrap();
    let commitment = data_commitment(&geometry, &DataRoot::from_hash(data_root), data_size);
    let mut data_path = chunk_root_item(chunk_index, &chunk_root);
    data_path.extend(data_siblings);

    let mut builder = IngressTreeBuilder::new(
        geometry,
        commitment,
        data_size,
        SIGNER,
        chunk_index,
        chunk_count,
    )
    .unwrap();
    builder.push_chunk(&chunk).unwrap();
    let ingress_root = builder.finish().unwrap();
    let range_root = ingress_chunk_leaf(chunk_index, &signer_chunk_root(geometry, &SIGNER, &chunk));
    let expected = reference_final_root(&range_root, &commitment, &SIGNER, chunk_index, 1);
    assert_eq!(ingress_root, expected);
    assert_eq!(
        ingress_root.to_string(),
        "1406409535e433cb288cb990b75be5ee30e9f29bd7895f410d56f8979a93e6c2"
    );

    let ingress_path = chunk_root_item(chunk_index, &signer_chunk_root(geometry, &SIGNER, &chunk));
    verify_ingress_chunk(
        &geometry,
        &commitment,
        data_size,
        &ingress_root,
        &SIGNER,
        chunk_index,
        chunk_count,
        chunk_index,
        &chunk,
        &data_path,
        &ingress_path,
    )
    .unwrap();
    // `h = 0`. The segment proof is `be16(0)` in front of the chunk path.
    // The ingress path has no segment index.
    let mut segment_data_path = 0_u16.to_be_bytes().to_vec();
    segment_data_path.extend_from_slice(&data_path);
    verify_ingress_segment(
        &geometry,
        &commitment,
        data_size,
        &ingress_root,
        &SIGNER,
        chunk_index,
        chunk_count,
        chunk_index,
        0,
        &chunk,
        &segment_data_path,
        &ingress_path,
    )
    .unwrap();
}

/// Range roots of the v1 segment, chunk and node tags.
///
/// The messages are `signer ‖ bytes`, `be32(c) ‖ R` and `left ‖ right`.
/// Signer is `0x31` repeated 20 times. Data is `b[i] = i mod 251`.
/// The range is `[0, chunk_count)`.
#[test]
fn ingress_range_roots_match_v1_inner_tags() {
    let cases = [
        (
            Geometry::TESTING,
            33,
            "681d4eead6c4d90b6904bce6705a7606b83040e044bc0fe35a175f1e7ae6ca4c",
        ),
        (
            Geometry::MAINNET,
            262_145,
            "62a611a8e058bbbb41b88a44dc373ee462aaafa0390c455e0758cc6b950765de",
        ),
        (
            Geometry::TESTING,
            1,
            "218bbbcb65c81177449c534a41586f8400d4eb6e3394224575f3ef18cca29429",
        ),
        (
            Geometry::TESTING,
            96,
            "21512a58b00888e0d847b66d37e8eb18f8627acf505c5dc26e8b0f499a53e47e",
        ),
        (
            Geometry::TESTING,
            160,
            "0b637e009e940b0d3bdae121d4ba9c88b88e137921826799497157246a11a1e0",
        ),
    ];
    for (geometry, data_size, expected) in cases {
        let chunks = chunks(geometry, data_size);
        let chunk_end = geometry.chunk_count(data_size).unwrap();
        let range_root = rfc_root(ingress_leaves(geometry, &SIGNER, &chunks, 0, chunk_end));
        super::assert_hex(range_root.as_bytes(), expected);
    }
}

#[test]
fn ingress_hash_vectors() {
    let cases = [
        (
            Geometry::TESTING,
            "0e32792f72d73cfa263ab6c5dfdec20018f994c1bd439f486c4cb9c128465912",
            "c8a4e178b94e81172bbf7ac551345f867923553d913d1117fa89b5db5c468981",
            "6f95d71fe8d656c48be58ff6a833f27b948614e5fa8cd2579db5d1b520579abc",
            "681d4eead6c4d90b6904bce6705a7606b83040e044bc0fe35a175f1e7ae6ca4c",
            "91ef60becb06eabb99d301aaad2a92a8cb8a2ac829841cd82df0c7f29ccd25a6",
        ),
        (
            Geometry::MAINNET,
            "3a089acbceda165f29756272929c07c80cb098af61aaa895ae9b9cab4e753534",
            "91c83c94b2468deab83b0787aa097721ee7213eae402d4d5f1eedc9b550dec7a",
            "c03a65ba089dd5e6f38cb32120e98cbb84cf1be04a385c538f390460fc956004",
            "62a611a8e058bbbb41b88a44dc373ee462aaafa0390c455e0758cc6b950765de",
            "c7c327380d38f0a4016786b51bb72830382ca89f1dc5561b10b7006fe953ef40",
        ),
    ];
    for (
        geometry,
        expected_commitment,
        expected_empty,
        expected_chunk,
        expected_range_root,
        expected_root,
    ) in cases
    {
        let data_size = geometry.chunk_size() + 1;
        let chunks = chunks(geometry, data_size);
        let commitment = DataTree::from_bytes(geometry, &chunks.concat())
            .unwrap()
            .data_commitment();
        let range_root = rfc_root(ingress_leaves(geometry, &SIGNER, &chunks, 0, 2));
        let root = build_root(geometry, commitment, data_size, SIGNER, 0, 2, &chunks);
        super::assert_hex(commitment.as_bytes(), expected_commitment);
        super::assert_hex(
            ingress_segment_leaf(&SIGNER, b"segment").as_bytes(),
            "d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002",
        );
        super::assert_hex(
            ingress_empty(&SIGNER, SubtreeHeight::new(0).unwrap()).as_bytes(),
            "e95d8578c805f3ff8db7bc8067286b39dc774a51f607fe71616e8b2a06f2280d",
        );
        super::assert_hex(
            ingress_empty(&SIGNER, SubtreeHeight::new(geometry.height()).unwrap()).as_bytes(),
            expected_empty,
        );
        super::assert_hex(
            signer_chunk_root(geometry, &SIGNER, &chunks[1]).as_bytes(),
            expected_chunk,
        );
        super::assert_hex(range_root.as_bytes(), expected_range_root);
        super::assert_hex(root.as_bytes(), expected_root);
    }
}
