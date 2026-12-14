//! Checked-in hashes and roots from spec §10. The numbers in the rows are the
//! vector inputs; the hex strings are the expected digests.

use super::{assert_hex, concat_hex, empty_at_height, pattern};
use crate::MAX_SUBTREE_HEIGHT;
use crate::SubtreeHeight;
use crate::geometry::Geometry;
use crate::hash::{self, leaf, size_witness};
use crate::types::DataTreeRoot;
use crate::types::HASH_SIZE;
use crate::verify::{verify_chunk, verify_segment};
use crate::{DataTree, chunk_leaf, chunk_root};
use sha2::{Digest as _, Sha256};

#[test]
fn primitive_vectors() {
    assert_hex(
        leaf(b"").as_bytes(),
        "8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1",
    );
    assert_eq!(empty_at_height(0), leaf(b""));
    assert_hex(
        empty_at_height(6).as_bytes(),
        "a3d9024a1541bd3defe24668ed8b1501711fef24326a0e115f8bc8e07034d65a",
    );
    for empty_height in 1..=MAX_SUBTREE_HEIGHT {
        assert_eq!(
            empty_at_height(empty_height),
            hash::node(
                &empty_at_height(empty_height - 1),
                &empty_at_height(empty_height - 1)
            )
        );
    }
    let mainnet = Geometry::MAINNET;
    assert_hex(
        hash::size_witness(&mainnet, 1).as_bytes(),
        "231682c979289dea598a0c7c5ebd11c8f142fc755b3761e5445457df42e45942",
    );
    assert_hex(
        hash::size_witness(&mainnet, 4096).as_bytes(),
        "648b7aac2b945ae869dff64c43277b2a3efd5f01713c4e60acb886fb8972085f",
    );
    assert_hex(
        hash::size_witness(&mainnet, 262_144).as_bytes(),
        "8530188c4fca84019466ce8d7807bb40dfdde4ada6d62e1a554607eef3c57e3d",
    );
    assert_hex(
        hash::size_witness(&mainnet, 917_504).as_bytes(),
        "7a3167415eb98f2d7bec09415e9d039aa7539ca6d8799420df366306e54bf90a",
    );

    // The commitment has its own tag, so it does not have the form of an internal node (spec §4).
    // Any filler byte. This check is for the commitment formula, not the filler value.
    let root = DataTreeRoot::from([9_u8; HASH_SIZE]);
    let data_size = 123_u64;
    let witness = hash::size_witness(&mainnet, data_size);
    let obsolete_node_form = hash::node(
        &crate::types::NodeHash::from(*root.as_bytes()),
        &crate::types::NodeHash::from(*witness.as_bytes()),
    );
    let mut hasher = Sha256::new();
    let tag_hash = Sha256::digest(hash::TreeDomainTag::DataCommitment.name().as_bytes());
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    hasher.update(root.as_bytes());
    hasher.update(witness.as_bytes());
    let expected: [u8; HASH_SIZE] = hasher.finalize().into();
    assert_eq!(
        hash::data_commitment(&mainnet, &root, data_size).as_bytes(),
        &expected
    );
    assert_ne!(expected, *obsolete_node_form.as_bytes());
}

#[test]
fn subtree_height_stops_at_8() {
    assert_eq!(
        SubtreeHeight::new(MAX_SUBTREE_HEIGHT).map(SubtreeHeight::get),
        Some(MAX_SUBTREE_HEIGHT)
    );
    assert_eq!(SubtreeHeight::new(MAX_SUBTREE_HEIGHT + 1), None);
}

#[test]
fn testing_root_vectors() {
    let rows: &[(u64, &str, &str)] = &[
        (
            1,
            "f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382",
            "8084dc38e4a1c9f35b41f4d7fc158db71085e1c4086ae1b5b6b1802850f7a5ce",
        ),
        (
            8,
            "7892def72f21fd1a39871622c80693a8182b488a2f79b419d91bc33512e26b2c",
            "2903d1bf3aa938b1edd54138f7443a8ede121ebaeec8ae2b1eb8e7aec5e7027f",
        ),
        (
            9,
            "64f7d0c3a015bad3bd0b3e04b83e4cfb80054edbeaf36bef7d791a677c346e6e",
            "f2c61bcf0914cfacac5059929d9ee85b30a933bd02291f130a9fd27f87f16b8b",
        ),
        (
            32,
            "4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
            "22bb2ab489fc1ea466f1122832ac23537d4704200616e68207e0f18ff58e2ffa",
        ),
        (
            33,
            "92e460157dc6ff6b6932a47d88072910ebf513dc7936158f800cdc15c508be2d",
            "2600dbbfde6c127299b6a30f01e6b49172cc4e4999870b354dbb80b7cec93b74",
        ),
        (
            112,
            "fbe819b8e5a6a056cfd8d4b8243d5c5c6693afea2912bab29f2f7de68729e29b",
            "8b38e3bba7ec37c9d3b984c223d2c1ee50e1e39c69a9d6d1c74313a5433edb9e",
        ),
        (
            157,
            "5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903",
            "b5af0d58668e0e2dcbdefb6363b0cf4e5610e2553475b2acd837f50def867bb0",
        ),
    ];
    for (data_size, root, commitment) in rows {
        assert_root(Geometry::TESTING, *data_size, root, commitment);
    }
}

#[test]
fn mainnet_root_vectors() {
    let rows: &[(u64, &str, &str)] = &[
        (
            1,
            "7232f1b5d5fa7d49cc2ea4ebf5399bc9f4ca5282d5127295dcc9b40d309e700b",
            "81541bf20dc6e3b8a1c2b0725cd21b7588ceeaa2154685e1117022a7015176ad",
        ),
        (
            4095,
            "ed96c8f7d57d511c8e617b3de0398fc27ee58d7123cefc8029f0a1ac44127328",
            "d5f29dd210e6f91d0c3a4511c8a4dde7f6e6d6480bd5505254177884b99e3c78",
        ),
        (
            4096,
            "348af6752f79447afc7328d6a3f7c16a5a1117bfac1a45f4eba2ccd346d4a1b8",
            "723427b865512433a4bc8162d996312544fae1f65d9c614857af8f3fcb5c3e74",
        ),
        (
            4097,
            "ced9b1beb0e51841ad80ab8bc7d2e494655d4bb0f8443b0249d886c095f2caf0",
            "a77116564062c2c9e13f2b86d0003bdd6c7f76d38b721ea2a04fba2885a263f6",
        ),
        (
            262_143,
            "c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22",
            "b5b23f6f4f4936d52eb9afb7ec4ccaa1fbbcd6b304c0ad3c1ff6c2ac459cb6dd",
        ),
        (
            262_144,
            "d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef",
            "fc43bac97ab5391b170c3c4fe73ccb90d4e56f00aad267a7901ccf7715828fc0",
        ),
        (
            262_145,
            "9129ad6cb023e604714a761d3a3a768cfec298e546f2adbd104dfd4eb561da0b",
            "5404c1d83f34d753d3fcda32da28fa388a2caecfd7578a25c3b9c1aca16d768e",
        ),
        (
            917_504,
            "bae320586048e4ae1bae0348fd6a584e81592fbf7c511a6dead603c12ed0e5b6",
            "e31792297b65a685d3f3fe5a0634f706f42b52cb75c6289d17c7a999b58e78b1",
        ),
        (
            1_310_720,
            "ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c",
            "a6edaea056aab9c6875cebfe4d5b7d810cbc8e3d75cbd60790e890097666c756",
        ),
    ];
    for (data_size, root, commitment) in rows {
        assert_root(Geometry::MAINNET, *data_size, root, commitment);
    }
}

#[test]
fn testing_n112_proof_vectors() {
    let geometry = Geometry::TESTING;
    let data_size = 112_u64;
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();

    let chunk2 = chunk_bytes(&geometry, &data, data_size, 2);
    let chunk_proof = tree.chunk_proof(2).unwrap();
    // spec §10: the generator printed the siblings. The last hash is the witness.
    let chunk_siblings = concat_hex(&[
        "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]);
    assert_eq!(chunk_proof[..chunk_proof.len() - HASH_SIZE], chunk_siblings);
    assert_eq!(
        &chunk_proof[chunk_proof.len() - HASH_SIZE..],
        size_witness(&geometry, data_size).as_bytes()
    );
    verify_chunk(&geometry, &commitment, data_size, 2, &chunk2, &chunk_proof).unwrap();

    let chunk3 = chunk_bytes(&geometry, &data, data_size, 3);
    let segment_proof = tree.segment_proof(3, 1, &chunk3).unwrap();
    // spec §10: the generator printed the siblings. The last hash is the witness.
    let segment_siblings = concat_hex(&[
        "c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31",
        "a642b4f0d759254ca69923daf375b3b326ffed4f7290cc3fb9afa6ba4348cf10",
        "9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]);
    assert_eq!(
        segment_proof[..segment_proof.len() - HASH_SIZE],
        segment_siblings
    );
    assert_eq!(
        &segment_proof[segment_proof.len() - HASH_SIZE..],
        size_witness(&geometry, data_size).as_bytes()
    );
    let segment_length = usize::try_from(geometry.segment_len(data_size, 3, 1).unwrap()).unwrap();
    let segment_offset = usize::try_from(geometry.segment_size()).unwrap();
    verify_segment(
        &geometry,
        &commitment,
        data_size,
        3,
        1,
        &chunk3[segment_offset..segment_offset + segment_length],
        &segment_proof,
    )
    .unwrap();

    assert_hex(
        tree.chunk_key(3).unwrap().as_bytes(),
        "0dab2c62a5c557c9b7705d1571b2501b8253dbe6ec0e131d48aee55ad684b5b8",
    );
}

/// spec §10 printed chunk leaves. For `C = 1` the root is `chunk_leaf(0, R_0)` (spec §4).
#[test]
fn testing_chunk_leaf_vectors() {
    let geometry = Geometry::TESTING;
    for (data_size, chunk_leaf_hex) in [
        (
            1_u64,
            "f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382",
        ),
        (
            32,
            "4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
        ),
    ] {
        let data = pattern(usize::try_from(data_size).unwrap());
        let tree = DataTree::from_bytes(geometry, &data).unwrap();
        let root = chunk_root(&geometry, &data).unwrap();
        assert_hex(chunk_leaf(0, &root).as_bytes(), chunk_leaf_hex);
        assert_hex(tree.data_tree_root().as_bytes(), chunk_leaf_hex);
        assert_hex(tree.chunk_leaf(0).unwrap().as_bytes(), chunk_leaf_hex);
    }

    let data_size = 112_u64;
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk3 = chunk_bytes(&geometry, &data, data_size, 3);
    let root = chunk_root(&geometry, &chunk3).unwrap();
    assert_hex(
        root.as_bytes(),
        "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2",
    );
    let printed_leaf = "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742";
    assert_hex(chunk_leaf(3, &root).as_bytes(), printed_leaf);
    assert_hex(tree.chunk_leaf(3).unwrap().as_bytes(), printed_leaf);
}

fn assert_root(geometry: Geometry, data_size: u64, root: &str, commitment: &str) {
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree =
        DataTree::from_bytes(geometry, &data).unwrap_or_else(|err| panic!("n={data_size}: {err}"));
    assert_eq!(
        u64::from(tree.chunk_count()),
        geometry.chunk_count(data_size).unwrap().into()
    );
    assert_hex(tree.data_tree_root().as_bytes(), root);
    assert_hex(tree.data_commitment().as_bytes(), commitment);
    assert_eq!(
        tree.size_witness(),
        hash::size_witness(&geometry, data_size)
    );
}

fn chunk_bytes(geometry: &Geometry, data: &[u8], data_size: u64, chunk_index: u32) -> Vec<u8> {
    let start =
        usize::try_from(chunk_index).unwrap() * usize::try_from(geometry.chunk_size()).unwrap();
    let chunk_length =
        usize::try_from(geometry.chunk_len(data_size, chunk_index).unwrap()).unwrap();
    data[start..start + chunk_length].to_vec()
}
