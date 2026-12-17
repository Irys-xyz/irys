//! This crate's integration tests, as one test binary.
//!
//! Cargo builds each `tests/*.rs` file as its own binary, and each one links this crate and all
//! its dependencies again. Add new integration tests as modules here instead.

mod ingress_independent;
mod ingress_proof_signature;
mod spec_reference;
mod vectors;

use irys_data_tree::{DataCommitment, DataPath, Geometry, IngressPath, IngressRoot, VerifyError};

fn verify_chunk(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    irys_data_tree::verify_chunk(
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
    irys_data_tree::verify_segment(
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
    irys_data_tree::verify_segment_range(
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
    irys_data_tree::verify_ingress_chunk(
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
    irys_data_tree::verify_ingress_segment(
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
