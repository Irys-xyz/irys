//! Independent signing-digest vectors.
//!
//! `tests/python/ingress_proof_signature_ref.py` writes
//! `vectors/ingress-proof-signature.json` from spec §3 and §12.9. It reads no
//! crate source. Do not replace the file with output from this crate.

use std::fs;
use std::path::PathBuf;

use irys_data_tree::{DataRoot, Geometry, IngressRoot, ingress_proof_signing_digest};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Case {
    name: String,
    chunk_size: u64,
    segments_per_chunk: u32,
    chain_id: u64,
    tx_id_hex: String,
    data_root_hex: String,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    ingress_root_hex: String,
    anchor_hex: String,
    commitment_hex: String,
    digest_hex: String,
    message_len: usize,
}

#[test]
fn independent_signing_digest_matches_the_python_vector() {
    let path = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set at test runtime"),
    )
    .join("vectors")
    .join("ingress-proof-signature.json");
    let text = fs::read_to_string(path).expect("read ingress-proof signature vectors");
    let cases: Vec<Case> =
        serde_json::from_str(&text).expect("parse ingress-proof signature vectors");
    assert_eq!(cases.len(), 3);

    for case in &cases {
        assert_eq!(case.message_len, 144, "{}", case.name);
        let geometry = Geometry::new(case.chunk_size, case.segments_per_chunk)
            .unwrap_or_else(|error| panic!("{}: geometry: {error}", case.name));
        let data_root = DataRoot::from(decode_32(&case.data_root_hex));
        let commitment = irys_data_tree::data_commitment(&geometry, &data_root, case.data_size);
        assert_eq!(
            hex::encode(commitment.as_bytes()),
            case.commitment_hex,
            "{}: data commitment",
            case.name
        );
        let digest = ingress_proof_signing_digest(
            &geometry,
            case.chain_id,
            &decode_32(&case.tx_id_hex),
            &data_root,
            case.data_size,
            case.chunk_start,
            case.chunk_end,
            &IngressRoot::from(decode_32(&case.ingress_root_hex)),
            &decode_32(&case.anchor_hex),
        );
        assert_eq!(hex::encode(digest), case.digest_hex, "{}", case.name);
    }
}

#[test]
fn each_signing_input_changes_the_digest() {
    let geometry = Geometry::TESTING;
    let tx_id = [0x11; 32];
    let data_root = DataRoot::from([0x22; 32]);
    let ingress_root = IngressRoot::from([0x33; 32]);
    let anchor = [0x44; 32];
    let base = ingress_proof_signing_digest(
        &geometry,
        7,
        &tx_id,
        &data_root,
        32,
        0,
        1,
        &ingress_root,
        &anchor,
    );

    let mut other_tx = tx_id;
    other_tx[0] ^= 1;
    let mut other_root = [0x22; 32];
    other_root[0] ^= 1;
    let mut other_ingress = [0x33; 32];
    other_ingress[0] ^= 1;
    let mut other_anchor = anchor;
    other_anchor[0] ^= 1;

    let changed = [
        ingress_proof_signing_digest(
            &geometry,
            8,
            &tx_id,
            &data_root,
            32,
            0,
            1,
            &ingress_root,
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &other_tx,
            &data_root,
            32,
            0,
            1,
            &ingress_root,
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &tx_id,
            &DataRoot::from(other_root),
            32,
            0,
            1,
            &ingress_root,
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &tx_id,
            &data_root,
            33,
            0,
            1,
            &ingress_root,
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &tx_id,
            &data_root,
            32,
            1,
            1,
            &ingress_root,
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &tx_id,
            &data_root,
            32,
            0,
            2,
            &ingress_root,
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &tx_id,
            &data_root,
            32,
            0,
            1,
            &IngressRoot::from(other_ingress),
            &anchor,
        ),
        ingress_proof_signing_digest(
            &geometry,
            7,
            &tx_id,
            &data_root,
            32,
            0,
            1,
            &ingress_root,
            &other_anchor,
        ),
        ingress_proof_signing_digest(
            &Geometry::MAINNET,
            7,
            &tx_id,
            &data_root,
            32,
            0,
            1,
            &ingress_root,
            &anchor,
        ),
    ];
    for digest in changed {
        assert_ne!(digest, base);
    }
}

fn decode_32(text: &str) -> [u8; 32] {
    let bytes = hex::decode(text).expect("hex");
    bytes.try_into().expect("32 bytes")
}
