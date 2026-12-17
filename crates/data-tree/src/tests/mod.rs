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
mod tx_root;
mod vectors;

use crate::types::{DataCommitment, DataPath, DataRoot, IngressPath, IngressRoot, NodeHash};
use crate::{
    Geometry, NotedError, NotedTreeDomain, SubtreeHeight, TaggedHashDomain, VerifyError, empty,
};

/// `be32(c) ‖ R_c`, the start of a chunk path (spec §5).
fn chunk_root_item(chunk_index: u32, chunk_root: &NodeHash) -> Vec<u8> {
    let mut item = chunk_index.to_be_bytes().to_vec();
    item.extend_from_slice(chunk_root.as_bytes());
    item
}

fn verify_chunk_root(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    path: &[u8],
) -> Result<NodeHash, VerifyError> {
    crate::verify_chunk_root(
        geometry,
        commitment,
        data_size,
        chunk_index,
        &DataPath::from_untrusted_bytes(path.to_vec()),
    )
}

fn verify_chunk_root_range(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_chunk: u32,
    chunk_count: u32,
    part: &[u8],
) -> Result<Vec<NodeHash>, VerifyError> {
    crate::verify_chunk_root_range(
        geometry,
        commitment,
        data_size,
        first_chunk,
        chunk_count,
        &DataPath::from_untrusted_bytes(part.to_vec()),
    )
}

fn verify_chunk(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    crate::verify_chunk(
        geometry,
        commitment,
        data_size,
        chunk_index,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

fn verify_segment(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    crate::verify_segment(
        geometry,
        commitment,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

fn verify_segment_range(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_segment: u64,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    crate::verify_segment_range(
        geometry,
        commitment,
        data_size,
        first_segment,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "test boundary mirrors the public verifier"
)]
fn verify_ingress_chunk_root(
    geometry: &Geometry,
    data_root: &DataRoot,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    ingress_path: &[u8],
) -> Result<NodeHash, VerifyError> {
    crate::verify_ingress_chunk_root(
        geometry,
        data_root,
        data_size,
        ingress_root,
        signer,
        chunk_start,
        chunk_end,
        chunk_index,
        &IngressPath::from_untrusted_bytes(ingress_path.to_vec()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "test boundary mirrors the public verifier"
)]
fn verify_ingress_chunk(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    bytes: &[u8],
    data_path: &[u8],
    ingress_path: &[u8],
) -> Result<(), VerifyError> {
    crate::verify_ingress_chunk(
        geometry,
        commitment,
        data_size,
        ingress_root,
        signer,
        chunk_start,
        chunk_end,
        chunk_index,
        bytes,
        &DataPath::from_untrusted_bytes(data_path.to_vec()),
        &IngressPath::from_untrusted_bytes(ingress_path.to_vec()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "test boundary mirrors the public verifier"
)]
fn verify_ingress_segment(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    data_path: &[u8],
    ingress_path: &[u8],
) -> Result<(), VerifyError> {
    crate::verify_ingress_segment(
        geometry,
        commitment,
        data_size,
        ingress_root,
        signer,
        chunk_start,
        chunk_end,
        chunk_index,
        segment_index,
        bytes,
        &DataPath::from_untrusted_bytes(data_path.to_vec()),
        &IngressPath::from_untrusted_bytes(ingress_path.to_vec()),
    )
}

#[derive(Debug)]
pub(super) enum TestNotedDomain {}

impl NotedTreeDomain for TestNotedDomain {
    type Entry = ([u8; 32], u64);

    fn leaf_value(entry: &Self::Entry) -> [u8; 32] {
        entry.0
    }

    fn leaf_size(entry: &Self::Entry) -> Result<u64, NotedError> {
        Ok(entry.1)
    }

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
