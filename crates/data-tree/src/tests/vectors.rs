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
        "993f4b5da07a2c92f4bc8367529a877cb9326537e39e9c8b4af2448c1ed5c525",
    );
    assert_eq!(empty_at_height(0), leaf(b""));
    assert_hex(
        empty_at_height(6).as_bytes(),
        "73a4c820d226eb7ba880092f07db16413bf712277fb4a2912e1a971f77912420",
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
        "838d60c2990bc405a1a7c4d2a72ffc1ea83eb6585ea1bc976f987bce8a879b41",
    );
    assert_hex(
        hash::size_witness(&mainnet, 4096).as_bytes(),
        "772cfead6f507f6fac68035777dd22c23580b6d5192e5b67866e0b7314b5c498",
    );
    assert_hex(
        hash::size_witness(&mainnet, 262_144).as_bytes(),
        "41fa71b87a89e1925a9cd94f5cfd1a1613040f9637b982031248387312cea3df",
    );
    assert_hex(
        hash::size_witness(&mainnet, 917_504).as_bytes(),
        "c874dad0dd1787df54e46fcf6a2ccb071423ec9a73c66f8e00222f30dffa5df5",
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
    let tag_hash = Sha256::digest(hash::TreeDomainTag::Commitment.name().as_bytes());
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
            "0de55007d6c119a5402f26b3c0f521e41f44fb9a1f6a9bfec05c4d72d675321c",
            "bb00ff7fd5ff6e407481b2528afb1e1a17083f87966e7a744dcd346cb267bdf8",
        ),
        (
            8,
            "0ad007294c12773b59e0dd5b48e5da92e2300348a8146297e327050eaf753fe1",
            "f570242b57e6fe8deb0a95607ea8b98bf7160159c58221814551c268bbfaaaa2",
        ),
        (
            9,
            "ec2490a02516506a1fc54d04aae8e3e8483745bfc0030e66b3e791b87ba5f28b",
            "b2beb799c5a73d9cdfa418e18737238d8438a02297e0fa889a509d08f2825241",
        ),
        (
            32,
            "4944b6f714b414c3b5683fb542cb91a9036648f7774117b68a04a498a8df6e57",
            "be72b2dae6847f43eef85b0b5c21da537566d946e607304638f5fa9daf1d3005",
        ),
        (
            33,
            "4d4b0af1b97d172eda767a1bb5a801929ef074fda04ddb7b5d2dfe822cfdbc01",
            "55281af86561496270c159cf24c2772dbd5c8eb9fe847d612b9f81bb4e254862",
        ),
        (
            112,
            "20957d8778cd7bd85a299f8e870280f5fc079a113f408aae81ac8603a0ec9849",
            "406c4999fc7c707374303772c2e3d7fcedc660769550a8271a8ddec2f7d57545",
        ),
        (
            157,
            "dc374330fbf01a8f1a7e5dcbe701e17f5bfbeb8a6c0a9bdf4d3f6d73a80a78fa",
            "4c59468ffe09ecd2a13eb5865d958d965f7b8fe818cceac9e2f97358b25f122e",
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
            "1d4e939cef88a58e6784740a2b60534fc54440c21b9e87553b1059fabbd01f08",
            "e8c8925e9cbbc2f88560e669becf1a474b2af313680707c6ea67454913c08fc4",
        ),
        (
            4095,
            "face5a5d247cf875853dca0462f91b4f078115054aab23b18cb007b0a562602f",
            "4c00229430fd5f06244b6b6458298b7270d33c1251657d008ac9281e438a803c",
        ),
        (
            4096,
            "ee94ce5917874795ae68edab4704bec81796b3bcca5fd7603d5e1b4c18c4527f",
            "d68acb6e3e527684b4455b014992ccc141920558699a6f31c6586cf2e57b0fa8",
        ),
        (
            4097,
            "0a241200390196a7dfd8519d2373244b912b6b0d101a71e5de6586be304c68ce",
            "675ab966ce9eb254d324ccc48d1b51d50a30bcb978bdbc95ff3dbb2dd0d5cfb4",
        ),
        (
            262_143,
            "5f76f756142dc944aca680e3ce2ee2a51887d13827b031192e0d39bde0ff23ee",
            "35e4bf9d84b01d5ad6efc2e51e28a228ebf8775e6fb9d34d64b9f5a1f288b648",
        ),
        (
            262_144,
            "a49acc1b088b30fea3f630b1eda2d7215255f1a06d939d8d951af5826eb66a9b",
            "017804a8e92070cd83df33ce7919a34b91cbbcec12b7eeb3c4c2058f26f9cdbe",
        ),
        (
            262_145,
            "a68b66cc6e77c10b121e1587e380b0599dee4fa363cca84403b624022840506b",
            "538acf5e392c3173db33de376bf2b6682c78154638817ce048239c91429b8e45",
        ),
        (
            917_504,
            "619e96db526521ee199ab31b591a72a178b8e9a1fcf747f04fac1578bc1d3602",
            "97a14cdb46e962f98cf81b46e1584490b745a37b32f7e9cffe05483a5d353937",
        ),
        (
            1_310_720,
            "61096b46eac207bbe81f35d33fd6749286de037fc4176be08b8e9592a296e9cb",
            "3192dc5e007b44c8876bbd255dde79e8edb6e7f6992e48232046c8a1650e9ba5",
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
        "f94c26e2f994ef8b03483866adb7f946103f3ce7c00284ac29f1c887b4682e80",
        "df831794086a670818d206682a94e56835631bbe8588494192e02f490fd7fd7a",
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
        "2cb17d3039897ea465d62fd1987ea3b15f81088ae0d456025894673d215de9f2",
        "ebeefd574ff89ed3ab64b9331dc755dc0cd3c5a8672225436ea3b29a79a7246c",
        "93f2177c5f08bd1dcf64ec59a6a8681d621e44c504266ad96eb2a2562062ec43",
        "df831794086a670818d206682a94e56835631bbe8588494192e02f490fd7fd7a",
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
        "61725952d9725da546688ff0b03f5029aa1773f7d4aae805886099fd4defa4ce",
    );
}

/// spec §10 printed chunk leaves. For `C = 1` the root is `chunk_leaf(0, R_0)` (spec §4).
#[test]
fn testing_chunk_leaf_vectors() {
    let geometry = Geometry::TESTING;
    for (data_size, chunk_leaf_hex) in [
        (
            1_u64,
            "0de55007d6c119a5402f26b3c0f521e41f44fb9a1f6a9bfec05c4d72d675321c",
        ),
        (
            32,
            "4944b6f714b414c3b5683fb542cb91a9036648f7774117b68a04a498a8df6e57",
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
        "ae5a138e2da804cdf0c0ef05c5527e6e5c32374b8bb7d0d6b8bf3a15831e17c6",
    );
    let printed_leaf = "f94c26e2f994ef8b03483866adb7f946103f3ce7c00284ac29f1c887b4682e80";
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
