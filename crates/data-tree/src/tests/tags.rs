use crate::hash::{TX_ROOT_LEAF_TAG, TreeDomainTag};

const TAGS: [TreeDomainTag; 12] = [
    TreeDomainTag::Leaf,
    TreeDomainTag::Node,
    TreeDomainTag::Size,
    TreeDomainTag::ChunkKey,
    TreeDomainTag::ChunkIndex,
    TreeDomainTag::Commitment,
    TreeDomainTag::IngressSegment,
    TreeDomainTag::IngressChunk,
    TreeDomainTag::IngressRange,
    TreeDomainTag::NotedLeaf,
    TreeDomainTag::NotedNode,
    TreeDomainTag::NotedCount,
];

/// Spec §3 names are unique and follow the L1 grammar.
#[test]
fn domain_names_follow_the_spec_grammar() {
    let mut names = TAGS.map(TreeDomainTag::name).to_vec();
    names.push(TX_ROOT_LEAF_TAG);
    names.sort_unstable();
    assert!(names.windows(2).all(|pair| pair[0] != pair[1]));
    for name in names {
        assert!(name.starts_with("irys/l1/"));
        let segments = name.split('/').collect::<Vec<_>>();
        let (version, path) = segments.split_last().expect("a name has a version");
        assert!(
            version.strip_prefix('v').is_some_and(
                |digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            )
        );
        assert!(path.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }));
    }
}
