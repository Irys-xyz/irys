use crate::error::{BuildError, SizeError, VerifyError};
use crate::geometry::{Geometry, SubtreeHeight};
use crate::hash::{
    chunk_leaf, data_commitment, empty, ingress_chunk_leaf, ingress_empty, ingress_range_witness,
    ingress_segment_leaf, node, size_witness,
};
use crate::types::{DataCommitment, DataTreeRoot, HASH_SIZE, IngressRoot, NodeHash};
use crate::{
    DataTree, IngressTreeBuilder, TreeDomainTag, depth, verify_ingress_chunk,
    verify_ingress_segment,
};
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
            .map(|pair| node(&pair[0], &pair[1]))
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
                node(&pair[0], &pair[1])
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

fn reference_root(
    geometry: Geometry,
    commitment: &DataCommitment,
    data_size: u64,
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
    let witness = ingress_range_witness(
        &geometry,
        commitment,
        data_size,
        signer,
        chunk_start,
        chunk_end,
    )
    .unwrap();
    IngressRoot::from(*node(&range_root, &NodeHash::from(*witness.as_bytes())).as_bytes())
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
                reference_root(
                    geometry,
                    &commitment,
                    data_size,
                    &SIGNER,
                    &chunks,
                    0,
                    chunk_count,
                ),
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
    let expected = reference_root(geometry, &commitment, data_size, &SIGNER, &chunks, 1, 6);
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

    fn ingress_chunk_path(&self, chunk_index: u32) -> Vec<u8> {
        let leaves = ingress_leaves(
            self.geometry,
            &SIGNER,
            &self.chunks,
            self.chunk_start,
            self.chunk_end,
        );
        let relative = usize::try_from(chunk_index - self.chunk_start).unwrap();
        let mut path = Vec::new();
        for hash in rfc_path(&leaves, relative) {
            path.extend_from_slice(hash.as_bytes());
        }
        path.extend_from_slice(
            ingress_range_witness(
                &self.geometry,
                &self.commitment,
                self.data_size,
                &SIGNER,
                self.chunk_start,
                self.chunk_end,
            )
            .unwrap()
            .as_bytes(),
        );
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
                .map(|pair| node(&pair[0], &pair[1]))
                .collect();
            index >>= 1;
        }
        path.extend(self.ingress_chunk_path(chunk_index));
        path
    }
}

fn root_for_segment_path(
    fixture: &OpeningFixture,
    chunk_index: u32,
    segment_index: u32,
    segment: &[u8],
    ingress_path: &[u8],
) -> IngressRoot {
    let mut chunk_root = ingress_segment_leaf(&SIGNER, segment);
    let mut node_index = segment_index;
    for sibling in ingress_path[..usize::try_from(fixture.geometry.height()).unwrap() * HASH_SIZE]
        .chunks_exact(HASH_SIZE)
    {
        let sibling = NodeHash::from(<[u8; HASH_SIZE]>::try_from(sibling).unwrap());
        chunk_root = if node_index & 1 == 0 {
            node(&chunk_root, &sibling)
        } else {
            node(&sibling, &chunk_root)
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
    let witness = ingress_range_witness(
        &fixture.geometry,
        &fixture.commitment,
        fixture.data_size,
        &SIGNER,
        fixture.chunk_start,
        fixture.chunk_end,
    )
    .unwrap();
    IngressRoot::from(*node(&rfc_root(leaves), &NodeHash::from(*witness.as_bytes())).as_bytes())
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
    let malicious_root =
        root_for_segment_path(fixture, chunk_index, segment_index, segment, &ingress_path);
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
fn one_chunk_ingress_path_contains_the_witness() {
    let geometry = Geometry::TESTING;
    let data_size = 7;
    let chunks = chunks(geometry, data_size);
    let tree = DataTree::from_bytes(geometry, &chunks[0]).unwrap();
    let commitment = tree.data_commitment();
    let root = build_root(geometry, commitment, data_size, SIGNER, 0, 1, &chunks);
    let witness = ingress_range_witness(&geometry, &commitment, data_size, &SIGNER, 0, 1).unwrap();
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
        witness.as_bytes(),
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
            expected: (usize::try_from(geometry.height()).unwrap() + 1) * HASH_SIZE,
            actual: usize::try_from(geometry.height()).unwrap() * HASH_SIZE,
        })
    );
}

fn assert_chunk_fails(fixture: &OpeningFixture, mutate: impl FnOnce(&mut ChunkAttempt)) {
    let chunk_index = 2;
    let mut attempt = ChunkAttempt {
        geometry: fixture.geometry,
        commitment: fixture.commitment,
        data_size: fixture.data_size,
        ingress_root: fixture.ingress_root,
        signer: SIGNER,
        chunk_start: fixture.chunk_start,
        chunk_end: fixture.chunk_end,
        chunk_index,
        bytes: fixture.chunks[usize::try_from(chunk_index).unwrap()].clone(),
        data_path: fixture.tree.chunk_proof(chunk_index).unwrap(),
        ingress_path: fixture.ingress_chunk_path(chunk_index),
    };
    mutate(&mut attempt);
    assert!(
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
        .is_err()
    );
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
    let mut other_chunk_data_path = fixture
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
    let mut truncated_data_path = data_path.clone();
    truncated_data_path.truncate(truncated_data_path.len() - HASH_SIZE);
    assert!(rejects_paths(&truncated_data_path, &valid_ingress_path));
    let mut extra_data_path = data_path.clone();
    extra_data_path.extend([0; HASH_SIZE]);
    assert!(rejects_paths(&extra_data_path, &valid_ingress_path));
    let mut truncated_ingress_path = valid_ingress_path.clone();
    truncated_ingress_path.truncate(truncated_ingress_path.len() - HASH_SIZE);
    assert!(rejects_paths(&data_path, &truncated_ingress_path));
    let mut extra_ingress_path = valid_ingress_path;
    extra_ingress_path.extend([0; HASH_SIZE]);
    assert!(rejects_paths(&data_path, &extra_ingress_path));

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
fn primitive_hashes_are_signer_index_geometry_and_range_bound() {
    let geometry = Geometry::TESTING;
    let data_size = 65;
    let data = super::pattern(usize::try_from(data_size).unwrap());
    let commitment = DataTree::from_bytes(geometry, &data)
        .unwrap()
        .data_commitment();
    assert_ne!(
        ingress_segment_leaf(&SIGNER, b"segment"),
        ingress_segment_leaf(&[0x32; 20], b"segment")
    );
    let root = NodeHash::from([0x44; HASH_SIZE]);
    assert_ne!(ingress_chunk_leaf(0, &root), ingress_chunk_leaf(1, &root));
    let witness = ingress_range_witness(&geometry, &commitment, data_size, &SIGNER, 0, 2).unwrap();
    assert_ne!(
        witness,
        ingress_range_witness(&geometry, &commitment, data_size, &SIGNER, 1, 3).unwrap()
    );
    assert_ne!(
        witness,
        ingress_range_witness(
            &Geometry::new(32, 2).unwrap(),
            &commitment,
            data_size,
            &SIGNER,
            0,
            2,
        )
        .unwrap()
    );

    let other_commitment = DataCommitment::from([0x45; HASH_SIZE]);
    assert_ne!(
        witness,
        ingress_range_witness(&geometry, &other_commitment, data_size, &SIGNER, 0, 2).unwrap()
    );
    assert_ne!(
        witness,
        ingress_range_witness(&geometry, &commitment, data_size, &[0x32; 20], 0, 2).unwrap()
    );
    assert_ne!(
        witness,
        ingress_range_witness(&geometry, &commitment, 66, &SIGNER, 0, 2).unwrap()
    );
    assert_ne!(
        witness,
        ingress_range_witness(&geometry, &commitment, data_size, &SIGNER, 0, 3).unwrap()
    );
    let same_range_count_other_size = ingress_range_witness(
        &geometry,
        &commitment,
        geometry.chunk_size() * 3,
        &SIGNER,
        1,
        3,
    )
    .unwrap();
    assert_ne!(witness, same_range_count_other_size);
    let other_chunk_size = Geometry::new(16, 4).unwrap();
    assert_ne!(
        witness,
        ingress_range_witness(&other_chunk_size, &commitment, data_size, &SIGNER, 0, 2,).unwrap()
    );
}

#[test]
fn ingress_path_lengths_use_geometry_and_rfc_depth() {
    let fixture = OpeningFixture::new();
    let relative = 3;
    let count = fixture.chunk_end - fixture.chunk_start;
    assert_eq!(
        fixture.ingress_chunk_path(4).len(),
        usize::try_from(depth(relative, count).unwrap() + 1).unwrap() * HASH_SIZE
    );
    assert_eq!(
        fixture.ingress_segment_path(4, 1).len(),
        usize::try_from(fixture.geometry.height() + depth(relative, count).unwrap() + 1).unwrap()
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
        data_path: fixture.tree.chunk_proof(chunk_index).unwrap(),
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
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_root = IngressRoot::from([0x91; HASH_SIZE]);
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_path[0] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    let last = attempt.ingress_path.len() - 1;
    attempt.ingress_path[last] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_path[0] ^= 1;
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.data_size -= 1;
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::SizeWitnessMismatch)
    );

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
    assert_eq!(chunk_result(&attempt), Err(VerifyError::CommitmentMismatch));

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
        Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE == 1
    ));
    let mut attempt = chunk_attempt(&fixture, 2);
    attempt.ingress_path.push(0);
    assert!(matches!(
        chunk_result(&attempt),
        Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE == 1
    ));

    let one = OpeningFixture::with(Geometry::TESTING, 7, 0, 1);
    let mut attempt = chunk_attempt(&one, 0);
    attempt.ingress_path.clear();
    assert_eq!(
        chunk_result(&attempt),
        Err(VerifyError::InvalidProofLength {
            expected: HASH_SIZE,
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
    chunk.data_path = other_tree.chunk_proof(2).unwrap();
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
        .unwrap();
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
        Err(VerifyError::SizeWitnessMismatch)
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
    corrupted[0] ^= 1;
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
        Err(VerifyError::CommitmentMismatch)
    );
    let mut corrupted = ingress_path.clone();
    corrupted[usize::try_from(fixture.geometry.height()).unwrap() * HASH_SIZE] ^= 1;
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
        Err(VerifyError::CommitmentMismatch)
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
        Err(VerifyError::CommitmentMismatch)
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
        Err(VerifyError::CommitmentMismatch)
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

    for mut path in [data_path.clone(), ingress_path.clone()] {
        path.push(0);
        let (bad_data, bad_ingress) = if path.len() == data_path.len() + 1 {
            (&path[..], &ingress_path[..])
        } else {
            (&data_path[..], &path[..])
        };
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
                bad_data,
                bad_ingress,
            ),
            Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE == 1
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

fn wrong_range_size_witness(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
) -> NodeHash {
    let chunk_count = chunk_end - chunk_start;
    let correct_size = data_size.min(u64::from(chunk_end) * geometry.chunk_size())
        - u64::from(chunk_start) * geometry.chunk_size();
    let wrong_size = correct_size + 1;
    let segments = u16::try_from(geometry.segments_per_chunk()).unwrap();
    let mut hasher = Sha256::new();
    hasher.update([TreeDomainTag::IngressRange.as_byte()]);
    hasher.update(commitment.as_bytes());
    hasher.update(data_size.to_be_bytes());
    hasher.update(geometry.chunk_size().to_be_bytes());
    hasher.update(segments.to_be_bytes());
    hasher.update(signer);
    hasher.update(chunk_start.to_be_bytes());
    hasher.update(chunk_count.to_be_bytes());
    hasher.update(wrong_size.to_be_bytes());
    NodeHash::from(<[u8; HASH_SIZE]>::from(hasher.finalize()))
}

#[test]
fn paired_openings_reject_a_self_consistent_wrong_range_size_witness() {
    let fixture = OpeningFixture::new();
    let forged = wrong_range_size_witness(
        &fixture.geometry,
        &fixture.commitment,
        fixture.data_size,
        &SIGNER,
        fixture.chunk_start,
        fixture.chunk_end,
    );
    let forged_root = IngressRoot::from(
        *node(
            &rfc_root(ingress_leaves(
                fixture.geometry,
                &SIGNER,
                &fixture.chunks,
                fixture.chunk_start,
                fixture.chunk_end,
            )),
            &forged,
        )
        .as_bytes(),
    );

    let mut chunk_path = fixture.ingress_chunk_path(2);
    let witness_start = chunk_path.len() - HASH_SIZE;
    chunk_path[witness_start..].copy_from_slice(forged.as_bytes());
    assert_eq!(
        verify_ingress_chunk(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &forged_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            2,
            &fixture.chunks[2],
            &fixture.tree.chunk_proof(2).unwrap(),
            &chunk_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    let mut segment_path = fixture.ingress_segment_path(2, 0);
    let witness_start = segment_path.len() - HASH_SIZE;
    segment_path[witness_start..].copy_from_slice(forged.as_bytes());
    assert_eq!(
        verify_ingress_segment(
            &fixture.geometry,
            &fixture.commitment,
            fixture.data_size,
            &forged_root,
            &SIGNER,
            fixture.chunk_start,
            fixture.chunk_end,
            2,
            0,
            &fixture.chunks[2][..8],
            &fixture
                .tree
                .segment_proof(2, 0, &fixture.chunks[2])
                .unwrap(),
            &segment_path,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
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
            ingress_range_witness(&max_index, &commitment, rejected_size, &SIGNER, start, end,),
            Err(SizeError::DataSizeOutOfRange {
                data_size: rejected_size,
                max_data_size: data_size,
            })
        );
    }
    ingress_range_witness(&max_index, &commitment, data_size, &SIGNER, start, end).unwrap();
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
        ingress_range_witness(&near_u64, &commitment, data_size, &SIGNER, 0, 1).unwrap();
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
    let commitment = data_commitment(&geometry, &DataTreeRoot::from_hash(data_root), data_size);
    let mut data_path = data_siblings;
    data_path.extend_from_slice(size_witness(&geometry, data_size).as_bytes());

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
    assert_eq!(
        ingress_root.to_string(),
        "be7fc167d6c407470adaaa2d304e6fc860de492a3d3578b97e298e74da348800"
    );

    let ingress_path = ingress_range_witness(
        &geometry,
        &commitment,
        data_size,
        &SIGNER,
        chunk_index,
        chunk_count,
    )
    .unwrap();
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
        ingress_path.as_bytes(),
    )
    .unwrap();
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
        &data_path,
        ingress_path.as_bytes(),
    )
    .unwrap();
}

#[test]
fn ingress_hash_vectors() {
    let cases = [
        (
            Geometry::TESTING,
            "c6ae46330fe254aebad232ff69bd954da161053bf629b8a64f130a4b2a4eb54d",
            "4b904bdf79780c1e567865174b000f4f44ab0df700ab89300784058635317bc3",
            "79edcae98d1bd3ef9ebe4ca9a4c5f001a3537a6066e65c3d441ba947a6e3da19",
            "633d830868991d9b86ef79df2e928c616ada8ad1abd913917eccb0e79b111a99",
            "6c90b455c5d71bac420b0eb78c41203660f7aaaaf9b79fc3b3696ca0e9478695",
        ),
        (
            Geometry::MAINNET,
            "d9243949c7c500fa0606a8a7d4ad4285c727e81944f42d283f49f0d0544e770c",
            "b967f765443088decff43bcb6f19d3236444250ba75226770d969811721d1c3c",
            "925c26cd6607ae2f94a8b22eb4cdc4a62ab0ebb128fbe2b8976a61f78810bdb1",
            "dc676f02c212c9df1568c924bcb121c48ba04591f5bb929475da23654e2b067c",
            "f9b0ff08aa24e0918f696be7f8cdf898d64b6e611d4c9642ef04d7b0573fb85e",
        ),
    ];
    for (
        geometry,
        expected_commitment,
        expected_empty,
        expected_chunk,
        expected_witness,
        expected_root,
    ) in cases
    {
        let data_size = geometry.chunk_size() + 1;
        let chunks = chunks(geometry, data_size);
        let commitment = DataTree::from_bytes(geometry, &chunks.concat())
            .unwrap()
            .data_commitment();
        let witness =
            ingress_range_witness(&geometry, &commitment, data_size, &SIGNER, 0, 2).unwrap();
        let root = build_root(geometry, commitment, data_size, SIGNER, 0, 2, &chunks);
        super::assert_hex(commitment.as_bytes(), expected_commitment);
        super::assert_hex(
            ingress_segment_leaf(&SIGNER, b"segment").as_bytes(),
            "fcf16a1cd50e0eb8d33bcfaa4d529ac8a3993b51cfa0ab28514bb85cfb9e3fca",
        );
        super::assert_hex(
            ingress_empty(&SIGNER, SubtreeHeight::new(0).unwrap()).as_bytes(),
            "0b61b49d1022b3768ea85ae73f92d2995b189eb012228eca13e889fe565cdef3",
        );
        super::assert_hex(
            ingress_empty(&SIGNER, SubtreeHeight::new(geometry.height()).unwrap()).as_bytes(),
            expected_empty,
        );
        super::assert_hex(
            signer_chunk_root(geometry, &SIGNER, &chunks[1]).as_bytes(),
            expected_chunk,
        );
        super::assert_hex(witness.as_bytes(), expected_witness);
        super::assert_hex(root.as_bytes(), expected_root);
    }
}
