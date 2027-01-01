use super::verify_segment;
use crate::error::{GeometryError, SizeError, VerifyError};
use crate::geometry::{Geometry, MAX_CHUNK_COUNT, MAX_SEGMENTS_PER_CHUNK};
use crate::shape::depth;
use crate::types::{CHUNK_ROOT_ITEM_SIZE, DataCommitment, HASH_SIZE, SEGMENT_INDEX_LEN};
use rstest::rstest;

#[test]
fn presets_match_new() {
    // spec §2: the literals below are the mainnet and `testing()` parameter table.
    assert_eq!(Geometry::MAINNET, Geometry::new(262_144, 4_096).unwrap());
    assert_eq!(Geometry::TESTING, Geometry::new(32, 8).unwrap());
    assert_eq!(Geometry::MAINNET.segment_size(), 4_096);
    assert_eq!(Geometry::MAINNET.height(), 6);
    assert_eq!(Geometry::TESTING.segment_size(), 8);
    assert_eq!(Geometry::TESTING.height(), 2);
    assert_eq!(Geometry::MAINNET.chunk_size(), 262_144);
    assert_eq!(Geometry::MAINNET.segments_per_chunk(), 64);
    assert_eq!(
        Geometry::MAINNET.max_data_size(),
        262_144 * u64::from(MAX_CHUNK_COUNT)
    );
}

#[test]
fn segments_per_chunk_of_one_is_allowed() {
    // Any chunk with `segment_size == chunk_size` has 1 segment. Height is 0 because `h = log2(1)` (spec §2).
    const CHUNK_SIZE: u64 = 8;
    let geometry = Geometry::new(CHUNK_SIZE, CHUNK_SIZE).unwrap();
    assert_eq!(geometry.height(), 0);
    assert_eq!(geometry.segment_size(), CHUNK_SIZE);
    assert_eq!(geometry.segments_per_chunk(), 1);
}

// Rejected `Geometry::new` inputs (spec §2).
#[rstest]
#[case(0, 8, GeometryError::ChunkSizeZero)]
#[case(Geometry::TESTING.chunk_size(), 0, GeometryError::SegmentSizeZero)]
#[case(
    Geometry::TESTING.chunk_size() - 2,
    Geometry::TESTING.segment_size(),
    GeometryError::ChunkSizeNotMultiple {
        chunk_size: Geometry::TESTING.chunk_size() - 2,
        segment_size: Geometry::TESTING.segment_size(),
    }
)]
#[case(
    4,
    8,
    GeometryError::ChunkSizeNotMultiple {
        chunk_size: 4,
        segment_size: 8,
    }
)]
#[case(24, 8, GeometryError::SegmentsPerChunk { segments_per_chunk: 3 })]
#[case(
    u64::from(MAX_SEGMENTS_PER_CHUNK) * 2,
    1,
    GeometryError::SegmentsPerChunk { segments_per_chunk: u64::from(MAX_SEGMENTS_PER_CHUNK) * 2 }
)]
#[case(
    (u64::MAX / u64::from(MAX_CHUNK_COUNT)) + 1,
    (u64::MAX / u64::from(MAX_CHUNK_COUNT)) + 1,
    GeometryError::MaxDataSizeOverflow
)]
#[case(u64::MAX, u64::MAX, GeometryError::MaxDataSizeOverflow)]
fn geometry_new_rejects(
    #[case] chunk_size: u64,
    #[case] segment_size: u64,
    #[case] expect: GeometryError,
) {
    assert_eq!(Geometry::new(chunk_size, segment_size), Err(expect));
}

#[test]
fn lengths_follow_the_spec() {
    let geometry = Geometry::TESTING;
    assert_eq!(
        geometry.chunk_count(0),
        Err(SizeError::DataSizeOutOfRange {
            data_size: 0,
            max_data_size: geometry.max_data_size()
        })
    );
    let chunk_size = geometry.chunk_size();
    assert_eq!(geometry.chunk_count(1).unwrap(), 1);
    assert_eq!(geometry.chunk_count(chunk_size).unwrap(), 1);
    assert_eq!(geometry.chunk_count(chunk_size + 1).unwrap(), 2);
    assert_eq!(geometry.chunk_len(chunk_size + 1, 0).unwrap(), chunk_size);
    assert_eq!(geometry.chunk_len(chunk_size + 1, 1).unwrap(), 1);
    assert_eq!(
        geometry.chunk_len(chunk_size + 1, 2),
        Err(SizeError::ChunkIndexOutOfRange {
            chunk_index: 2,
            chunk_count: 2
        })
    );

    // One byte past a full segment: segment 0 is full, segment 1 holds that byte.
    let segment_size = geometry.segment_size();
    let data_size = segment_size + 1;
    assert_eq!(geometry.segment_len(data_size, 0, 0).unwrap(), segment_size);
    assert_eq!(geometry.segment_len(data_size, 0, 1).unwrap(), 1);
    for segment_index in 2..geometry.segments_per_chunk() {
        assert_eq!(
            geometry.segment_len(data_size, 0, segment_index).unwrap(),
            0
        );
    }
    assert_eq!(
        geometry.segment_len(data_size, 0, geometry.segments_per_chunk()),
        Err(SizeError::SegmentIndexOutOfRange {
            segment_index: geometry.segments_per_chunk(),
            segments_per_chunk: geometry.segments_per_chunk()
        })
    );
    let max_data_size = geometry.max_data_size();
    assert_eq!(
        geometry.chunk_count(max_data_size + 1),
        Err(SizeError::DataSizeOutOfRange {
            data_size: max_data_size + 1,
            max_data_size
        })
    );
}

/// `u32::MAX` chunks and the greatest `chunk_size` whose product still fits,
/// at [`MAX_SEGMENTS_PER_CHUNK`]. The last chunk index times `chunk_size` is the
/// largest product `chunk_len` forms at this segment count.
fn geometry_at_max_chunk_count() -> Geometry {
    let segments_per_chunk = MAX_SEGMENTS_PER_CHUNK;
    let segment_count = u64::from(segments_per_chunk);
    let largest_chunk_size = u64::MAX / u64::from(MAX_CHUNK_COUNT);
    let chunk_size = largest_chunk_size - (largest_chunk_size % segment_count);
    let segment_size = chunk_size / segment_count;
    let geometry = Geometry::new(chunk_size, segment_size)
        .expect("max chunk count times this chunk size fits u64");
    assert_eq!(
        Geometry::new(chunk_size + segment_count, segment_size + 1),
        Err(GeometryError::MaxDataSizeOverflow)
    );
    geometry
}

fn last_indexes(geometry: &Geometry) -> (u64, u32, u32) {
    let data_size = geometry.max_data_size();
    let chunk_count = geometry
        .chunk_count(data_size)
        .expect("max data size is in range");
    let chunk_index = chunk_count - 1;
    let segment_index = geometry.segments_per_chunk() - 1;
    (data_size, chunk_index, segment_index)
}

#[test]
fn chunk_len_holds_for_the_last_chunk_of_the_extreme_geometries() {
    for geometry in [Geometry::MAINNET, geometry_at_max_chunk_count()] {
        let (data_size, chunk_index, _) = last_indexes(&geometry);
        assert_eq!(
            geometry.chunk_len(data_size, chunk_index).unwrap(),
            geometry.chunk_size()
        );
    }
}

#[test]
fn segment_len_holds_for_the_last_segment_of_the_extreme_geometries() {
    for geometry in [Geometry::MAINNET, geometry_at_max_chunk_count()] {
        let (data_size, chunk_index, segment_index) = last_indexes(&geometry);
        assert_eq!(
            geometry
                .segment_len(data_size, chunk_index, segment_index)
                .unwrap(),
            geometry.segment_size()
        );
        // The segment starts past this one byte. The result is 0, and the
        // length is not produced by a subtraction below zero.
        assert_eq!(geometry.segment_len(1, 0, segment_index).unwrap(), 0);
    }
}

#[test]
fn verify_segment_does_not_panic_on_the_extreme_geometries() {
    let commitment = DataCommitment::from([0x11; HASH_SIZE]);

    let geometry = Geometry::MAINNET;
    let (data_size, chunk_index, segment_index) = last_indexes(&geometry);
    // The last segment is `segment_size` bytes. That length does not fit a
    // test allocation. An empty slice fails the length check, which runs after
    // `segment_len` and before hashing.
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            chunk_index,
            segment_index,
            &[],
            &[],
        ),
        Err(VerifyError::InvalidSegmentLength {
            expected: geometry.segment_size(),
            actual: 0,
        })
    );

    let geometry = geometry_at_max_chunk_count();
    // `1 << u32::BITS` is the greatest `chunk_size` this chunk count accepts.
    assert_eq!(geometry.chunk_size(), 1_u64 << u32::BITS);
    let (data_size, chunk_index, segment_index) = last_indexes(&geometry);
    let chunk_count = geometry.chunk_count(data_size).unwrap();
    let segment_length = geometry
        .segment_len(data_size, chunk_index, segment_index)
        .unwrap();
    let segment_bytes = usize::try_from(segment_length).unwrap();
    let bytes = vec![0_u8; segment_bytes];
    let in_chunk_bytes = usize::try_from(geometry.height()).unwrap() * HASH_SIZE;
    let chunk_depth =
        depth(chunk_index, chunk_count).expect("segment_len requires chunk_index < chunk_count");
    let mut proof = vec![
        0_u8;
        SEGMENT_INDEX_LEN
            + in_chunk_bytes
            + CHUNK_ROOT_ITEM_SIZE
            + usize::try_from(chunk_depth).unwrap() * HASH_SIZE
    ];
    // Direction bits come from the checked `(c, s)`. The leading `be16(s)` must
    // equal that segment index, and the chunk path must name `c`. The commitment
    // matches the outer path, so verification reaches the in-chunk climb and
    // fails on the zero chunk root.
    let embedded = u16::try_from(segment_index)
        .expect("segment_index < segments_per_chunk <= 256, so it fits u16");
    proof[..SEGMENT_INDEX_LEN].copy_from_slice(&embedded.to_be_bytes());
    let chunk_path_at = SEGMENT_INDEX_LEN + in_chunk_bytes;
    proof[chunk_path_at..chunk_path_at + size_of::<u32>()]
        .copy_from_slice(&chunk_index.to_be_bytes());
    let outer_path = &proof[chunk_path_at..];
    let outer_root = crate::shape::climb(
        crate::hash::chunk_leaf(chunk_index, &crate::NodeHash::from([0_u8; 32])),
        chunk_index,
        chunk_count,
        &outer_path[CHUNK_ROOT_ITEM_SIZE..],
    )
    .expect("chunk path matches depth");
    let commitment = crate::data_commitment(
        &geometry,
        &crate::DataRoot::from(*outer_root.as_bytes()),
        data_size,
    );
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            chunk_index,
            segment_index,
            &bytes,
            &proof,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
}
