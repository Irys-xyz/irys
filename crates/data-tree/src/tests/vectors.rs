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
            "5293f2e5f1b563640d83b1b5063e5b0b07cc5e4c78f8e7926bda846fd09bffa4",
        ),
        (
            8,
            "bed46322520adad4b5c1808a4a30269e4fdbf89e89b83a1b8439442c01db2c83",
            "afc39abf354a81498a9b5b3c37ed0e0a19eed89e37538a497d235e12d7343dc9",
        ),
        (
            9,
            "ffa37bcad0b5968333e8f06b23b1f4cc430d4ae8a37a344de34ffc631dd8bf21",
            "efaf271d873b1c50df98bee16fd80e31da257b688e17fe1e03c06ea6a47bd8c6",
        ),
        (
            32,
            "5a3b3c37b21874d69166aa06c52a0b5dd87ec378187adab4bc9d4ee42eb0ef0d",
            "8634ac4340cf1652d0b3a33f3a40ca1c01fa69e51990503f94cb28b2085c6749",
        ),
        (
            33,
            "3bf5a0750be0980d8941fdf6778ba8b61b633599aee08a7d710d8566a4baa787",
            "63ffd7676c4d52384f62da3a57ce7c4235f24302546233e15d53eec4df0fdc24",
        ),
        (
            112,
            "0a22641c8d9f53afbe333e832a5187307f4d4f31a0b43dad7ea3dfc0f84deb6e",
            "2b31a545ca0215ab3094ddecd004cdedfb4f342d7796568e6d1b433ae1b207de",
        ),
        (
            157,
            "ca4c355dba86031d9f6eb8d8955305abf03cdc51de06ed264873a247148d64e1",
            "b870a38294637553278d0e5fb7d3b037d8fa659adabb3d88cf0401924addab8d",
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
            "33c9997813fdd67463a7e9fa2d911484c677848494d88b5fcf2a835a66da0025",
        ),
        (
            4095,
            "ead4d363fdb5a39a35e89c15b67574c9116018ad3f02264c1ab7a7248f44b632",
            "00af6d9e9c69cf05bbcbe117321aefd730f6c3e0d118f0bc8ced30f7ab7aee0b",
        ),
        (
            4096,
            "b298a715260a196611a1a200298372756ad785dd459933d83ddfde245cd93bed",
            "980542154e0afe3c4338fe750bab8f57251b11dec59fae0478832e3fd6eac35c",
        ),
        (
            4097,
            "2a6d480a36e68670061d18861bb2c4308663b7c26963d4b13fbc5ccf42b463d2",
            "77806ce858d65a9c9d2bf5bc4abb0c1ddc9f5c1156dd9a86c6502b9c674670a7",
        ),
        (
            262_143,
            "32ca509db863c5bccc517b8f6e94927da71404e1023f89c93390ff58af9326da",
            "eafc95d1ad19e47fb2c7b1c2127bb1d169f62c2390a5c680a07122507c50d731",
        ),
        (
            262_144,
            "cc7b595dd3aecd15cfb5ce7a733f449e63c05545a8d5f9e8e67d5bf4b6069b0d",
            "2e30777d2cf86ccaf9a71b5e273b3302155d6e5fe4aa6d5d38b99a1184a8c68f",
        ),
        (
            262_145,
            "5504c86e3cf316bf05ecd96a2585c3b09781382c25f6c664b5330a5a444c3101",
            "93cd82e9bd9043ab6664975500931a313e9bb82a6691baff5977bc78a0685f81",
        ),
        (
            917_504,
            "7f4f92981ff51822adf2c7f7a394a9536e764256c8bd8b4d5daef31a62b8de07",
            "29ba89eb98a950fa7a00618a933ac6e23e5fef2b3d1787c0913a6cec802f2c49",
        ),
        (
            1_310_720,
            "29f12d7ecbcface82c0ca4787c60bd6d6a0fb271a173599c977eee68aff59731",
            "f9b8269704549a7278995c608fa5b6cf487fa8bdd446d76b0504d03dd5422ad0",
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
        "16d06cc6cb92333cf4b03a971fea1e13b265c655bc357d11538b22f9736b82a7",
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
