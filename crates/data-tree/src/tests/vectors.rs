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
        "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d",
    );
    assert_eq!(empty_at_height(0), leaf(b""));
    assert_hex(
        empty_at_height(6).as_bytes(),
        "2be3cf0551cc6936d461e3dc43f3c4bf50cbee1bc091925254e879f4e7665e94",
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
        "e677df7f858cd910622cfd5c6ac7bbf6200e7829c3e4a7325590a6b6309c0597",
    );
    assert_hex(
        hash::size_witness(&mainnet, 4096).as_bytes(),
        "c0c06f04b271e626a424dad90c9ad30189e210d4b9690f231d9147cdeca448f0",
    );
    assert_hex(
        hash::size_witness(&mainnet, 262_144).as_bytes(),
        "86b2be42530761806437d0632cfb93c56f9294c8cc1c8776ad01d08b3078fa49",
    );
    assert_hex(
        hash::size_witness(&mainnet, 917_504).as_bytes(),
        "438a131aaf3445c16ab8b8f66374f8ec253f8bce7acc9efd91f722e2409ef89e",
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
    hasher.update([hash::TreeDomainTag::Commitment.as_byte()]);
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
            "0f5fe2ca48d3d3f37848fc851257fc094c8b27feaa82c905b2b8ffbd177f6543",
            "1484789ef786ac19d899870f09c570e3b30fe569357bd172b51042e87735ab87",
        ),
        (
            8,
            "bed46322520adad4b5c1808a4a30269e4fdbf89e89b83a1b8439442c01db2c83",
            "4c36a645fd462ec81947122bc1c8b0a943867677cc71b9bab829b11f0dafebb6",
        ),
        (
            9,
            "ffa37bcad0b5968333e8f06b23b1f4cc430d4ae8a37a344de34ffc631dd8bf21",
            "bca6ca8075a805cba8ad4bfb37bf75aac9c1a3fed412d9b0b11168741e3cd723",
        ),
        (
            32,
            "5a3b3c37b21874d69166aa06c52a0b5dd87ec378187adab4bc9d4ee42eb0ef0d",
            "7687e7107bc1fb06ec30d9511d9fde36dd6593290c2f987deeba1ec96798d9fc",
        ),
        (
            33,
            "3bf5a0750be0980d8941fdf6778ba8b61b633599aee08a7d710d8566a4baa787",
            "77c6b9844bda984296e32693cb0e2e476318b0e5f0815372e89a0d4759756d32",
        ),
        (
            112,
            "0a22641c8d9f53afbe333e832a5187307f4d4f31a0b43dad7ea3dfc0f84deb6e",
            "0e3fd80b79b948ba038780b224bbde1ffa99e68982ebd3f1934b37d7be64715b",
        ),
        (
            157,
            "ca4c355dba86031d9f6eb8d8955305abf03cdc51de06ed264873a247148d64e1",
            "bee0d214ef6d2eaad82388b88e0177ec34ba4c6d7b59a4b280b8dd2bc8517df3",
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
            "646847d975529f524fd1f887a1dbdfb4514bece22e63e115d8a27b596bc5b827",
            "6b37e8d38bffbd2f6c6d98fdb751c5336e3989d3df58c5f7839794b27fcda179",
        ),
        (
            4095,
            "ead4d363fdb5a39a35e89c15b67574c9116018ad3f02264c1ab7a7248f44b632",
            "02dd57454fc5f775d271430b72ff9371391b0820951268eb9b6f0b0d11b83102",
        ),
        (
            4096,
            "b298a715260a196611a1a200298372756ad785dd459933d83ddfde245cd93bed",
            "7002aa691c604d33274d43a38e11a9f18c8095584c437a7a7c6fa2061fb0c519",
        ),
        (
            4097,
            "2a6d480a36e68670061d18861bb2c4308663b7c26963d4b13fbc5ccf42b463d2",
            "95f947072ba1acfbf3282ea46c9251a2362804367539464103c2e8aa9187f431",
        ),
        (
            262_143,
            "32ca509db863c5bccc517b8f6e94927da71404e1023f89c93390ff58af9326da",
            "fef86c8f6698ed0472d3d2e429b3449553903bd145ce66e78cdb528ed69b4c78",
        ),
        (
            262_144,
            "cc7b595dd3aecd15cfb5ce7a733f449e63c05545a8d5f9e8e67d5bf4b6069b0d",
            "b261308eaced11c8415adc30130caa81b0176866d10f3b7d605b221c842b20d4",
        ),
        (
            262_145,
            "5504c86e3cf316bf05ecd96a2585c3b09781382c25f6c664b5330a5a444c3101",
            "6d8c4b4e8b74e1fe76fd271673dcd9122c8237deab746d581947c0e33265d28c",
        ),
        (
            917_504,
            "7f4f92981ff51822adf2c7f7a394a9536e764256c8bd8b4d5daef31a62b8de07",
            "9e8167dfda6281659470abcf2a89e0529e79142f29d7e198061b41c6d1bb907d",
        ),
        (
            1_310_720,
            "29f12d7ecbcface82c0ca4787c60bd6d6a0fb271a173599c977eee68aff59731",
            "c6802612d7ac5f95b10733288ddba51dbc85f83844c0863337fdc69c6c6f41c0",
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
        "ec954565828ae61fff557dcb9cc3b4e6a5da4b5417db597bffc7e9d6ac716332",
        "4bde04027ed46b4dc676b850d95e5b4f8ab4092f4c374528905967fbc157e399",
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
        "82bdff7cd7950d248431b84dd588f1777777ee141ebc86ac8f72080aaf11e0e5",
        "fe43d66afa4a9a5c4f9c9da89f4ffb52635c8f342e7ffb731d68e36c5982072a",
        "fbc10578ab6a756a167ab57c071797202dd7a56d16acca9b268c230c87b0a7cc",
        "4bde04027ed46b4dc676b850d95e5b4f8ab4092f4c374528905967fbc157e399",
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
        "27529e20d53a20340c56e189d82a0d5eeaabbd7eb71679a7b4a6685fef753d76",
    );
}

/// spec §10 printed chunk leaves. For `C = 1` the root is `chunk_leaf(0, R_0)` (spec §4).
#[test]
fn testing_chunk_leaf_vectors() {
    let geometry = Geometry::TESTING;
    for (data_size, chunk_leaf_hex) in [
        (
            1_u64,
            "0f5fe2ca48d3d3f37848fc851257fc094c8b27feaa82c905b2b8ffbd177f6543",
        ),
        (
            32,
            "5a3b3c37b21874d69166aa06c52a0b5dd87ec378187adab4bc9d4ee42eb0ef0d",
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
        "dbc3c2433981a503f8ffa38629a9ec5d41501618b2afd860af52d6a93e06e8b6",
    );
    let printed_leaf = "ec954565828ae61fff557dcb9cc3b4e6a5da4b5417db597bffc7e9d6ac716332";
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
