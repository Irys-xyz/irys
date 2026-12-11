use crate::hash::{TX_ROOT_LEAF_TAG, TreeDomainTag};

/// Spec §3 bytes. A reorder or a renumber fails here.
#[test]
fn domain_tags_match_the_spec_bytes() {
    assert_eq!(TreeDomainTag::Leaf.as_byte(), 0x00);
    assert_eq!(TreeDomainTag::Node.as_byte(), 0x01);
    assert_eq!(TreeDomainTag::Size.as_byte(), 0x02);
    assert_eq!(TreeDomainTag::ChunkKey.as_byte(), 0x03);
    assert_eq!(TreeDomainTag::Ticket.as_byte(), 0x04);
    assert_eq!(TreeDomainTag::ChunkIndex.as_byte(), 0x08);
    assert_eq!(TreeDomainTag::IngressSegment.as_byte(), 0x09);
    assert_eq!(TreeDomainTag::IngressChunk.as_byte(), 0x0a);
    assert_eq!(TreeDomainTag::IngressRange.as_byte(), 0x0b);
    assert_eq!(TX_ROOT_LEAF_TAG, 0x05);
    assert_eq!(TreeDomainTag::NotedLeaf.as_byte(), 0x06);
    assert_eq!(TreeDomainTag::NotedNode.as_byte(), 0x07);
    assert_eq!(TreeDomainTag::Commitment.as_byte(), 0x0c);
    assert_eq!(TreeDomainTag::NotedCount.as_byte(), 0x14);

    let mut tags = [
        TreeDomainTag::Leaf.as_byte(),
        TreeDomainTag::Node.as_byte(),
        TreeDomainTag::Size.as_byte(),
        TreeDomainTag::ChunkKey.as_byte(),
        TreeDomainTag::Ticket.as_byte(),
        TreeDomainTag::ChunkIndex.as_byte(),
        TreeDomainTag::IngressSegment.as_byte(),
        TreeDomainTag::IngressChunk.as_byte(),
        TreeDomainTag::IngressRange.as_byte(),
        TreeDomainTag::NotedLeaf.as_byte(),
        TreeDomainTag::NotedNode.as_byte(),
        TX_ROOT_LEAF_TAG,
        TreeDomainTag::Commitment.as_byte(),
        TreeDomainTag::NotedCount.as_byte(),
    ];
    tags.sort_unstable();
    assert!(tags.windows(2).all(|pair| pair[0] != pair[1]));
    assert_ne!(TX_ROOT_LEAF_TAG, 0xff);
    assert!(tags.iter().all(|tag| *tag != 0xff));
    assert!(tags.iter().all(|tag| !matches!(*tag, 0x0f..=0x13)));
}
