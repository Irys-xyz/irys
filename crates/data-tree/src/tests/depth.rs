use crate::shape::depth;

#[test]
fn depth_matches_the_spec_table() {
    assert_eq!(depth(0, 1), Some(0));

    assert_eq!(depth(0, 3), Some(2));
    assert_eq!(depth(1, 3), Some(2));
    assert_eq!(depth(2, 3), Some(1));

    for chunk_index in 0..4 {
        assert_eq!(depth(chunk_index, 5), Some(3), "c={chunk_index}");
    }
    assert_eq!(depth(4, 5), Some(1));

    for chunk_index in 0..4096 {
        assert_eq!(depth(chunk_index, 4096), Some(12), "c={chunk_index}");
    }

    // The be32 tree limit reaches the full 32-level chunk-tree depth.
    let max_chunk_count = crate::MAX_CHUNK_COUNT;
    assert_eq!(depth(0, max_chunk_count), Some(32));
    assert_eq!(depth((1 << 31) - 1, max_chunk_count), Some(32));
    assert_eq!(depth(1 << 31, max_chunk_count), Some(32));
    assert_eq!(depth(max_chunk_count - 1, max_chunk_count), Some(31));
}

#[test]
fn depth_is_none_when_the_index_is_outside_the_count() {
    // spec §5: `depth` is defined for `c < C`. These inputs are outside that.
    assert_eq!(depth(0, 0), None);
    assert_eq!(depth(5, 3), None);
    assert_eq!(depth(u32::MAX, 2), None);
    // `c == C` is outside the range for every count the table above uses.
    for chunk_count in [1_u32, 3, 5, 4096] {
        assert_eq!(depth(chunk_count, chunk_count), None, "C={chunk_count}");
    }
}
