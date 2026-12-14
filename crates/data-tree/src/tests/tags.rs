use crate::hash::{TX_ROOT_LEAF_TAG, TreeDomainTag};

const TAGS: [TreeDomainTag; 14] = [
    TreeDomainTag::DataSegmentLeaf,
    TreeDomainTag::DataNode,
    TreeDomainTag::DataChunkLeaf,
    TreeDomainTag::DataSizeWitness,
    TreeDomainTag::DataCommitment,
    TreeDomainTag::ChunkKey,
    TreeDomainTag::IngressSegmentLeaf,
    TreeDomainTag::IngressChunkLeaf,
    TreeDomainTag::IngressNode,
    TreeDomainTag::IngressRangeWitness,
    TreeDomainTag::TxEntry,
    TreeDomainTag::TxRootLeaf,
    TreeDomainTag::TxRootNode,
    TreeDomainTag::TxRootCount,
];

/// Spec §3 names are unique and follow the L1 grammar.
#[test]
fn domain_names_follow_the_spec_grammar() {
    assert_eq!(TX_ROOT_LEAF_TAG, TreeDomainTag::TxEntry.name());
    let mut names = TAGS.map(TreeDomainTag::name).to_vec();
    names.sort_unstable();
    assert!(names.windows(2).all(|pair| pair[0] != pair[1]));
    for name in names {
        let segments = name.split('/').collect::<Vec<_>>();
        assert!(matches!(segments.as_slice(), ["irys", "l1", _, _, ..]));
        assert!(segments.len() == 4 || segments.len() == 5);
        let version = segments[3];
        assert!(
            version.strip_prefix('v').is_some_and(
                |digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            )
        );
        assert!(segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }));
    }
}
