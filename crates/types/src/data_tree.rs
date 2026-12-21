//! Node-side data tree identifiers and the one seam to the `irys-data-tree`
//! crate.
//!
//! Geometry binding: a data transaction header signs `data_root` and
//! `data_size`, not the geometry. The geometry is trusted input: the node
//! takes it from the consensus configuration. An unchanged proof, or a
//! commitment already anchored under the correct geometry, fails under
//! another geometry. A commitment re-derived under a chosen geometry
//! authenticates nothing (spec §6). A future fork that changes `chunk_size`
//! or `segments_per_chunk` must refuse data transactions whose `anchor` block
//! is below its activation height, so a transaction signed for the old
//! geometry never lands under the new one.
//!
//! Each newtype wraps an [`H256`] and encodes byte-for-byte like it, so a
//! stored or signed value does not depend on which wrapper holds it. There is
//! no `From<H256>` and no `Deref`: a raw hash must be wrapped on purpose.

use crate::{H256, IrysAddress, TxChunkOffset};
use alloy_primitives::bytes::BufMut;
use alloy_rlp::{Decodable, Encodable};
/// Re-exported so node crates can name the geometry through `irys-types`.
/// A crate that matches on the tree crate's error variants depends on it
/// directly.
pub use irys_data_tree::{
    DataCommitment as RawDataCommitment, DataPath, Geometry, IngressPath, NodeHash, NotedError,
    NotedProof, NotedRoot, NotedTree, NotedVerifyError, TxRootDomain, TxRootEntry,
    verify_noted_path,
};
use irys_data_tree::{SizeError, VerifyError};
use reth_codecs::Compact;
#[cfg(feature = "db")]
use reth_db_api::{
    DatabaseError,
    table::{Compress, Decode, Decompress, Encode},
};
use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! h256_newtype {
    ($(#[$meta:meta])* $name:ident, $crate_type:ty) => {
        $(#[$meta])*
        #[derive(
            Clone, Copy, Default, Debug, PartialEq, Eq, Hash, PartialOrd, Ord,
            Serialize, Deserialize,
        )]
        #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
        #[serde(transparent)]
        pub struct $name(pub H256);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl From<$crate_type> for $name {
            fn from(value: $crate_type) -> Self {
                Self(H256::from(*value.as_bytes()))
            }
        }

        impl From<$name> for $crate_type {
            fn from(value: $name) -> Self {
                Self::from(value.0.0)
            }
        }

        impl Compact for $name {
            fn to_compact<B>(&self, buf: &mut B) -> usize
            where
                B: BufMut + AsMut<[u8]>,
            {
                self.0.to_compact(buf)
            }

            fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
                let (hash, remaining) = H256::from_compact(buf, len);
                (Self(hash), remaining)
            }
        }

        #[cfg(feature = "db")]
        impl Compress for $name {
            type Compressed = Vec<u8>;

            fn compress_to_buf<B: BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
                Compress::compress_to_buf(&self.0, buf);
            }
        }

        #[cfg(feature = "db")]
        impl Decompress for $name {
            fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
                <H256 as Decompress>::decompress(value).map(Self)
            }
        }

        #[cfg(feature = "db")]
        impl Encode for $name {
            type Encoded = <H256 as Encode>::Encoded;

            fn encode(self) -> Self::Encoded {
                Encode::encode(self.0)
            }
        }

        #[cfg(feature = "db")]
        impl Decode for $name {
            fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
                <H256 as Decode>::decode(value).map(Self)
            }
        }

        impl Encodable for $name {
            fn length(&self) -> usize {
                Encodable::length(&self.0)
            }

            fn encode(&self, out: &mut dyn BufMut) {
                Encodable::encode(&self.0, out);
            }
        }

        impl Decodable for $name {
            fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
                <H256 as Decodable>::decode(buf).map(Self)
            }
        }
    };
}

h256_newtype!(
    /// Merkle root of a data transaction's chunk tree. Signed in the header.
    DataRoot,
    irys_data_tree::DataRoot
);
h256_newtype!(
    /// Binds a [`DataRoot`] to the `data_size` and geometry it was built for.
    /// Keys the data caches, and chunk storage.
    DataCommitment,
    irys_data_tree::DataCommitment
);
h256_newtype!(
    /// Identity of one chunk of one commitment.
    ChunkKey,
    irys_data_tree::ChunkKey
);
h256_newtype!(
    /// Signer-bound root of one ingress proof range.
    IngressRoot,
    irys_data_tree::IngressRoot
);

/// The commitment for `data_root` and `data_size` under `geometry`.
pub fn data_commitment(geometry: &Geometry, data_root: DataRoot, data_size: u64) -> DataCommitment {
    irys_data_tree::data_commitment(geometry, &data_root.into(), data_size).into()
}

/// The key of chunk `chunk_index` under `data_commitment`.
pub fn chunk_key(data_commitment: DataCommitment, chunk_index: TxChunkOffset) -> ChunkKey {
    irys_data_tree::chunk_key(&data_commitment.into(), chunk_index.0).into()
}

/// Computes the signer-bound segment root for one exact chunk body.
pub fn generate_signer_chunk_root(
    geometry: &Geometry,
    chunk: &[u8],
    address: IrysAddress,
) -> eyre::Result<H256> {
    eyre::ensure!(!chunk.is_empty(), "ingress chunk must be non-empty");
    eyre::ensure!(
        u64::try_from(chunk.len())? <= geometry.chunk_size(),
        "ingress chunk exceeds the geometry chunk size"
    );
    let segment_size = usize::try_from(geometry.segment_size())?;
    let segment_count = usize::try_from(geometry.segments_per_chunk())?;
    let signer = address.0.0;
    let mut level = Vec::with_capacity(segment_count);
    for segment in chunk.chunks(segment_size) {
        level.push(irys_data_tree::ingress_segment_leaf(&signer, segment));
    }
    if level.len() < segment_count {
        let empty_segment = irys_data_tree::ingress_segment_leaf(&signer, b"");
        level.resize(segment_count, empty_segment);
    }
    // Collapse Merkle levels in-place to avoid allocating a new Vec per level.
    let mut width = level.len();
    while width > 1 {
        let next_width = width / 2;
        for i in 0..next_width {
            level[i] = irys_data_tree::ingress_node(&level[2 * i], &level[2 * i + 1]);
        }
        width = next_width;
    }
    Ok(H256::from(*level[0].as_bytes()))
}

/// Checks that `bytes` is chunk `chunk_index` of the data under
/// `data_commitment` and `data_size`, and that `proof` opens it.
///
/// Every data-chunk check and every check of a stored or received data path
/// goes through this function. Callers map the error to their own error type.
///
/// The check is anchored only when the caller takes `data_commitment` from a
/// signature-checked header (spec §6), or from a row keyed by it. A commitment
/// derived from the fields of a chunk message (for example the root and size a
/// peer sent with the chunk) is only a filter: an anchored check must follow
/// before the chunk is trusted.
pub fn verify_data_chunk(
    geometry: &Geometry,
    data_commitment: DataCommitment,
    data_size: u64,
    chunk_index: TxChunkOffset,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    // Range and byte length before the path cap. A long path must not hide a
    // bad offset or a short body. The exact length for `(data_size, c)` is
    // checked inside `verify_chunk`, after this cap.
    let chunk_count = geometry.chunk_count(data_size)?;
    let chunk_length = geometry.chunk_len(data_size, chunk_index.0)?;
    let actual = u64::try_from(bytes.len()).expect("byte length fits u64");
    if actual != chunk_length {
        return Err(VerifyError::InvalidChunkLength {
            expected: chunk_length,
            actual,
        });
    }
    let depth = irys_data_tree::depth(chunk_index.0, chunk_count)
        .expect("chunk_len already validated chunk_index < chunk_count");
    reject_chunk_path_over_maximum(proof, depth)?;
    irys_data_tree::verify_chunk(
        geometry,
        &data_commitment.into(),
        data_size,
        chunk_index.0,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

/// Opens the chunk root of chunk `chunk_index` from `proof`, with no chunk bytes.
///
/// The check costs a few small hashes. Run it before work on the chunk bytes.
/// It does not prove that the bytes exist: [`verify_data_chunk`] must follow
/// before the chunk is trusted. The anchoring rule of [`verify_data_chunk`]
/// applies here too.
pub fn verify_data_chunk_path(
    geometry: &Geometry,
    data_commitment: DataCommitment,
    data_size: u64,
    chunk_index: TxChunkOffset,
    proof: &[u8],
) -> Result<H256, VerifyError> {
    // No chunk bytes. The range still comes before the path cap.
    let chunk_count = geometry.chunk_count(data_size)?;
    let Some(depth) = irys_data_tree::depth(chunk_index.0, chunk_count) else {
        return Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: chunk_index.0,
            chunk_count,
        }));
    };
    reject_chunk_path_over_maximum(proof, depth)?;
    irys_data_tree::verify_chunk_root(
        geometry,
        &data_commitment.into(),
        data_size,
        chunk_index.0,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
    .map(|chunk_root| H256::from(*chunk_root.as_bytes()))
}

/// Reject a path longer than any chunk path before the caller copies it.
///
/// The caller has already checked the range and, when it has chunk bytes, the
/// byte length. The bound is [`irys_data_tree::max_chunk_path_len`]. On
/// rejection, `expected` is the exact length for `(data_size, c)`.
fn reject_chunk_path_over_maximum(proof: &[u8], depth: u32) -> Result<(), VerifyError> {
    let max_length = irys_data_tree::max_chunk_path_len();
    if proof.len() > max_length {
        let expected = irys_data_tree::CHUNK_ROOT_ITEM_SIZE
            + usize::try_from(depth).expect("depth fits usize") * irys_data_tree::HASH_SIZE;
        Err(VerifyError::InvalidProofLength {
            expected,
            actual: proof.len(),
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use proptest::prelude::*;

    #[test]
    fn in_place_signer_roots_match_the_ingress_tree() -> eyre::Result<()> {
        let signer = IrysAddress::from([0x37; 20]);
        for geometry in [Geometry::TESTING, Geometry::MAINNET] {
            let full = usize::try_from(geometry.chunk_size())?;
            let segment = usize::try_from(geometry.segment_size())?;
            let body: Vec<_> = (0..=u8::MAX).cycle().take(full).collect();
            for len in [1, segment, segment + 1, full - 1, full] {
                let chunk = &body[..len];
                let expected = irys_data_tree::signer_chunk_root(&geometry, &signer.0.0, chunk)?;
                assert_eq!(
                    generate_signer_chunk_root(&geometry, chunk, signer)?.as_bytes(),
                    expected.as_bytes()
                );
            }
        }
        Ok(())
    }

    /// Every codec the node applies to a hash, as the encoded bytes.
    /// One helper per codec keeps each assertion readable.
    fn json_bytes<T: Serialize>(value: &T) -> Vec<u8> {
        serde_json::to_vec(value).unwrap()
    }

    fn compact_bytes<T: Compact>(value: &T) -> Vec<u8> {
        let mut buf = BytesMut::new();
        value.to_compact(&mut buf);
        buf.to_vec()
    }

    #[cfg(feature = "db")]
    fn compress_bytes<T: Compress>(value: T) -> Vec<u8> {
        Compress::compress(value).as_ref().to_vec()
    }

    #[cfg(feature = "db")]
    fn table_key_bytes<T: Encode>(value: T) -> Vec<u8> {
        Encode::encode(value).as_ref().to_vec()
    }

    fn rlp_bytes<T: Encodable>(value: &T) -> Vec<u8> {
        let mut buf = Vec::new();
        value.encode(&mut buf);
        buf
    }

    macro_rules! assert_encodes_like_h256 {
        ($newtype:expr, $hash:expr) => {
            assert_eq!(json_bytes(&$newtype), json_bytes(&$hash));
            assert_eq!(compact_bytes(&$newtype), compact_bytes(&$hash));
            #[cfg(feature = "db")]
            assert_eq!(compress_bytes($newtype), compress_bytes($hash));
            #[cfg(feature = "db")]
            assert_eq!(table_key_bytes($newtype), table_key_bytes($hash));
            assert_eq!(rlp_bytes(&$newtype), rlp_bytes(&$hash));
        };
    }

    #[test]
    fn every_encoding_equals_the_h256_encoding() {
        let hash = H256::random();
        assert_encodes_like_h256!(DataRoot(hash), hash);
        assert_encodes_like_h256!(DataCommitment(hash), hash);
        assert_encodes_like_h256!(ChunkKey(hash), hash);
        assert_encodes_like_h256!(IngressRoot(hash), hash);
    }

    #[test]
    fn data_commitment_equals_the_crate() {
        let geometry = Geometry::TESTING;
        let root = DataRoot(H256::random());
        let expected = irys_data_tree::data_commitment(&geometry, &root.into(), 96);
        assert_eq!(
            irys_data_tree::DataCommitment::from(data_commitment(&geometry, root, 96)),
            expected
        );
    }

    #[test]
    fn chunk_key_equals_the_crate() {
        let commitment = DataCommitment(H256::random());
        let expected = irys_data_tree::chunk_key(&commitment.into(), 3);
        assert_eq!(
            irys_data_tree::ChunkKey::from(chunk_key(commitment, TxChunkOffset(3))),
            expected
        );
    }

    #[test]
    fn seam_accepts_every_honest_chunk_and_rejects_one_changed_byte() {
        let config = crate::ConsensusConfig::testing();
        let geometry = config.data_tree_geometry().unwrap();
        let signer = crate::irys::IrysSigner::random_signer(&config);
        // Two full chunks and a short last chunk.
        let data_size = geometry.chunk_size() * 2 + 5;
        let data: Vec<u8> = (0..data_size).map(|byte| byte as u8).collect();
        let tx = signer.create_transaction(data, H256::zero()).unwrap();
        let header = &tx.header;
        let chunks = tx.data_chunks().unwrap();
        assert_eq!(chunks.len(), 3);

        for chunk in &chunks {
            let proof = tx.chunk_proof(chunk.tx_offset).unwrap();
            assert_eq!(
                verify_data_chunk(
                    &geometry,
                    header.data_commitment(&geometry),
                    header.data_size,
                    chunk.tx_offset,
                    &chunk.bytes.0,
                    &proof.0,
                ),
                Ok(()),
                "honest chunk {}",
                chunk.tx_offset
            );

            let mut changed = chunk.bytes.0.clone();
            changed[0] ^= 1;
            assert!(
                verify_data_chunk(
                    &geometry,
                    header.data_commitment(&geometry),
                    header.data_size,
                    chunk.tx_offset,
                    &changed,
                    &proof.0,
                )
                .is_err(),
                "changed byte in chunk {}",
                chunk.tx_offset
            );
        }
    }

    #[test]
    fn seam_returns_each_verify_error() {
        let config = crate::ConsensusConfig::testing();
        let geometry = config.data_tree_geometry().unwrap();
        let signer = crate::irys::IrysSigner::random_signer(&config);
        let data_size = geometry.chunk_size() * 2;
        // The chunk index binds each leaf and proof.
        // Use two proofs to test a proof mismatch.
        let data: Vec<u8> = (0..data_size).map(|byte| byte as u8).collect();
        let tx = signer.create_transaction(data, H256::zero()).unwrap();
        let root = tx.header.data_root;
        let commitment = data_commitment(&geometry, root, data_size);
        let chunk = &tx.data_chunks().unwrap()[0];
        let proof = tx.chunk_proof(TxChunkOffset(0)).unwrap().0;
        let other_proof = tx.chunk_proof(TxChunkOffset(1)).unwrap().0;
        let verify = |chunk_index: u32, bytes: &[u8], proof: &[u8]| {
            verify_data_chunk(
                &geometry,
                commitment,
                data_size,
                TxChunkOffset(chunk_index),
                bytes,
                proof,
            )
        };

        assert!(matches!(
            verify(2, &chunk.bytes.0, &proof),
            Err(irys_data_tree::VerifyError::Size(
                irys_data_tree::SizeError::ChunkIndexOutOfRange { .. }
            ))
        ));
        assert_eq!(
            verify(0, &chunk.bytes.0[1..], &proof),
            Err(irys_data_tree::VerifyError::InvalidChunkLength {
                expected: geometry.chunk_size(),
                actual: geometry.chunk_size() - 1,
            })
        );
        assert!(matches!(
            verify(0, &chunk.bytes.0, &proof[1..]),
            Err(irys_data_tree::VerifyError::InvalidProofLength { .. })
        ));
        // Another size changes the commitment, so the honest proof fails.
        assert_eq!(
            verify_data_chunk(
                &geometry,
                commitment,
                data_size - 1,
                TxChunkOffset(0),
                &chunk.bytes.0,
                &proof,
            ),
            Err(irys_data_tree::VerifyError::CommitmentMismatch)
        );
        // A proof for another chunk does not open this one.
        assert_eq!(
            verify(0, &chunk.bytes.0, &other_proof),
            Err(irys_data_tree::VerifyError::ChunkIndexMismatch {
                expected: 0,
                actual: 1,
            })
        );
        // Another root does not open this proof.
        assert_eq!(
            verify_data_chunk(
                &geometry,
                data_commitment(&geometry, DataRoot(H256::random()), data_size),
                data_size,
                TxChunkOffset(0),
                &chunk.bytes.0,
                &proof,
            ),
            Err(irys_data_tree::VerifyError::CommitmentMismatch)
        );
    }

    /// One chunk. The exact path is the chunk index and the chunk root.
    fn one_chunk() -> (Geometry, DataCommitment, Vec<u8>) {
        let geometry = Geometry::TESTING;
        let bytes = vec![7_u8; 32];
        let tree = irys_data_tree::DataTree::from_bytes(geometry, &bytes).unwrap();
        let root = DataRoot(H256(*tree.data_root().as_bytes()));
        let commitment = data_commitment(&geometry, root, 32);
        (geometry, commitment, bytes)
    }

    #[test]
    fn a_path_of_1060_bytes_uses_the_length_for_this_chunk() {
        let (geometry, commitment, bytes) = one_chunk();
        let path = vec![0_u8; 1060];
        let expected = irys_data_tree::CHUNK_ROOT_ITEM_SIZE;
        assert_eq!(
            verify_data_chunk(&geometry, commitment, 32, TxChunkOffset(0), &bytes, &path,),
            Err(VerifyError::InvalidProofLength {
                expected,
                actual: 1060,
            })
        );
        assert_eq!(
            verify_data_chunk_path(&geometry, commitment, 32, TxChunkOffset(0), &path),
            Err(VerifyError::InvalidProofLength {
                expected,
                actual: 1060,
            })
        );
    }

    #[test]
    fn a_path_of_1061_bytes_fails_at_the_maximum() {
        let (geometry, commitment, bytes) = one_chunk();
        assert_eq!(irys_data_tree::max_chunk_path_len(), 1060);
        let expected = irys_data_tree::CHUNK_ROOT_ITEM_SIZE;
        let path = vec![0_u8; 1061];
        assert_eq!(
            verify_data_chunk(&geometry, commitment, 32, TxChunkOffset(0), &bytes, &path,),
            Err(VerifyError::InvalidProofLength {
                expected,
                actual: 1061,
            })
        );
        assert_eq!(
            verify_data_chunk_path(&geometry, commitment, 32, TxChunkOffset(0), &path),
            Err(VerifyError::InvalidProofLength {
                expected,
                actual: 1061,
            })
        );
        // A short body fails as a length error. The path cap does not run first.
        assert_eq!(
            verify_data_chunk(
                &geometry,
                commitment,
                32,
                TxChunkOffset(0),
                &bytes[..31],
                &path,
            ),
            Err(VerifyError::InvalidChunkLength {
                expected: 32,
                actual: 31,
            })
        );
    }

    #[test]
    fn a_bad_offset_with_a_long_path_is_a_range_error() {
        let (geometry, commitment, bytes) = one_chunk();
        let path = vec![0_u8; 1061];
        assert!(
            matches!(
                verify_data_chunk(&geometry, commitment, 32, TxChunkOffset(1), &bytes, &path,),
                Err(VerifyError::Size(
                    irys_data_tree::SizeError::ChunkIndexOutOfRange { .. }
                ))
            ),
            "chunk bytes"
        );
        assert!(
            matches!(
                verify_data_chunk_path(&geometry, commitment, 32, TxChunkOffset(1), &path),
                Err(VerifyError::Size(
                    irys_data_tree::SizeError::ChunkIndexOutOfRange { .. }
                ))
            ),
            "path only"
        );
        assert!(matches!(
            verify_data_chunk(&geometry, commitment, 0, TxChunkOffset(0), &bytes, &path,),
            Err(VerifyError::Size(
                irys_data_tree::SizeError::DataSizeOutOfRange { .. }
            ))
        ));
    }

    #[test]
    fn path_seam_opens_the_chunk_root_without_bytes() {
        let config = crate::ConsensusConfig::testing();
        let geometry = config.data_tree_geometry().unwrap();
        let signer = crate::irys::IrysSigner::random_signer(&config);
        let data_size = geometry.chunk_size() * 2 + 5;
        let data: Vec<u8> = (0..data_size).map(|byte| byte as u8).collect();
        let tx = signer.create_transaction(data, H256::zero()).unwrap();
        let commitment = tx.header.data_commitment(&geometry);

        for chunk in &tx.data_chunks().unwrap() {
            let proof = tx.chunk_proof(chunk.tx_offset).unwrap().0;
            let expected = irys_data_tree::chunk_root(&geometry, &chunk.bytes.0).unwrap();
            assert_eq!(
                verify_data_chunk_path(&geometry, commitment, data_size, chunk.tx_offset, &proof),
                Ok(H256::from(*expected.as_bytes()))
            );

            let mut other_root = proof.clone();
            other_root[4] ^= 1;
            assert_eq!(
                verify_data_chunk_path(
                    &geometry,
                    commitment,
                    data_size,
                    chunk.tx_offset,
                    &other_root
                ),
                Err(VerifyError::CommitmentMismatch)
            );
        }
    }

    macro_rules! assert_round_trips_every_codec {
        ($newtype:ident, $bytes:expr) => {{
            let value = $newtype(H256($bytes));
            let from_json: $newtype = serde_json::from_slice(&json_bytes(&value)).unwrap();
            assert_eq!(from_json, value);

            let compact = compact_bytes(&value);
            let (from_compact, remaining) = $newtype::from_compact(&compact, compact.len());
            assert_eq!(from_compact, value);
            assert!(remaining.is_empty());

            let rlp = rlp_bytes(&value);
            assert_eq!(
                <$newtype as Decodable>::decode(&mut rlp.as_slice()).unwrap(),
                value
            );

            #[cfg(feature = "db")]
            {
                let compressed = compress_bytes(value);
                assert_eq!(
                    <$newtype as Decompress>::decompress(&compressed).unwrap(),
                    value
                );
                let key = table_key_bytes(value);
                assert_eq!(<$newtype as Decode>::decode(&key).unwrap(), value);
            }
        }};
    }

    proptest! {
        #[test]
        fn each_newtype_round_trips_every_codec(bytes in any::<[u8; 32]>()) {
            assert_round_trips_every_codec!(DataRoot, bytes);
            assert_round_trips_every_codec!(DataCommitment, bytes);
            assert_round_trips_every_codec!(ChunkKey, bytes);
        }
    }
}
