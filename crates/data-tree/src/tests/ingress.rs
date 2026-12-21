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
                &crate::signer_chunk_root(
                    &geometry,
                    signer,
                    &chunks[usize::try_from(chunk_index).unwrap()],
                )
                .unwrap(),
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
                crate::signer_chunk_root(&geometry, &SIGNER, bytes).unwrap(),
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
    let max_data_size = geometry.max_data_size();
    let chunks = chunks(geometry, data_size);
    let commitment = DataTree::from_bytes(geometry, &chunks.concat())
        .unwrap()
        .data_commitment();
    for (start, end) in [(0, 0), (2, 2), (2, 1), (0, 4)] {
        assert!(matches!(
            IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, start, end),
            Err(BuildError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }
    for bad_size in [0, max_data_size + 1] {
        assert_eq!(
            IngressTreeBuilder::new(geometry, commitment, bad_size, SIGNER, 0, 1).unwrap_err(),
            BuildError::Size(SizeError::DataSizeOutOfRange {
                data_size: bad_size,
                max_data_size,
            })
        );
    }

    let mut missing =
        IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, 0, 3).unwrap();
    missing.push_chunk(&chunks[0]).unwrap();
    assert_eq!(
        missing.finish().unwrap_err(),
        BuildError::WrongChunkCount {
            expected: 3,
            actual: 1
        }
    );

    let mut builder =
        IngressTreeBuilder::new(geometry, commitment, data_size, SIGNER, 0, 3).unwrap();
    let bad_len = Err(BuildError::InvalidChunkLength {
        expected: 32,
        actual: 31,
    });
    assert_eq!(builder.push_chunk(&chunks[0][..31]), bad_len);
    assert_eq!(
        builder.push_signer_chunk_root(NodeHash::from([7; HASH_SIZE]), 31),
        bad_len
    );
    for bytes in &chunks {
        builder.push_chunk(bytes).unwrap();
    }
    let extra = Err(BuildError::WrongChunkCount {
        expected: 3,
        actual: 4,
    });
    assert_eq!(builder.push_chunk(&[0; 1]), extra);
    assert_eq!(
        builder.push_signer_chunk_root(NodeHash::from([8; HASH_SIZE]), 1),
        extra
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
        crate::signer_chunk_root(
            &self.geometry,
            &SIGNER,
            &self.chunks[usize::try_from(chunk_index).unwrap()],
        )
        .unwrap()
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
    let ingress_path = chunk_root_item(
        0,
        &crate::signer_chunk_root(&geometry, &SIGNER, &chunks[0]).unwrap(),
    );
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

struct SegmentAttempt {
    geometry: Geometry,
    commitment: DataCommitment,
    data_size: u64,
    ingress_root: IngressRoot,
    signer: [u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    segment_index: u32,
    bytes: Vec<u8>,
    data_path: Vec<u8>,
    ingress_path: Vec<u8>,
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
    #[derive(Clone)]
    struct RootAttempt {
        geometry: Geometry,
        root: DataRoot,
        data_size: u64,
        ingress_root: IngressRoot,
        signer: [u8; 20],
        chunk_start: u32,
        chunk_end: u32,
        chunk_index: u32,
        path: Vec<u8>,
    }
    impl RootAttempt {
        fn verify(&self) -> Result<NodeHash, VerifyError> {
            verify_ingress_chunk_root(
                &self.geometry,
                &self.root,
                self.data_size,
                &self.ingress_root,
                &self.signer,
                self.chunk_start,
                self.chunk_end,
                self.chunk_index,
                &self.path,
            )
        }
    }

    let fixture = OpeningFixture::new();
    let base = RootAttempt {
        geometry: fixture.geometry,
        root: fixture.tree.data_root(),
        data_size: fixture.data_size,
        ingress_root: fixture.ingress_root,
        signer: SIGNER,
        chunk_start: 1,
        chunk_end: 5,
        chunk_index: 2,
        path: fixture.ingress_chunk_path(2),
    };
    base.verify().unwrap();

    use VerifyError as E;
    let check = |f: fn(&mut RootAttempt), expected: VerifyError| {
        let mut attempt = base.clone();
        f(&mut attempt);
        assert_eq!(attempt.verify(), Err(expected));
    };
    check(
        |a| a.root = DataRoot::from([9; HASH_SIZE]),
        E::CommitmentMismatch,
    );
    check(|a| a.data_size -= 1, E::CommitmentMismatch);
    check(
        |a| a.ingress_root = IngressRoot::from([9; HASH_SIZE]),
        E::CommitmentMismatch,
    );
    check(|a| a.signer = [0x32; 20], E::CommitmentMismatch);
    check(
        |a| (a.chunk_start, a.chunk_end) = (0, 4),
        E::CommitmentMismatch,
    );
    check(|a| a.chunk_index = 0, E::CommitmentMismatch);
    check(
        |a| a.chunk_index = 3,
        E::ChunkIndexMismatch {
            expected: 3,
            actual: 2,
        },
    );
    // Same chunk size, another segment count: path length stays, commitment changes.
    check(
        |a| a.geometry = Geometry::new(32, 2).unwrap(),
        E::CommitmentMismatch,
    );

    let mut narrow = base.clone();
    narrow.chunk_start = 2;
    narrow.chunk_end = 3;
    assert!(matches!(
        narrow.verify(),
        Err(VerifyError::InvalidProofLength { .. })
    ));

    for (start, end) in [(2, 2), (4, 1), (1, 6)] {
        let mut attempt = base.clone();
        attempt.chunk_start = start;
        attempt.chunk_end = end;
        assert!(matches!(
            attempt.verify(),
            Err(VerifyError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }
    for bad_size in [0, fixture.geometry.max_data_size() + 1] {
        let mut attempt = base.clone();
        attempt.data_size = bad_size;
        assert!(matches!(
            attempt.verify(),
            Err(VerifyError::Size(SizeError::DataSizeOutOfRange { .. }))
        ));
    }
    for byte_index in 0..base.path.len() {
        let mut attempt = base.clone();
        attempt.path[byte_index] ^= 1;
        assert!(attempt.verify().is_err(), "byte {byte_index}");
    }
    for length in [
        0,
        base.path.len() - HASH_SIZE,
        base.path.len() - 4,
        base.path.len() + HASH_SIZE,
    ] {
        let mut attempt = base.clone();
        attempt.path.resize(length, 0);
        assert_eq!(
            attempt.verify(),
            Err(VerifyError::InvalidProofLength {
                expected: base.path.len(),
                actual: length,
            })
        );
    }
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

fn segment_result(attempt: &SegmentAttempt) -> Result<(), VerifyError> {
    verify_ingress_segment(
        &attempt.geometry,
        &attempt.commitment,
        attempt.data_size,
        &attempt.ingress_root,
        &attempt.signer,
        attempt.chunk_start,
        attempt.chunk_end,
        attempt.chunk_index,
        attempt.segment_index,
        &attempt.bytes,
        &attempt.data_path,
        &attempt.ingress_path,
    )
}

fn segment_attempt(
    fixture: &OpeningFixture,
    chunk_index: u32,
    segment_index: u32,
) -> SegmentAttempt {
    let chunk = &fixture.chunks[usize::try_from(chunk_index).unwrap()];
    let seg_size = usize::try_from(fixture.geometry.segment_size()).unwrap();
    let start = usize::try_from(segment_index).unwrap() * seg_size;
    let bytes = match fixture
        .geometry
        .segment_len(fixture.data_size, chunk_index, segment_index)
    {
        Ok(len) if len > 0 => chunk[start..start + usize::try_from(len).unwrap()].to_vec(),
        _ => Vec::new(),
    };
    SegmentAttempt {
        geometry: fixture.geometry,
        commitment: fixture.commitment,
        data_size: fixture.data_size,
        ingress_root: fixture.ingress_root,
        signer: SIGNER,
        chunk_start: fixture.chunk_start,
        chunk_end: fixture.chunk_end,
        chunk_index,
        segment_index,
        bytes,
        data_path: fixture
            .tree
            .segment_proof(chunk_index, segment_index, chunk)
            .unwrap()
            .into_bytes(),
        ingress_path: fixture.ingress_segment_path(chunk_index, segment_index),
    }
}

#[test]
fn chunk_opening_rejects_exact_negative_cases() {
    let fixture = OpeningFixture::new();
    let max_data_size = fixture.geometry.max_data_size();

    use {SizeError as S, VerifyError as E};
    let check = |f: fn(&mut ChunkAttempt), expected: VerifyError| {
        let mut attempt = chunk_attempt(&fixture, 2);
        f(&mut attempt);
        assert_eq!(chunk_result(&attempt), Err(expected));
    };
    check(|a| a.signer[0] ^= 1, E::CommitmentMismatch);
    check(|a| a.bytes[0] ^= 1, E::ChunkRootMismatch);
    check(
        |a| a.ingress_root = IngressRoot::from([0x91; HASH_SIZE]),
        E::CommitmentMismatch,
    );
    check(
        |a| a.ingress_path[3] ^= 1,
        E::ChunkIndexMismatch {
            expected: 2,
            actual: 3,
        },
    );
    check(
        |a| a.ingress_path[size_of::<u32>()] ^= 1,
        E::CommitmentMismatch,
    );
    check(
        |a| *a.ingress_path.last_mut().unwrap() ^= 1,
        E::CommitmentMismatch,
    );
    check(
        |a| a.data_path[3] ^= 1,
        E::ChunkIndexMismatch {
            expected: 2,
            actual: 3,
        },
    );
    check(
        |a| a.data_path[size_of::<u32>()] ^= 1,
        E::CommitmentMismatch,
    );
    check(|a| a.data_size -= 1, E::CommitmentMismatch);
    check(
        |a| a.data_size = 0,
        E::Size(S::DataSizeOutOfRange {
            data_size: 0,
            max_data_size,
        }),
    );
    check(
        |a| a.data_size = a.geometry.max_data_size() + 1,
        E::Size(S::DataSizeOutOfRange {
            data_size: max_data_size + 1,
            max_data_size,
        }),
    );
    check(
        |a| a.chunk_index = 5,
        E::Size(S::ChunkIndexOutOfRange {
            chunk_index: 5,
            chunk_count: 5,
        }),
    );
    check(
        |a| (a.chunk_start, a.chunk_end) = (0, 4),
        E::CommitmentMismatch,
    );
    check(
        |a| {
            a.bytes.pop();
        },
        E::InvalidChunkLength {
            expected: 32,
            actual: 31,
        },
    );
    check(
        |a| a.commitment = DataCommitment::from([0x71; HASH_SIZE]),
        E::CommitmentMismatch,
    );
    check(|a| a.chunk_index = 0, E::CommitmentMismatch);
    check(
        |a| a.geometry = Geometry::new(32, 2).unwrap(),
        E::CommitmentMismatch,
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
    let mut seg = segment_attempt(&outside_range, 2, 0);
    seg.chunk_index = 4;
    assert_eq!(segment_result(&seg), Err(VerifyError::CommitmentMismatch));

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
        let mut attempt = chunk_attempt(&fixture, 2);
        if ingress {
            attempt.ingress_path.push(0);
        } else {
            attempt.data_path.push(0);
        }
        assert!(matches!(
            chunk_result(&attempt),
            Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE == 5
        ));
    }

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

    let mut seg = segment_attempt(&fixture, 2, 1);
    seg.commitment = other_commitment;
    seg.data_path = other_tree
        .segment_proof(2, 1, &fixture.chunks[2])
        .unwrap()
        .into_bytes();
    assert_eq!(segment_result(&seg), Err(VerifyError::CommitmentMismatch));
}

#[test]
fn segment_opening_rejects_exact_negative_cases() {
    let fixture = OpeningFixture::new();
    let max_data_size = fixture.geometry.max_data_size();
    let spc = fixture.geometry.segments_per_chunk();

    use {SizeError as S, VerifyError as E};
    let check = |f: fn(&mut SegmentAttempt), expected: VerifyError| {
        let mut attempt = segment_attempt(&fixture, 2, 0);
        f(&mut attempt);
        assert_eq!(segment_result(&attempt), Err(expected));
    };
    check(
        |a| a.geometry = Geometry::new(32, 2).unwrap(),
        E::InvalidSegmentLength {
            expected: 16,
            actual: 8,
        },
    );
    check(
        |a| a.data_size = 0,
        E::Size(S::DataSizeOutOfRange {
            data_size: 0,
            max_data_size,
        }),
    );
    check(
        |a| a.data_size = a.geometry.max_data_size() + 1,
        E::Size(S::DataSizeOutOfRange {
            data_size: max_data_size + 1,
            max_data_size,
        }),
    );
    check(|a| a.data_size -= 1, E::CommitmentMismatch);
    check(
        |a| a.chunk_index = 5,
        E::Size(S::ChunkIndexOutOfRange {
            chunk_index: 5,
            chunk_count: 5,
        }),
    );
    check(|a| a.signer = [0x32; 20], E::CommitmentMismatch);
    check(
        |a| a.ingress_root = IngressRoot::from([0x93; HASH_SIZE]),
        E::CommitmentMismatch,
    );
    // First in-chunk sibling; byte 0 is `be16(s)`, not a sibling.
    check(
        |a| a.data_path[crate::SEGMENT_INDEX_LEN] ^= 1,
        E::ChunkRootMismatch,
    );
    check(
        |a| a.ingress_path[usize::try_from(a.geometry.height()).unwrap() * HASH_SIZE + 3] ^= 1,
        E::ChunkIndexMismatch {
            expected: 2,
            actual: 3,
        },
    );
    check(
        |a| *a.ingress_path.last_mut().unwrap() ^= 1,
        E::CommitmentMismatch,
    );
    check(|a| a.bytes[0] ^= 1, E::ChunkRootMismatch);
    check(
        |a| a.segment_index = 1,
        E::SegmentIndexMismatch {
            expected: 1,
            actual: 0,
        },
    );
    check(
        |a| a.segment_index = a.geometry.segments_per_chunk(),
        E::Size(S::SegmentIndexOutOfRange {
            segment_index: spc,
            segments_per_chunk: spc,
        }),
    );
    check(
        |a| a.segment_index = u32::MAX,
        E::Size(S::SegmentIndexOutOfRange {
            segment_index: u32::MAX,
            segments_per_chunk: spc,
        }),
    );
    check(
        |a| (a.chunk_start, a.chunk_end) = (0, 4),
        E::CommitmentMismatch,
    );

    let mut other_chunk = segment_attempt(&fixture, 1, 0);
    other_chunk.chunk_index = 2;
    assert_eq!(
        segment_result(&other_chunk),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 1
        })
    );

    for (start, end) in [(1, 1), (4, 2), (1, 6)] {
        let mut attempt = segment_attempt(&fixture, 2, 0);
        attempt.chunk_start = start;
        attempt.chunk_end = end;
        assert!(matches!(
            segment_result(&attempt),
            Err(VerifyError::Size(SizeError::ChunkRangeOutOfRange { .. }))
        ));
    }

    for ingress in [false, true] {
        let mut attempt = segment_attempt(&fixture, 2, 0);
        if ingress {
            attempt.ingress_path.push(0);
        } else {
            attempt.data_path.push(0);
        }
        assert!(matches!(
            segment_result(&attempt),
            Err(VerifyError::InvalidProofLength { actual, .. }) if actual % HASH_SIZE
                == if ingress {
                    (CHUNK_ROOT_ITEM_SIZE + 1) % HASH_SIZE
                } else {
                    (CHUNK_ROOT_ITEM_SIZE + crate::SEGMENT_INDEX_LEN + 1) % HASH_SIZE
                }
        ));
        for extra in [false, true] {
            let mut attempt = segment_attempt(&fixture, 2, 0);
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
                segment_result(&attempt),
                Err(VerifyError::InvalidProofLength { expected, actual })
            );
        }
    }

    // Short last chunk (chunk 4): overlong segment, padding segment 3, other-chunk proof, and corrupted ingress path.
    let mut overlong = segment_attempt(&fixture, 4, 2);
    overlong.bytes = vec![0; 8];
    assert_eq!(
        segment_result(&overlong),
        Err(VerifyError::InvalidSegmentLength {
            expected: 1,
            actual: 8,
        })
    );
    assert_eq!(
        segment_result(&segment_attempt(&fixture, 4, 3)),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: 3,
            segments_per_chunk: 3,
        }))
    );
    let mut wrong_chunk_proof = segment_attempt(&fixture, 4, 1);
    let honest_len = wrong_chunk_proof.data_path.len();
    let other_proof = fixture
        .tree
        .segment_proof(3, 1, &fixture.chunks[3])
        .unwrap()
        .into_bytes();
    let other_len = other_proof.len();
    wrong_chunk_proof.bytes = fixture.chunks[3][8..16].to_vec();
    wrong_chunk_proof.data_path = other_proof;
    assert_eq!(
        segment_result(&wrong_chunk_proof),
        Err(VerifyError::InvalidProofLength {
            expected: honest_len,
            actual: other_len,
        })
    );
    let mut bad_ingress = segment_attempt(&fixture, 4, 1);
    bad_ingress.ingress_path[HASH_SIZE] ^= 1;
    assert_eq!(
        segment_result(&bad_ingress),
        Err(VerifyError::ChunkRootMismatch)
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
    let signer_root = crate::signer_chunk_root(&geometry, &SIGNER, &chunk).unwrap();
    let range_root = ingress_chunk_leaf(chunk_index, &signer_root);
    let expected = reference_final_root(&range_root, &commitment, &SIGNER, chunk_index, 1);
    assert_eq!(ingress_root, expected);
    assert_eq!(
        ingress_root.to_string(),
        "1406409535e433cb288cb990b75be5ee30e9f29bd7895f410d56f8979a93e6c2"
    );

    let ingress_path = chunk_root_item(chunk_index, &signer_root);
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
    super::assert_hex(
        ingress_segment_leaf(&SIGNER, b"segment").as_bytes(),
        "d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002",
    );
    for (height, expected) in [
        (
            0,
            "e95d8578c805f3ff8db7bc8067286b39dc774a51f607fe71616e8b2a06f2280d",
        ),
        (
            Geometry::TESTING.height(),
            "c8a4e178b94e81172bbf7ac551345f867923553d913d1117fa89b5db5c468981",
        ),
        (
            Geometry::MAINNET.height(),
            "91c83c94b2468deab83b0787aa097721ee7213eae402d4d5f1eedc9b550dec7a",
        ),
    ] {
        super::assert_hex(
            ingress_empty(&SIGNER, SubtreeHeight::new(height).unwrap()).as_bytes(),
            expected,
        );
    }
}
