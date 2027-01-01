//! Checked-in hashes and roots from spec §10. The numbers in the rows are the
//! vector inputs; the hex strings are the expected digests.

use super::assert_hex;
use crate::geometry::Geometry;
use crate::hash::{self, leaf};
use crate::types::DataRoot;
use crate::types::HASH_SIZE;
use sha2::{Digest as _, Sha256};

#[test]
fn primitive_vectors() {
    assert_hex(
        leaf(b"").as_bytes(),
        "8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1",
    );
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
    hasher.update(mainnet.segment_size().to_be_bytes());
    let expected: [u8; HASH_SIZE] = hasher.finalize().into();
    assert_eq!(
        hash::data_commitment(&mainnet, &root, data_size).as_bytes(),
        &expected
    );
}
