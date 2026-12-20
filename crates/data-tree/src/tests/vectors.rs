//! Checked-in hashes and roots from spec §10. The numbers in the rows are the
//! vector inputs; the hex strings are the expected digests.

use super::{assert_hex, concat_hex, empty_at_height, pattern};
use super::{verify_chunk, verify_segment};
use crate::MAX_SUBTREE_HEIGHT;
use crate::SubtreeHeight;
use crate::geometry::Geometry;
use crate::hash::{self, leaf};
use crate::types::DataRoot;
use crate::types::{CHUNK_ROOT_ITEM_SIZE, HASH_SIZE};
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
    // The commitment has its own tag, so it does not have the form of an internal node (spec §4).
    // Any filler byte. This check is for the commitment formula, not the filler value.
    let root = DataRoot::from([9_u8; HASH_SIZE]);
    let data_size = 123_u64;
    let mut hasher = Sha256::new();
    let tag_hash = Sha256::digest(hash::TreeDomainTag::DataCommitment.name().as_bytes());
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    hasher.update(root.as_bytes());
    hasher.update(data_size.to_be_bytes());
    hasher.update(mainnet.chunk_size().to_be_bytes());
    hasher.update(64_u16.to_be_bytes());
    let expected: [u8; HASH_SIZE] = hasher.finalize().into();
    assert_eq!(
        hash::data_commitment(&mainnet, &root, data_size).as_bytes(),
        &expected
    );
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
            "fe1e836ac9a2462f1165f1dffd55281f6b835bed57692a6ba605f1c573cfa679",
        ),
        (
            8,
            "7892def72f21fd1a39871622c80693a8182b488a2f79b419d91bc33512e26b2c",
            "d5dfed24f995792ff09f38d684c71f3a95f7d58f85552948d10db8b4a10b6fd4",
        ),
        (
            9,
            "64f7d0c3a015bad3bd0b3e04b83e4cfb80054edbeaf36bef7d791a677c346e6e",
            "06b9ce11cff4f92e38466cc26f076b2195f5c04260552d2651393e5ffd604036",
        ),
        (
            32,
            "4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
            "69a78b2153f6e91a3e66f8176d6334f273510355a1ee5e94933588c1505b5be2",
        ),
        (
            33,
            "92e460157dc6ff6b6932a47d88072910ebf513dc7936158f800cdc15c508be2d",
            "0e32792f72d73cfa263ab6c5dfdec20018f994c1bd439f486c4cb9c128465912",
        ),
        (
            112,
            "fbe819b8e5a6a056cfd8d4b8243d5c5c6693afea2912bab29f2f7de68729e29b",
            "2ba72399460db7c48c4e4615280d5b70cbe932640cb549ac2f10fe55aa4f1e05",
        ),
        (
            157,
            "5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903",
            "7e6fe027aaa70f9d22ad518fd42a8fd9d97e649f2772f6c9996392f75a91f885",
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
            "80cdbef8e8f5fd198597b71b82c620446026da22b16b31af390bfbdfc12ae1be",
        ),
        (
            4095,
            "ed96c8f7d57d511c8e617b3de0398fc27ee58d7123cefc8029f0a1ac44127328",
            "e81c93cfc9d0f79879c83040b3a941fbb3e8aa9013694507ec20b548c7e4e6c9",
        ),
        (
            4096,
            "348af6752f79447afc7328d6a3f7c16a5a1117bfac1a45f4eba2ccd346d4a1b8",
            "1102e429ac735a2e14862366d910b49a1a3ea0980ee9945453bfd8f190249e4d",
        ),
        (
            4097,
            "ced9b1beb0e51841ad80ab8bc7d2e494655d4bb0f8443b0249d886c095f2caf0",
            "5d9844ccb285f0e8a4b4f2012d54f4aa32daf1a3cce1e5a3e2ede14992f6c8c4",
        ),
        (
            262_143,
            "c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22",
            "1f5a47b9fb23910a0ce1344e9b7c643c7c605ec6a54a29004ae0bceb851f1366",
        ),
        (
            262_144,
            "d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef",
            "700064c0b96561131e090315d2f4bfcb2658e14935a6f179116103ce3517d054",
        ),
        (
            262_145,
            "9129ad6cb023e604714a761d3a3a768cfec298e546f2adbd104dfd4eb561da0b",
            "3a089acbceda165f29756272929c07c80cb098af61aaa895ae9b9cab4e753534",
        ),
        (
            917_504,
            "bae320586048e4ae1bae0348fd6a584e81592fbf7c511a6dead603c12ed0e5b6",
            "e24227c2d2c2e9718a3ed22b5f1eb27e8ef25865b979cca3f0ffc03804a2caa8",
        ),
        (
            1_310_720,
            "ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c",
            "5563822a608ed6e6e0b0b507c19ea60a191e96f663fa4204419d605347bea06a",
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
    // spec §10: `be32(2)`, the printed chunk root, then the siblings.
    let expected_chunk_proof = concat_hex(&[
        "00000002",
        "7405ba8c3e47f4e6801ebe82f359b2ef77c686214b57faac553e185f5042edab",
        "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]);
    assert_eq!(chunk_proof.as_bytes(), expected_chunk_proof);
    assert_eq!(chunk_proof.len(), CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE);
    verify_chunk(&geometry, &commitment, data_size, 2, &chunk2, &chunk_proof).unwrap();

    let chunk3 = chunk_bytes(&geometry, &data, data_size, 3);
    let segment_proof = tree.segment_proof(3, 1, &chunk3).unwrap();
    // spec §10: `be16(1)`, the in-chunk siblings, `be32(3)`, the printed chunk
    // root, then the chunk siblings. Directions come from the checked `(c, s)`.
    let expected_segment_proof = concat_hex(&[
        "0001",
        "c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31",
        "a642b4f0d759254ca69923daf375b3b326ffed4f7290cc3fb9afa6ba4348cf10",
        "00000003",
        "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2",
        "9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]);
    assert_eq!(segment_proof.as_bytes(), expected_segment_proof);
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
        "6b0af64cce2dc3f09364703da84bb1b901e517a632b0e0759ee814bd2ee26ae1",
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
        assert_hex(tree.data_root().as_bytes(), chunk_leaf_hex);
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
        u64::from(geometry.chunk_count(data_size).unwrap())
    );
    assert_hex(tree.data_root().as_bytes(), root);
    assert_hex(tree.data_commitment().as_bytes(), commitment);
}

fn chunk_bytes(geometry: &Geometry, data: &[u8], data_size: u64, chunk_index: u32) -> Vec<u8> {
    let start =
        usize::try_from(chunk_index).unwrap() * usize::try_from(geometry.chunk_size()).unwrap();
    let chunk_length =
        usize::try_from(geometry.chunk_len(data_size, chunk_index).unwrap()).unwrap();
    data[start..start + chunk_length].to_vec()
}
