//! Independently generated signer-bound ingress vectors.

use std::fs;
use std::path::PathBuf;

use irys_data_tree::{
    DataCommitment, DataTree, Geometry, HASH_SIZE, IngressRoot, IngressTreeBuilder,
    ingress_range_witness, verify_ingress_chunk, verify_ingress_segment,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
struct Case {
    name: String,
    geometry: VectorGeometry,
    seed: u8,
    data_size: u64,
    signer_hex: String,
    chunk_start: u32,
    chunk_end: u32,
    range_size: u64,
    data_tree_root_hex: String,
    data_commitment_hex: String,
    ingress_root_hex: String,
    opening: Option<Opening>,
}

#[derive(Debug, Deserialize, Serialize)]
struct VectorGeometry {
    chunk_size: u64,
    segments_per_chunk: u32,
}

#[derive(Debug, Deserialize, Serialize)]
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
            hex::encode(tree.data_tree_root().as_bytes()),
            case.data_tree_root_hex,
            "{label}: data tree root"
        );
        assert_eq!(
            hex::encode(tree.data_commitment().as_bytes()),
            case.data_commitment_hex,
            "{label}: data commitment"
        );

        let signer = decode_array::<20>(&case.signer_hex, label, "signer");
        let commitment = DataCommitment::from(decode_array::<HASH_SIZE>(
            &case.data_commitment_hex,
            label,
            "commitment",
        ));
        let expected_range_size = case
            .data_size
            .min(u64::from(case.chunk_end) * geometry.chunk_size())
            - u64::from(case.chunk_start) * geometry.chunk_size();
        assert_eq!(case.range_size, expected_range_size, "{label}: range size");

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

#[test]
#[ignore = "regenerates commitment-bound fields in the independent ingress vectors"]
fn generate_independent_ingress_vectors() {
    let path = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set at test runtime"),
    )
    .join("vectors")
    .join("ingress-independent.json");
    let text = fs::read_to_string(&path).expect("read independent ingress vectors");
    let mut cases: Vec<Case> = serde_json::from_str(&text).expect("parse independent vectors");

    for case in &mut cases {
        let geometry = Geometry::new(case.geometry.chunk_size, case.geometry.segments_per_chunk)
            .expect("vector geometry is valid");
        let data = vector_bytes(case.data_size, case.seed);
        let tree = DataTree::from_bytes(geometry, &data).expect("vector data tree is valid");
        let commitment = tree.data_commitment();
        case.data_commitment_hex = hex::encode(commitment.as_bytes());
        let signer = decode_array::<20>(&case.signer_hex, &case.name, "signer");

        let mut builder = IngressTreeBuilder::new(
            geometry,
            commitment,
            case.data_size,
            signer,
            case.chunk_start,
            case.chunk_end,
        )
        .expect("vector ingress range is valid");
        for chunk in data
            .chunks(usize::try_from(geometry.chunk_size()).unwrap())
            .skip(usize::try_from(case.chunk_start).unwrap())
            .take(usize::try_from(case.chunk_end - case.chunk_start).unwrap())
        {
            builder.push_chunk(chunk).expect("vector chunk is valid");
        }
        case.ingress_root_hex = hex::encode(builder.finish().expect("complete range").as_bytes());

        if let Some(opening) = &mut case.opening {
            let witness = ingress_range_witness(
                &geometry,
                &commitment,
                case.data_size,
                &signer,
                case.chunk_start,
                case.chunk_end,
            )
            .expect("vector ingress witness is valid");
            let mut ingress_path =
                hex::decode(&opening.ingress_path_hex).expect("ingress path hex");
            let witness_start = ingress_path.len() - HASH_SIZE;
            ingress_path[witness_start..].copy_from_slice(witness.as_bytes());
            opening.ingress_path_hex = hex::encode(ingress_path);
        }
    }

    let json = serde_json::to_string_pretty(&cases).expect("serialize independent vectors");
    fs::write(path, format!("{json}\n")).expect("write independent ingress vectors");
}

#[expect(
    clippy::too_many_arguments,
    reason = "the vector supplies every bound field"
)]
fn check_opening(
    label: &str,
    geometry: Geometry,
    commitment: &DataCommitment,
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
    let in_chunk_bytes = usize::try_from(geometry.height()).unwrap() * HASH_SIZE;
    let chunk_data_path = &data_path[in_chunk_bytes..];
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
