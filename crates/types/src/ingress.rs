use crate::irys::IrysSigner;
use crate::{
    DataCommitment, DataTreeRoot, H256, IngressMerkleLeaf, IrysAddress, IrysSignature, Node,
    Signable, VersionDiscriminant, Versioned, decode_rlp_version, encode_rlp_version,
    generate_data_root, generate_ingress_leaves, generate_ingress_root_from_leaves,
    ingress_leaves_for_range,
};
use alloy_primitives::{ChainId, keccak256};
use alloy_rlp::Encodable as _;
use bytes::BufMut;
use irys_data_tree::Geometry;
use irys_macros_integer_tagged::IntegerTagged;
use reth_codecs::Compact;
#[cfg(feature = "db")]
use reth_db::DatabaseError;
#[cfg(feature = "db")]
use reth_db_api::table::{Compress, Decompress};
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};

#[derive(Debug, Clone, PartialEq, IntegerTagged, Eq, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(u8)]
#[integer_tagged(tag = "version")]
pub enum IngressProof {
    #[integer_tagged(version = 2)]
    V2(IngressProofV2) = 2,
}

impl Default for IngressProof {
    fn default() -> Self {
        Self::V2(Default::default())
    }
}

impl Deref for IngressProof {
    type Target = IngressProofV2;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::V2(inner) => inner,
        }
    }
}

impl DerefMut for IngressProof {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::V2(inner) => inner,
        }
    }
}

impl alloy_rlp::Encodable for IngressProof {
    fn encode(&self, out: &mut dyn BufMut) {
        let mut buf = Vec::new();
        match self {
            Self::V2(inner) => {
                inner.encode(&mut buf);
            }
        }
        encode_rlp_version(buf, self.version(), out);
    }
}

impl alloy_rlp::Decodable for IngressProof {
    fn decode(buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        let (version, inner_buf) = decode_rlp_version(buf)?;
        let inner_buf = &mut &inner_buf[..];

        match version {
            2 => {
                let inner = IngressProofV2::decode(inner_buf)?;
                Ok(Self::V2(inner))
            }
            _ => Err(alloy_rlp::Error::Custom("Unknown version")),
        }
    }
}

impl Signable for IngressProof {
    fn encode_for_signing(&self, out: &mut dyn BufMut) {
        self.encode(out);
    }
}

impl VersionDiscriminant for IngressProof {
    fn version(&self) -> u8 {
        match self {
            Self::V2(_) => 2,
        }
    }
}

impl IngressProof {
    pub fn recover_signer(&self) -> eyre::Result<IrysAddress> {
        let prehash = self.signature_hash();
        self.signature.recover_signer(prehash)
    }

    pub fn data_commitment(&self, geometry: &Geometry) -> eyre::Result<DataCommitment> {
        geometry.chunk_count(self.data_size)?;
        Ok(crate::data_tree::data_commitment(
            geometry,
            self.data_tree_root,
            self.data_size,
        ))
    }

    pub fn pre_validate(
        &self,
        expected: &DataCommitment,
        geometry: &Geometry,
    ) -> eyre::Result<IrysAddress> {
        eyre::ensure!(
            self.data_commitment(geometry)? == *expected,
            "Ingress proof data commitment mismatch"
        );
        let chunk_count = geometry.chunk_count(self.data_size)?;
        eyre::ensure!(
            self.chunk_start < self.chunk_end && self.chunk_end <= chunk_count,
            "Ingress proof range must be non-empty and within the data chunk count"
        );
        self.recover_signer()
    }

    /// Covers the signed fields and signature, so changing a signed field
    /// cannot preserve the proof ID.
    pub fn id(&self) -> H256 {
        let mut bytes = Vec::with_capacity(32 + 65);
        bytes.extend_from_slice(&self.signature_hash());
        bytes.extend_from_slice(&self.signature.as_bytes());
        H256::from(keccak256(bytes).0)
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CachedIngressProof {
    pub address: IrysAddress,
    pub proof: IngressProof,
}

// MDBX orders dupsort rows by their encoded value bytes. Keep the composite
// subkey uncompressed and big-endian at the front of every row.
impl Compact for CachedIngressProof {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        buf.put_slice(self.address.as_slice());
        buf.put_slice(&self.proof.chunk_start.to_be_bytes());
        self.proof.to_compact(buf) + IrysAddress::len_bytes() + u32::BITS as usize / 8
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        let subkey_len = IrysAddress::len_bytes() + u32::BITS as usize / 8;
        let address = IrysAddress::from_slice(&buf[..IrysAddress::len_bytes()]);
        let (proof, remaining) =
            IngressProof::from_compact(&buf[subkey_len..], len.saturating_sub(subkey_len));
        (Self { address, proof }, remaining)
    }
}

#[derive(
    Debug,
    Default,
    Clone,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    alloy_rlp::RlpEncodable,
    alloy_rlp::RlpDecodable,
    Compact,
)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct IngressProofV2 {
    #[rlp(skip)]
    #[rlp(default)]
    pub signature: IrysSignature,
    pub data_tree_root: DataTreeRoot,
    pub data_size: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub proof: H256,
    pub chain_id: ChainId,
    pub anchor: H256,
}

impl Versioned for IngressProofV2 {
    const VERSION: u8 = 2;
}

#[cfg(feature = "db")]
impl Compress for IngressProofV2 {
    type Compressed = Vec<u8>;
    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let _ = Compact::to_compact(&self, buf);
    }
}
#[cfg(feature = "db")]
impl Decompress for IngressProofV2 {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let (obj, _) = Compact::from_compact(value, value.len());
        Ok(obj)
    }
}

/// The address-bound ingress tree over `chunks` uses the existing tree
/// encoder, so its root does not depend on the data tree.
pub fn generate_ingress_proof_tree<C: AsRef<[u8]>>(
    chunks: impl Iterator<Item = eyre::Result<C>>,
    address: IrysAddress,
) -> eyre::Result<Node> {
    generate_data_root(generate_ingress_leaves(chunks, address)?)
}

pub fn generate_ingress_proof<C: AsRef<[u8]>>(
    signer: &IrysSigner,
    data_tree_root: DataTreeRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    chunks: impl Iterator<Item = eyre::Result<C>>,
    chain_id: u64,
    anchor: H256,
) -> eyre::Result<IngressProof> {
    let leaves = ingress_leaves_for_range(
        chunks,
        signer.address(),
        chunk_start,
        data_size,
        signer.data_tree_geometry.chunk_size(),
    )?;
    generate_ingress_proof_from_leaves(
        signer,
        data_tree_root,
        data_size,
        chunk_start,
        chunk_end,
        leaves,
        chain_id,
        anchor,
    )
}

/// Signs the existing ingress-proof payload for a precomputed ingress root.
/// This is deliberately the same payload and signer path used by full-body
/// generation; only the storage lifecycle that produced `ingress_root` differs.
pub fn generate_ingress_proof_from_root(
    signer: &IrysSigner,
    data_tree_root: DataTreeRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    ingress_root: H256,
    chain_id: u64,
    anchor: H256,
) -> eyre::Result<IngressProof> {
    let mut proof = IngressProof::V2(IngressProofV2 {
        signature: Default::default(),
        data_tree_root,
        data_size,
        chunk_start,
        chunk_end,
        proof: ingress_root,
        chain_id,
        anchor,
    });

    signer.sign_ingress_proof(&mut proof)?;
    Ok(proof)
}

/// Builds and signs an ingress proof from ordered compact leaves.
pub fn generate_ingress_proof_from_leaves(
    signer: &IrysSigner,
    data_tree_root: DataTreeRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    leaves: impl IntoIterator<Item = IngressMerkleLeaf>,
    chain_id: u64,
    anchor: H256,
) -> eyre::Result<IngressProof> {
    let leaves = leaves.into_iter().collect::<Vec<_>>();
    let expected_leaf_count: usize = chunk_end
        .checked_sub(chunk_start)
        .ok_or_else(|| eyre::eyre!("Ingress proof range end is before its start"))?
        .try_into()?;
    eyre::ensure!(
        leaves.len() == expected_leaf_count,
        "Ingress proof leaf count does not match its range"
    );
    let root = generate_ingress_root_from_leaves(leaves)?;
    generate_ingress_proof_from_root(
        signer,
        data_tree_root,
        data_size,
        chunk_start,
        chunk_end,
        H256(root.id),
        chain_id,
        anchor,
    )
}

pub fn verify_ingress_proof_range<C: AsRef<[u8]>>(
    proof: &IngressProof,
    chunks_in_range: &[C],
    chain_id: ChainId,
    chunk_size: u64,
) -> eyre::Result<IrysAddress> {
    eyre::ensure!(
        chain_id == proof.chain_id,
        "Ingress proof chain ID mismatch"
    );
    eyre::ensure!(chunk_size > 0, "Chunk size must be non-zero");
    let expected_chunk_count: usize = proof
        .chunk_end
        .checked_sub(proof.chunk_start)
        .ok_or_else(|| eyre::eyre!("Ingress proof range end is before its start"))?
        .try_into()?;
    eyre::ensure!(
        expected_chunk_count > 0 && chunks_in_range.len() == expected_chunk_count,
        "Ingress proof chunk count does not match its range"
    );
    for (range_offset, chunk) in chunks_in_range.iter().enumerate() {
        let chunk_index = proof
            .chunk_start
            .checked_add(range_offset.try_into()?)
            .ok_or_else(|| eyre::eyre!("Ingress proof chunk index overflow"))?;
        let (chunk_byte_start, chunk_byte_end) =
            crate::expected_chunk_byte_range(chunk_index.into(), proof.data_size, chunk_size)?;
        let expected_length: usize = (chunk_byte_end - chunk_byte_start).try_into()?;
        eyre::ensure!(
            chunk.as_ref().len() == expected_length,
            "Ingress proof chunk length does not match its transaction position"
        );
    }

    let recovered_address = proof.recover_signer()?;
    let leaves = ingress_leaves_for_range(
        chunks_in_range.iter().map(Ok),
        recovered_address,
        proof.chunk_start,
        proof.data_size,
        chunk_size,
    )?;
    let rebuilt_root = generate_ingress_root_from_leaves(leaves)?;
    eyre::ensure!(
        H256(rebuilt_root.id) == proof.proof,
        "Ingress proof root mismatch"
    );
    Ok(recovered_address)
}

#[cfg(test)]
mod tests {
    use alloy_rlp::{Decodable as _, Encodable as _};

    use crate::{
        ConsensusConfig, DataTreeRoot, H256,
        data_tree::data_commitment,
        ingress::{IngressProof, IngressProofV2},
        irys::IrysSigner,
        merkle::{
            generate_ingress_leaves, generate_ingress_root_from_leaves, ingress_leaves_for_range,
        },
    };

    use super::{generate_ingress_proof, generate_ingress_proof_from_leaves};

    fn proof_for_range(
        signer: &IrysSigner,
        data_tree_root: DataTreeRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
        chunks: &[Vec<u8>],
    ) -> eyre::Result<IngressProof> {
        generate_ingress_proof(
            signer,
            data_tree_root,
            data_size,
            chunk_start,
            chunk_end,
            chunks.iter().map(|chunk| Ok(chunk.as_slice())),
            17,
            H256::repeat_byte(9),
        )
    }

    #[test]
    fn whole_range_root_equals_the_full_tx_root() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunk_size = config.chunk_size;
        let chunks = [
            vec![1_u8; chunk_size as usize],
            vec![2_u8; chunk_size as usize],
            vec![3_u8; 7],
        ];
        let data_size = chunk_size * 2 + 7;
        let data_tree_root = DataTreeRoot(H256::repeat_byte(7));
        let anchor = H256::repeat_byte(9);
        let leaves = ingress_leaves_for_range(
            chunks.iter().map(|chunk| Ok(chunk.as_slice())),
            signer.address(),
            0,
            data_size,
            chunk_size,
        )?;
        let from_leaves = generate_ingress_proof_from_leaves(
            &signer,
            data_tree_root,
            data_size,
            0,
            3,
            leaves,
            17,
            anchor,
        )?;
        let from_chunks = proof_for_range(&signer, data_tree_root, data_size, 0, 3, &chunks)?;

        assert_eq!(from_leaves, from_chunks);
        Ok(())
    }

    #[test]
    fn range_root_uses_absolute_byte_bounds() -> eyre::Result<()> {
        let address = crate::IrysAddress::from([0x11_u8; 20]);
        let chunks = [vec![2_u8; 32], vec![3_u8; 32], vec![4_u8; 11]];
        let range_leaves = ingress_leaves_for_range(
            chunks.iter().map(|chunk| Ok(chunk.as_slice())),
            address,
            2,
            32 * 4 + 11,
            32,
        )?;
        let range_root = generate_ingress_root_from_leaves(range_leaves)?;
        let relative_root = crate::generate_data_root(generate_ingress_leaves(
            chunks.iter().map(|chunk| Ok(chunk.as_slice())),
            address,
        )?)?;

        assert_ne!(range_root.id, relative_root.id);
        Ok(())
    }

    #[test]
    fn signature_covers_the_range() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunk_size = config.chunk_size;
        let chunks = [vec![1_u8; chunk_size as usize], vec![2_u8; 9]];
        let mut proof = proof_for_range(
            &signer,
            DataTreeRoot(H256::repeat_byte(7)),
            chunk_size + 9,
            0,
            2,
            &chunks,
        )?;

        proof.chunk_end = 1;
        assert_ne!(proof.recover_signer()?, signer.address());
        Ok(())
    }

    #[test]
    fn id_covers_signed_fields_and_signature() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(
            &signer,
            DataTreeRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            &chunks,
        )?;
        let unchanged = proof.clone();
        let mut changed = proof.clone();
        changed.chain_id += 1;

        assert_eq!(proof.id(), unchanged.id());
        assert_ne!(proof.id(), changed.id());
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_another_commitment() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let data_tree_root = DataTreeRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(&signer, data_tree_root, config.chunk_size, 0, 1, &chunks)?;
        let another_commitment = data_commitment(
            &geometry,
            DataTreeRoot(H256::repeat_byte(8)),
            config.chunk_size,
        );

        assert!(proof.pre_validate(&another_commitment, &geometry).is_err());
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_a_range_past_chunk_count() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let data_tree_root = DataTreeRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let mut proof = proof_for_range(&signer, data_tree_root, config.chunk_size, 0, 1, &chunks)?;
        proof.chunk_end = geometry.chunk_count(proof.data_size)? + 1;
        let expected = proof.data_commitment(&geometry)?;

        assert!(proof.pre_validate(&expected, &geometry).is_err());
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_an_empty_range() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let data_tree_root = DataTreeRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let mut proof = proof_for_range(&signer, data_tree_root, config.chunk_size, 0, 1, &chunks)?;
        proof.chunk_end = proof.chunk_start;
        let expected = proof.data_commitment(&geometry)?;

        assert!(proof.pre_validate(&expected, &geometry).is_err());
        Ok(())
    }

    #[test]
    fn verify_range_accepts_a_middle_range_and_a_short_last_chunk() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunk_size = config.chunk_size;
        let chunks = [
            vec![2_u8; chunk_size as usize],
            vec![3_u8; chunk_size as usize],
            vec![4_u8; 11],
        ];
        let proof = proof_for_range(
            &signer,
            DataTreeRoot(H256::repeat_byte(7)),
            chunk_size * 4 + 11,
            2,
            5,
            &chunks,
        )?;

        assert_eq!(
            super::verify_ingress_proof_range(&proof, &chunks, 17, chunk_size)?,
            signer.address()
        );
        Ok(())
    }

    #[test]
    fn verify_range_rejects_a_wrong_chunk_count_or_length() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunk_size = config.chunk_size;
        let chunks = [vec![2_u8; chunk_size as usize], vec![3_u8; 11]];
        let proof = proof_for_range(
            &signer,
            DataTreeRoot(H256::repeat_byte(7)),
            chunk_size * 2 + 11,
            1,
            3,
            &chunks,
        )?;

        assert!(super::verify_ingress_proof_range(&proof, &chunks[..1], 17, chunk_size).is_err());
        let wrong_length = [vec![2_u8; chunk_size as usize - 1], vec![3_u8; 11]];
        assert!(super::verify_ingress_proof_range(&proof, &wrong_length, 17, chunk_size).is_err());
        Ok(())
    }

    #[test]
    fn rlp_decode_rejects_the_v1_tag() {
        let inner = IngressProofV2::default();
        let mut inner_encoded = Vec::new();
        inner.encode(&mut inner_encoded);
        let mut encoded = Vec::new();
        crate::encode_rlp_version(inner_encoded, 1, &mut encoded);
        let mut slice = encoded.as_slice();

        assert!(IngressProof::decode(&mut slice).is_err());
    }
}

#[cfg(test)]
mod prop_ingress_tests {
    use super::*;
    use alloy_rlp::Decodable as _;
    use proptest::prelude::*;

    fn arb_ingress_proof_v2() -> impl Strategy<Value = IngressProofV2> {
        (
            proptest::array::uniform32(any::<u8>()),
            any::<u64>(),
            any::<u32>(),
            any::<u32>(),
            proptest::array::uniform32(any::<u8>()),
            any::<u64>(),
            proptest::array::uniform32(any::<u8>()),
        )
            .prop_map(
                |(data_tree_root, data_size, chunk_start, chunk_end, proof, chain_id, anchor)| {
                    IngressProofV2 {
                        signature: IrysSignature::default(),
                        data_tree_root: DataTreeRoot(H256(data_tree_root)),
                        data_size,
                        chunk_start,
                        chunk_end,
                        proof: H256(proof),
                        chain_id,
                        anchor: H256(anchor),
                    }
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_ingress_proof_rlp_roundtrip(
            inner in arb_ingress_proof_v2(),
        ) {
            let original = IngressProof::V2(inner);
            let mut buf = bytes::BytesMut::new();
            original.encode(&mut buf);
            let mut slice = buf.as_ref();
            let decoded = IngressProof::decode(&mut slice).unwrap();
            prop_assert_eq!(&original, &decoded);
            prop_assert!(slice.is_empty(), "trailing bytes after decode");
        }

        #[test]
        fn prop_ingress_proof_rlp_strips_signature(
            data_tree_root in proptest::array::uniform32(any::<u8>()),
            data_size in any::<u64>(),
            chunk_start in any::<u32>(),
            chunk_end in any::<u32>(),
            proof_hash in proptest::array::uniform32(any::<u8>()),
            chain_id in any::<u64>(),
            anchor in proptest::array::uniform32(any::<u8>()),
        ) {
            let non_default_sig = IrysSignature::new(
                crate::Signature::test_signature()
            );
            let with_sig = IngressProof::V2(IngressProofV2 {
                signature: non_default_sig,
                data_tree_root: DataTreeRoot(H256(data_tree_root)),
                data_size,
                chunk_start,
                chunk_end,
                proof: H256(proof_hash),
                chain_id,
                anchor: H256(anchor),
            });
            let without_sig = IngressProof::V2(IngressProofV2 {
                signature: IrysSignature::default(),
                data_tree_root: DataTreeRoot(H256(data_tree_root)),
                data_size,
                chunk_start,
                chunk_end,
                proof: H256(proof_hash),
                chain_id,
                anchor: H256(anchor),
            });

            prop_assert_ne!(with_sig.signature, without_sig.signature,
                "precondition: signatures must differ");

            let mut buf1 = bytes::BytesMut::new();
            let mut buf2 = bytes::BytesMut::new();
            with_sig.encode(&mut buf1);
            without_sig.encode(&mut buf2);

            prop_assert_eq!(buf1.as_ref(), buf2.as_ref(),
                "encoding should be identical regardless of signature");

            let mut slice = buf1.as_ref();
            let decoded = IngressProof::decode(&mut slice).unwrap();
            prop_assert_eq!(decoded.signature, IrysSignature::default());
        }

        #[test]
        fn prop_ingress_proof_compact_roundtrip(
            inner in arb_ingress_proof_v2(),
        ) {
            let original = IngressProof::V2(inner);
            let mut buf = Vec::new();
            let len = original.to_compact(&mut buf);
            let (decoded, remaining) = IngressProof::from_compact(&buf, len);
            prop_assert_eq!(&original, &decoded);
            prop_assert!(remaining.is_empty(), "trailing bytes after compact decode");
        }

        #[test]
        fn prop_ingress_proof_rlp_length_consistency(
            inner in arb_ingress_proof_v2(),
        ) {
            let proof = IngressProof::V2(inner);
            let reported_len = proof.length();
            let mut buf = bytes::BytesMut::new();
            proof.encode(&mut buf);
            prop_assert_eq!(
                reported_len, buf.len(),
                "Encodable::length() disagrees with actual encoded size"
            );
        }

    }
}
