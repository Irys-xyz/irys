mod builder;
mod builder_props;
mod depth;
mod differential;
mod empty_siblings;
mod geometry;
mod geometry_binding;
mod geometry_props;
mod ingress;
mod negative;
mod noted;
mod panic_freedom;
mod props;
mod range;
mod roundtrip;
mod shape;
mod size_proof;
mod strategies;
mod tags;
mod vectors;

use crate::types::NodeHash;
use crate::{NotedTreeDomain, SubtreeHeight, TaggedHashDomain, empty};

#[derive(Debug)]
pub(super) enum TestNotedDomain {}

impl NotedTreeDomain for TestNotedDomain {
    fn leaf_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/noted-tree/leaf");
        &DOMAIN
    }

    fn node_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/noted-tree/node");
        &DOMAIN
    }

    fn count_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/noted-tree/count");
        &DOMAIN
    }
}

fn pattern(byte_length: usize) -> Vec<u8> {
    (0..byte_length)
        .map(|byte_index| u8::try_from(byte_index % 251).expect("251 fits in u8"))
        .collect()
}

fn assert_hex(actual: &[u8], hex_str: &str) {
    let expected = hex::decode(hex_str).unwrap_or_else(|err| panic!("hex {hex_str}: {err}"));
    assert_eq!(actual, expected.as_slice(), "{hex_str}");
}

fn concat_hex(lines: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        out.extend(hex::decode(line).unwrap_or_else(|err| panic!("hex {line}: {err}")));
    }
    out
}

/// `empty(k)` at a height the test knows is at most `MAX_SUBTREE_HEIGHT`.
fn empty_at_height(height: u32) -> NodeHash {
    empty(SubtreeHeight::new(height).expect("test height is at most MAX_SUBTREE_HEIGHT"))
}
