//! Data tree v2 and the offset-annotated noted tree.
//!
//! One tree commits to uploaded bytes, to `data_size`, and to the geometry:
//! chunk paths, segment proofs, and range proofs (spec §1–§5). This crate
//! also provides the noted tree for indexes whose leaves have no fixed position
//! (spec §13). This crate also holds the L1 `tx_root` leaf name and hash.
//! Only `docs/spec.md` binds this crate. Everything in that file is implemented
//! here.
//!
//! In this crate, "spec §N" means section N of `../docs/spec.md`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]

pub mod builder;
pub mod chunk;
pub mod error;
pub mod geometry;
pub mod hash;
mod ingress;
pub mod noted;
pub mod shape;
pub mod tx_root;
pub mod types;
pub mod verify;

mod range;

pub use builder::{DataTree, DataTreeBuilder};
pub use chunk::{chunk_root, segment_in_chunk_siblings};
pub use error::{
    BuildError, ChunkLengthError, GeometryError, NotedError, NotedVerifyError, ProofError,
    SizeError, TxRootError, VerifyError,
};
pub use geometry::{
    Geometry, MAX_CHUNK_COUNT, MAX_SEGMENTS_PER_CHUNK, MAX_SUBTREE_HEIGHT, SubtreeHeight,
};
pub use hash::{
    NotedTreeDomain, TaggedHashDomain, TreeDomainTag, TxRootEntry, checked_tx_chunk_count,
    chunk_key, chunk_leaf, data_commitment, empty, ingress_chunk_leaf, ingress_empty, ingress_node,
    ingress_root, ingress_segment_leaf, leaf, node, tx_entry_hash, tx_entry_hash_fields,
};
pub use ingress::{IngressTreeBuilder, ingress_path_from_chunk_roots, signer_chunk_root};
pub use noted::{NotedProof, NotedRoot, NotedTree, verify_noted_path};
pub use range::{
    chunk_root_range_proof, segment_range_proof_from_chunk_proofs,
    segment_range_proof_from_chunk_range_part,
};
pub use shape::{depth, is_chunk_path_length, max_chunk_path_len};
pub use tx_root::{TxRootTree, verify_tx_root_path, verify_tx_root_path_at_offset};
pub use types::{
    CHUNK_ROOT_ITEM_SIZE, ChunkKey, DataCommitment, DataPath, DataRoot, HASH_SIZE, IngressPath,
    IngressRoot, NodeHash,
};
pub use verify::{
    verify_chunk, verify_chunk_root, verify_chunk_root_range, verify_ingress_chunk,
    verify_ingress_chunk_root, verify_ingress_segment, verify_segment, verify_segment_in_chunk,
    verify_segment_range, verify_size,
};

#[cfg(test)]
mod tests;
