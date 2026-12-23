//! Exhaustive proofs of data-tree segment-range arithmetic (spec §2, §5) and
//! `IngressTreeBuilder` range/length checks (spec §12).
//!
//! Run `cargo kani` in this crate. Every harness calls the production functions
//! directly. SHA-256 hashing is kept out of reach of Kani.

#[cfg(kani)]
mod proofs {
    use irys_data_tree::range::{
        boundary_hash_count, range_proof_hash_count, segment_range_byte_len, validate_segment_range,
    };
    use irys_data_tree::{BuildError, DataCommitment, Geometry, IngressTreeBuilder, NodeHash};

    #[kani::proof]
    fn testing_validate_segment_range() {
        check_validate_segment_range(Geometry::TESTING);
    }

    #[kani::proof]
    fn mainnet_validate_segment_range() {
        check_validate_segment_range(Geometry::MAINNET);
    }

    #[kani::proof]
    fn testing_segment_range_byte_len() {
        check_segment_range_byte_len(Geometry::TESTING);
    }

    #[kani::proof]
    fn mainnet_segment_range_byte_len() {
        check_segment_range_byte_len(Geometry::MAINNET);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn testing_in_chunk_partitions_range() {
        check_in_chunk_partitions_range(Geometry::TESTING);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn mainnet_in_chunk_partitions_range() {
        check_in_chunk_partitions_range(Geometry::MAINNET);
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn boundary_hash_count_bounded() {
        let width: u32 = kani::any();
        let start: u32 = kani::any();
        let end: u32 = kani::any();
        kani::assume(width >= 1 && start < end && end <= width);

        let count = boundary_hash_count(start, end, width);
        assert!(count <= 64);
        if start == 0 && end == width {
            assert_eq!(count, 0);
        }
        if width == 1 {
            assert_eq!(count, 0);
        }
    }

    /// Spec §5 singleton: `boundary_hash_count(start, start + 1, width)` equals
    /// `depth(start, width)`. Compared against the same closed-form split as
    /// `data-tree-geometry`'s `depth_matches_spec`, not `path_steps().count()`.
    #[kani::proof]
    #[kani::unwind(34)]
    fn boundary_hash_count_single_matches_depth() {
        let width: u32 = kani::any();
        let start: u32 = kani::any();
        kani::assume(start < width);

        let count = boundary_hash_count(start, start + 1, width);
        assert!(count <= 32);
        if width.is_power_of_two() {
            let expected = usize::try_from(width.trailing_zeros()).expect("depth fits usize");
            assert_eq!(count, expected);
        } else {
            let k = spec_largest_power_of_two_below(width);
            assert!(k.is_power_of_two() && k < width);
            match k.checked_mul(2) {
                Some(twice) => assert!(twice >= width),
                None => assert_eq!(k, 1_u32 << 31),
            }
            if start < k {
                let expected = usize::try_from(1 + k.trailing_zeros()).expect("depth fits usize");
                assert_eq!(count, expected);
            } else {
                let rest = boundary_hash_count(start - k, start - k + 1, width - k);
                assert_eq!(count, rest + 1);
            }
        }
    }

    /// Spec §4: greatest power of two strictly below `chunk_count` (`chunk_count >= 2`).
    fn spec_largest_power_of_two_below(chunk_count: u32) -> u32 {
        1_u32 << (u32::BITS - 1 - (chunk_count - 1).leading_zeros())
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn testing_range_proof_hash_count() {
        check_range_proof_hash_count(Geometry::TESTING);
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn mainnet_range_proof_hash_count() {
        check_range_proof_hash_count(Geometry::MAINNET);
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn testing_ingress_builder_bounds() {
        check_ingress_builder_bounds(Geometry::TESTING);
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn mainnet_ingress_builder_bounds() {
        check_ingress_builder_bounds(Geometry::MAINNET);
    }

    fn check_validate_segment_range(geometry: Geometry) {
        let data_size: u64 = kani::any();
        let first: u64 = kani::any();
        let count: u64 = kani::any();

        match validate_segment_range(&geometry, data_size, first, count) {
            Ok(range) => {
                let chunk_count = geometry
                    .chunk_count(data_size)
                    .expect("validated data_size has a chunk count");
                let data_segments = data_size.div_ceil(geometry.segment_size());
                assert!(count >= 1);
                assert!(first < data_segments);
                assert_eq!(range.first, first);
                assert_eq!(range.end, first + count);
                assert!(range.end <= data_segments);

                let first_chunk = range.first_chunk(&geometry);
                let last_chunk = range.last_chunk(&geometry);
                assert!(first_chunk <= last_chunk);
                assert!(last_chunk < chunk_count);
            }
            Err(_) => match geometry.chunk_count(data_size) {
                Err(_) => {
                    assert!(data_size == 0 || data_size > geometry.max_data_size());
                }
                Ok(_) => {
                    let data_segments = data_size.div_ceil(geometry.segment_size());
                    let overflow_or_past = match first.checked_add(count) {
                        Some(end) => end > data_segments,
                        None => true,
                    };
                    assert!(count == 0 || first >= data_segments || overflow_or_past);
                }
            },
        }
    }

    fn check_segment_range_byte_len(geometry: Geometry) {
        let data_size: u64 = kani::any();
        let first: u64 = kani::any();
        let count: u64 = kani::any();
        let Ok(range) = validate_segment_range(&geometry, data_size, first, count) else {
            return;
        };

        let len = segment_range_byte_len(&geometry, data_size, range);
        let seg_size = u128::from(geometry.segment_size());
        let start = u128::from(range.first) * seg_size;
        let end = (u128::from(range.end) * seg_size).min(u128::from(data_size));
        assert!(end > start);
        assert_eq!(u128::from(len), end - start);
        assert!(len >= 1);
    }

    fn check_in_chunk_partitions_range(geometry: Geometry) {
        let data_size: u64 = kani::any();
        let first: u64 = kani::any();
        let count: u64 = kani::any();
        let Ok(range) = validate_segment_range(&geometry, data_size, first, count) else {
            return;
        };

        let first_chunk = range.first_chunk(&geometry);
        let last_chunk = range.last_chunk(&geometry);
        kani::assume(last_chunk - first_chunk < 4);

        let per_chunk = geometry.segments_per_chunk();
        let mut total_segments = 0_u64;
        let mut chunk = first_chunk;
        loop {
            let (local_start, local_end) = range.in_chunk(&geometry, chunk);
            assert!(local_start < local_end);
            assert!(local_end <= per_chunk);
            if chunk > first_chunk {
                assert_eq!(local_start, 0);
            }
            if chunk < last_chunk {
                assert_eq!(local_end, per_chunk);
            }
            total_segments += u64::from(local_end - local_start);
            if chunk == last_chunk {
                break;
            }
            chunk += 1;
        }
        assert_eq!(total_segments, range.end - range.first);
    }

    fn check_range_proof_hash_count(geometry: Geometry) {
        let data_size: u64 = kani::any();
        let first: u64 = kani::any();
        let count: u64 = kani::any();
        let Ok(range) = validate_segment_range(&geometry, data_size, first, count) else {
            return;
        };

        let chunk_count = geometry
            .chunk_count(data_size)
            .expect("validated data_size has a chunk count");
        // Bounded so the harness-wide unwind stays small; `boundary_hash_count`
        // itself is verified across the full `u32::MAX` range above.
        kani::assume(chunk_count <= 128);
        let first_chunk = range.first_chunk(&geometry);
        let last_chunk = range.last_chunk(&geometry);
        kani::assume(last_chunk - first_chunk < 4);

        let got = range_proof_hash_count(&geometry, chunk_count, range)
            .expect("a bounded valid range fits in usize");
        let mut expected = 1_usize;
        let mut chunk = first_chunk;
        loop {
            let (local_start, local_end) = range.in_chunk(&geometry, chunk);
            expected += boundary_hash_count(local_start, local_end, geometry.segments_per_chunk());
            if chunk == last_chunk {
                break;
            }
            chunk += 1;
        }
        expected += boundary_hash_count(first_chunk, last_chunk + 1, chunk_count);
        assert_eq!(got, expected);
    }

    fn check_ingress_builder_bounds(geometry: Geometry) {
        let data_size: u64 = kani::any();
        let chunk_start: u32 = kani::any();
        let chunk_end: u32 = kani::any();
        let commitment = DataCommitment::from([0_u8; 32]);
        let signer = [0_u8; 20];

        let created = IngressTreeBuilder::new(
            geometry,
            commitment,
            data_size,
            signer,
            chunk_start,
            chunk_end,
        );
        match created {
            Ok(mut builder) => {
                let chunk_count = geometry
                    .chunk_count(data_size)
                    .expect("validated data_size has a chunk count");
                assert!(chunk_start < chunk_end);
                assert!(chunk_end <= chunk_count);

                let expected_len = geometry
                    .chunk_len(data_size, chunk_start)
                    .expect("first chunk is in range");
                let wrong_len: u64 = kani::any();
                kani::assume(wrong_len != expected_len);
                let push_err = builder
                    .push_signer_chunk_root(NodeHash::from([0_u8; 32]), wrong_len)
                    .expect_err("mismatched chunk length must be rejected");
                assert_eq!(
                    push_err,
                    BuildError::InvalidChunkLength {
                        expected: expected_len,
                        actual: wrong_len,
                    }
                );

                let finish_err = builder
                    .finish()
                    .expect_err("finishing before pushing must be rejected");
                assert_eq!(
                    finish_err,
                    BuildError::WrongChunkCount {
                        expected: chunk_end - chunk_start,
                        actual: 0,
                    }
                );
            }
            Err(_) => match geometry.chunk_count(data_size) {
                Err(_) => {
                    assert!(data_size == 0 || data_size > geometry.max_data_size());
                }
                Ok(chunk_count) => {
                    assert!(chunk_start >= chunk_end || chunk_end > chunk_count);
                }
            },
        }
    }
}
