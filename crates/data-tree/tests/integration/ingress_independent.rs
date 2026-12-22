//! Independently generated signer-bound ingress vectors.
//!
//! `tests/python/ingress_ref.py` writes every output field of
//! `vectors/ingress-independent.json` from the spec text alone. It reads no
//! crate source. Do not regenerate the file with the crate.

use std::fs;
use std::path::PathBuf;

use super::{verify_ingress_chunk, verify_ingress_chunk_root, verify_ingress_segment};
use irys_data_tree::{
    DataCommitment, DataRoot, DataTree, Geometry, HASH_SIZE, IngressRoot, IngressTreeBuilder,
    SEGMENT_INDEX_LEN, depth, signer_chunk_root,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Case {
    name: String,
    geometry: VectorGeometry,
    seed: u8,
    data_size: u64,
    signer_hex: String,
    chunk_start: u32,
    chunk_end: u32,
    data_root_hex: String,
    data_commitment_hex: String,
    ingress_root_hex: String,
    opening: Option<Opening>,
}

#[derive(Debug, Deserialize)]
struct VectorGeometry {
    chunk_size: u64,
    segments_per_chunk: u32,
}

#[derive(Debug, Deserialize)]
struct Opening {
    chunk: u32,
    segment: u32,
    segment_hex: String,
    data_path_hex: String,
    ingress_path_hex: String,
}

#[test]
fn independent_ingress_vectors_match_every_field_and_opening() {
    let path = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set at test runtime"),
    )
    .join("vectors")
    .join("ingress-independent.json");
    let text = fs::read_to_string(path).expect("read independent ingress vectors");
    let cases: Vec<Case> = serde_json::from_str(&text).expect("parse independent ingress vectors");
    assert_eq!(cases.len(), 39);

    let mut opening_count = 0;
    for case in cases {
        let label = &case.name;
        let geometry = Geometry::new(case.geometry.chunk_size, case.geometry.segments_per_chunk)
            .unwrap_or_else(|error| panic!("{label}: geometry: {error}"));
        let data = vector_bytes(case.data_size, case.seed);
        let tree = DataTree::from_bytes(geometry, &data)
            .unwrap_or_else(|error| panic!("{label}: data tree: {error}"));
        assert_eq!(
            hex::encode(tree.data_root().as_bytes()),
            case.data_root_hex,
            "{label}: data tree root"
        );
        assert_eq!(
            hex::encode(tree.data_commitment().as_bytes()),
            case.data_commitment_hex,
            "{label}: data commitment"
        );

        let signer = decode_array::<20>(&case.signer_hex, label, "signer");
        let data_root = DataRoot::from(decode_array::<HASH_SIZE>(
            &case.data_root_hex,
            label,
            "data root",
        ));
        let commitment = DataCommitment::from(decode_array::<HASH_SIZE>(
            &case.data_commitment_hex,
            label,
            "commitment",
        ));
        let chunks = data.chunks(usize::try_from(geometry.chunk_size()).unwrap());
        let mut builder = IngressTreeBuilder::new(
            geometry,
            commitment,
            case.data_size,
            signer,
            case.chunk_start,
            case.chunk_end,
        )
        .unwrap_or_else(|error| panic!("{label}: ingress builder: {error}"));
        for chunk in chunks
            .skip(usize::try_from(case.chunk_start).unwrap())
            .take(usize::try_from(case.chunk_end - case.chunk_start).unwrap())
        {
            builder
                .push_chunk(chunk)
                .unwrap_or_else(|error| panic!("{label}: ingress push: {error}"));
        }
        let ingress_root = builder
            .finish()
            .unwrap_or_else(|error| panic!("{label}: ingress finish: {error}"));
        assert_eq!(
            hex::encode(ingress_root.as_bytes()),
            case.ingress_root_hex,
            "{label}: ingress root"
        );
        assert_eq!(
            ingress_root,
            IngressRoot::from(decode_array::<HASH_SIZE>(
                &case.ingress_root_hex,
                label,
                "ingress root",
            ))
        );

        if let Some(opening) = case.opening {
            opening_count += 1;
            check_opening(
                label,
                geometry,
                &commitment,
                &data_root,
                case.data_size,
                &ingress_root,
                &signer,
                case.chunk_start,
                case.chunk_end,
                &data,
                &opening,
            );
        }
    }
    assert_eq!(opening_count, 3);
}

#[expect(
    clippy::too_many_arguments,
    reason = "the vector supplies every bound field"
)]
fn check_opening(
    label: &str,
    geometry: Geometry,
    commitment: &DataCommitment,
    data_root: &DataRoot,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    data: &[u8],
    opening: &Opening,
) {
    let chunk_start_byte =
        usize::try_from(u64::from(opening.chunk) * geometry.chunk_size()).unwrap();
    let chunk_length =
        usize::try_from(geometry.chunk_len(data_size, opening.chunk).unwrap()).unwrap();
    let chunk = &data[chunk_start_byte..chunk_start_byte + chunk_length];
    let segment = hex::decode(&opening.segment_hex).expect("segment hex");
    let data_path = hex::decode(&opening.data_path_hex).expect("data path hex");
    let ingress_path = hex::decode(&opening.ingress_path_hex).expect("ingress path hex");
    let data_segments = geometry
        .chunk_segment_count(data_size, opening.chunk)
        .unwrap();
    let in_chunk_depth = depth(opening.segment, data_segments).unwrap();
    let in_chunk_bytes = usize::try_from(in_chunk_depth).unwrap() * HASH_SIZE;
    // `data_path` is the §5 segment proof, so `be16(s)` precedes the siblings.
    // `ingress_path` has no segment index.
    let chunk_data_path = &data_path[SEGMENT_INDEX_LEN + in_chunk_bytes..];
    let chunk_ingress_path = &ingress_path[in_chunk_bytes..];

    verify_ingress_segment(
        &geometry,
        commitment,
        data_size,
        ingress_root,
        signer,
        chunk_start,
        chunk_end,
        opening.chunk,
        opening.segment,
        &segment,
        &data_path,
        &ingress_path,
    )
    .unwrap_or_else(|error| panic!("{label}: segment opening: {error}"));
    verify_ingress_chunk(
        &geometry,
        commitment,
        data_size,
        ingress_root,
        signer,
        chunk_start,
        chunk_end,
        opening.chunk,
        chunk,
        chunk_data_path,
        chunk_ingress_path,
    )
    .unwrap_or_else(|error| panic!("{label}: chunk opening: {error}"));
    let opened_root = verify_ingress_chunk_root(
        &geometry,
        data_root,
        data_size,
        ingress_root,
        signer,
        chunk_start,
        chunk_end,
        opening.chunk,
        chunk_ingress_path,
    )
    .unwrap_or_else(|error| panic!("{label}: ingress chunk root: {error}"));
    let signer_root = signer_chunk_root(&geometry, signer, chunk)
        .unwrap_or_else(|error| panic!("{label}: signer chunk root: {error}"));
    assert_eq!(
        opened_root, signer_root,
        "{label}: opened signer chunk root"
    );

    let mut flipped_ingress_path = chunk_ingress_path.to_vec();
    flipped_ingress_path[0] ^= 1;
    assert!(
        verify_ingress_chunk_root(
            &geometry,
            data_root,
            data_size,
            ingress_root,
            signer,
            chunk_start,
            chunk_end,
            opening.chunk,
            &flipped_ingress_path,
        )
        .is_err(),
        "{label}: ingress chunk root accepted a flipped path"
    );
    assert!(
        verify_ingress_chunk_root(
            &geometry,
            data_root,
            data_size,
            ingress_root,
            signer,
            chunk_start,
            chunk_end,
            opening.chunk.wrapping_add(1),
            chunk_ingress_path,
        )
        .is_err(),
        "{label}: ingress chunk root accepted the next chunk index"
    );
    let mut bad_root_bytes = *data_root.as_bytes();
    bad_root_bytes[0] ^= 1;
    assert!(
        verify_ingress_chunk_root(
            &geometry,
            &DataRoot::from(bad_root_bytes),
            data_size,
            ingress_root,
            signer,
            chunk_start,
            chunk_end,
            opening.chunk,
            chunk_ingress_path,
        )
        .is_err(),
        "{label}: ingress chunk root accepted a changed data root"
    );
    assert!(
        verify_ingress_chunk_root(
            &geometry,
            data_root,
            data_size,
            ingress_root,
            signer,
            chunk_start.wrapping_add(1),
            chunk_end,
            opening.chunk,
            chunk_ingress_path,
        )
        .is_err(),
        "{label}: ingress chunk root accepted the next chunk start"
    );

    for (path_name, flip_data_path) in [("data", true), ("ingress", false)] {
        let mut bad_data_path = data_path.clone();
        let mut bad_ingress_path = ingress_path.clone();
        if flip_data_path {
            bad_data_path[0] ^= 1;
        } else {
            bad_ingress_path[0] ^= 1;
        }
        assert!(
            verify_ingress_segment(
                &geometry,
                commitment,
                data_size,
                ingress_root,
                signer,
                chunk_start,
                chunk_end,
                opening.chunk,
                opening.segment,
                &segment,
                &bad_data_path,
                &bad_ingress_path,
            )
            .is_err(),
            "{label}: segment accepted flipped {path_name} path"
        );
    }

    let mut bad_chunk_data_path = chunk_data_path.to_vec();
    bad_chunk_data_path[0] ^= 1;
    assert!(
        verify_ingress_chunk(
            &geometry,
            commitment,
            data_size,
            ingress_root,
            signer,
            chunk_start,
            chunk_end,
            opening.chunk,
            chunk,
            &bad_chunk_data_path,
            chunk_ingress_path,
        )
        .is_err(),
        "{label}: chunk accepted flipped data path"
    );
    let mut bad_chunk_ingress_path = chunk_ingress_path.to_vec();
    bad_chunk_ingress_path[0] ^= 1;
    assert!(
        verify_ingress_chunk(
            &geometry,
            commitment,
            data_size,
            ingress_root,
            signer,
            chunk_start,
            chunk_end,
            opening.chunk,
            chunk,
            chunk_data_path,
            &bad_chunk_ingress_path,
        )
        .is_err(),
        "{label}: chunk accepted flipped ingress path"
    );
}

fn vector_bytes(data_size: u64, seed: u8) -> Vec<u8> {
    (0..usize::try_from(data_size).expect("vector data fits usize"))
        .map(|index| ((index * 31 + usize::from(seed)) % 251) as u8)
        .collect()
}

fn decode_array<const N: usize>(text: &str, label: &str, field: &str) -> [u8; N] {
    let bytes = hex::decode(text).unwrap_or_else(|error| panic!("{label}: {field}: {error}"));
    <[u8; N]>::try_from(bytes).unwrap_or_else(|_| panic!("{label}: {field} is not {N} bytes"))
}
