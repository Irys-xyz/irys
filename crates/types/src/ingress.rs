use crate::irys::IrysSigner;
use crate::versioning::impl_integer_tagged;
use crate::{
    DataCommitment, DataRoot, DataTransactionHeader, H256, IngressRoot, IrysAddress, IrysSignature,
    VersionDiscriminant, Versioned, VersioningError, compact_with_discriminant, decode_rlp_version,
    encode_rlp_version, split_discriminant,
};
use alloy_primitives::{ChainId, keccak256};
use bytes::BufMut;
use irys_data_tree::{DataPath, DataTreeBuilder, Geometry, IngressPath, IngressTreeBuilder};
use reth_codecs::Compact;
#[cfg(feature = "db")]
use reth_db::DatabaseError;
#[cfg(feature = "db")]
use reth_db_api::table::{Compress, Decompress};
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};

#[derive(Debug, Clone, PartialEq, Eq, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(u8)]
pub enum IngressProof {
    V2(IngressProofV2) = 2,
}

impl_integer_tagged!(IngressProof, tag = "version", {
    2 => V2(IngressProofV2),
});
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(u8)]
pub enum BlockIngressProof {
    V2(BlockIngressProofV2) = 2,
}

impl_integer_tagged!(BlockIngressProof, tag = "version", { 2 => V2(BlockIngressProofV2), });
// The derived impl stores the variant index. The stored byte must be the version,
// so that a stored block keeps its meaning when a version is added or removed.
impl Compact for BlockIngressProof {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: BufMut + AsMut<[u8]>,
    {
        match self {
            Self::V2(inner) => compact_with_discriminant(self.version(), inner, buf),
        }
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        let (version, rest) = split_discriminant(buf);
        match version {
            2 => {
                let (inner, rest) = BlockIngressProofV2::from_compact(rest, len.saturating_sub(1));
                (Self::V2(inner), rest)
            }
            other => panic!("{:?}", VersioningError::UnsupportedVersion(other)),
        }
    }
}

impl Default for BlockIngressProof {
    fn default() -> Self {
        Self::V2(Default::default())
    }
}

impl Deref for BlockIngressProof {
    type Target = BlockIngressProofV2;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::V2(inner) => inner,
        }
    }
}

impl DerefMut for BlockIngressProof {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::V2(inner) => inner,
        }
    }
}

impl alloy_rlp::Encodable for BlockIngressProof {
    fn encode(&self, out: &mut dyn BufMut) {
        let mut buf = Vec::new();
        match self {
            Self::V2(inner) => inner.encode(&mut buf),
        }
        encode_rlp_version(buf, self.version(), out);
    }
}

impl alloy_rlp::Decodable for BlockIngressProof {
    fn decode(buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
        let (version, inner_buf) = decode_rlp_version(buf)?;
        let inner_buf = &mut &inner_buf[..];

        match version {
            2 => Ok(Self::V2(BlockIngressProofV2::decode(inner_buf)?)),
            _ => Err(alloy_rlp::Error::Custom("Unknown version")),
        }
    }
}

impl VersionDiscriminant for BlockIngressProof {
    fn version(&self) -> u8 {
        match self {
            Self::V2(_) => 2,
        }
    }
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

impl VersionDiscriminant for IngressProof {
    fn version(&self) -> u8 {
        match self {
            Self::V2(_) => 2,
        }
    }
}

#[cfg(test)]
thread_local! {
    static INGRESS_COMMITMENT_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Calls of [`IngressProof::data_commitment`] since the last take.
/// Each test thread has its own count.
#[cfg(test)]
fn take_ingress_commitment_calls() -> u64 {
    INGRESS_COMMITMENT_CALLS.with(|cell| cell.replace(0))
}

impl IngressProof {
    pub fn to_block_proof(&self) -> BlockIngressProof {
        match self {
            Self::V2(proof) => BlockIngressProof::V2(BlockIngressProofV2 {
                signature: proof.signature,
                chunk_start: proof.chunk_start,
                chunk_end: proof.chunk_end,
                ingress_root: proof.ingress_root,
                anchor: proof.anchor,
            }),
        }
    }

    /// Tagged signing digest under trusted `geometry` (spec §12.9).
    ///
    /// `D` is derived here. It is not a field of the proof.
    pub fn signing_digest(&self, geometry: &Geometry) -> [u8; 32] {
        // Name every field, so a new field cannot stay unsigned by accident.
        let Self::V2(IngressProofV2 {
            signature: _,
            tx_id,
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            ingress_root,
            chain_id,
            anchor,
        }) = self;
        irys_data_tree::ingress_proof_signing_digest(
            geometry,
            *chain_id,
            &tx_id.0,
            &(*data_root).into(),
            *data_size,
            *chunk_start,
            *chunk_end,
            &(*ingress_root).into(),
            &anchor.0,
        )
    }

    pub fn recover_signer(&self, geometry: &Geometry) -> eyre::Result<IrysAddress> {
        self.signature.recover_signer(self.signing_digest(geometry))
    }

    pub fn data_commitment(&self, geometry: &Geometry) -> eyre::Result<DataCommitment> {
        #[cfg(test)]
        INGRESS_COMMITMENT_CALLS.with(|cell| cell.set(cell.get().saturating_add(1)));
        geometry.chunk_count(self.data_size)?;
        Ok(crate::data_tree::data_commitment(
            geometry,
            self.data_root,
            self.data_size,
        ))
    }

    pub fn pre_validate_fields(
        &self,
        expected: &DataTransactionHeader,
        geometry: &Geometry,
    ) -> eyre::Result<()> {
        eyre::ensure!(
            self.tx_id == expected.id,
            "Ingress proof transaction ID mismatch"
        );
        eyre::ensure!(
            (self.data_root, self.data_size) == (expected.data_root, expected.data_size),
            "Ingress proof transaction header mismatch"
        );
        eyre::ensure!(
            self.data_commitment(geometry)? == expected.data_commitment(geometry),
            "Ingress proof data commitment mismatch"
        );
        let chunk_count = geometry.chunk_count(self.data_size)?;
        eyre::ensure!(
            self.chunk_start < self.chunk_end && self.chunk_end <= chunk_count,
            "Ingress proof range must be non-empty and within the data chunk count"
        );
        Ok(())
    }

    pub fn pre_validate(
        &self,
        expected: &DataTransactionHeader,
        geometry: &Geometry,
    ) -> eyre::Result<IrysAddress> {
        self.pre_validate_fields(expected, geometry)?;
        self.recover_signer(geometry)
    }

    /// Keccak of the signing digest and the 65 signature bytes.
    ///
    /// A changed signed field or a changed signature changes the id. `geometry`
    /// is the trusted geometry inside the digest.
    pub fn id(&self, geometry: &Geometry) -> H256 {
        let mut bytes = [0_u8; 32 + 65];
        bytes[..32].copy_from_slice(&self.signing_digest(geometry));
        bytes[32..].copy_from_slice(&self.signature.as_bytes());
        H256::from(keccak256(bytes).0)
    }
}

impl BlockIngressProof {
    pub fn to_ingress_proof(&self, tx: &DataTransactionHeader, chain_id: ChainId) -> IngressProof {
        match self {
            Self::V2(proof) => IngressProof::V2(IngressProofV2 {
                signature: proof.signature,
                tx_id: tx.id,
                data_root: tx.data_root,
                data_size: tx.data_size,
                chunk_start: proof.chunk_start,
                chunk_end: proof.chunk_end,
                ingress_root: proof.ingress_root,
                chain_id,
                anchor: proof.anchor,
            }),
        }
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
    pub signature: IrysSignature,
    pub tx_id: H256,
    pub data_root: DataRoot,
    pub data_size: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub ingress_root: IngressRoot,
    pub chain_id: ChainId,
    pub anchor: H256,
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
pub struct BlockIngressProofV2 {
    pub signature: IrysSignature,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub ingress_root: IngressRoot,
    pub anchor: H256,
}

impl Versioned for IngressProofV2 {
    const VERSION: u8 = 2;
}

impl Versioned for BlockIngressProofV2 {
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

#[cfg(any(test, feature = "test-utils"))]
pub fn generate_ingress_proof<C: AsRef<[u8]>>(
    signer: &IrysSigner,
    tx_id: H256,
    data_root: DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    chunks: impl Iterator<Item = eyre::Result<C>>,
    chain_id: u64,
    anchor: H256,
) -> eyre::Result<IngressProof> {
    let geometry = signer.data_tree_geometry;
    let commitment = crate::data_tree::data_commitment(&geometry, data_root, data_size);
    let mut builder = IngressTreeBuilder::new(
        geometry,
        commitment.into(),
        data_size,
        signer.address().0.0,
        chunk_start,
        chunk_end,
    )?;
    for chunk in chunks {
        let chunk = chunk?;
        builder.push_chunk(chunk.as_ref())?;
    }
    generate_ingress_proof_from_root(
        signer,
        tx_id,
        data_root,
        data_size,
        chunk_start,
        chunk_end,
        builder.finish()?.into(),
        chain_id,
        anchor,
    )
}

/// Signs the existing ingress-proof payload for a precomputed ingress root.
/// This is deliberately the same payload and signer path used by full-body
/// generation; only the storage lifecycle that produced `ingress_root` differs.
pub fn generate_ingress_proof_from_root(
    signer: &IrysSigner,
    tx_id: H256,
    data_root: DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    ingress_root: IngressRoot,
    chain_id: u64,
    anchor: H256,
) -> eyre::Result<IngressProof> {
    let mut proof = IngressProof::V2(IngressProofV2 {
        signature: Default::default(),
        tx_id,
        data_root,
        data_size,
        chunk_start,
        chunk_end,
        ingress_root,
        chain_id,
        anchor,
    });

    signer.sign_ingress_proof(&mut proof)?;
    Ok(proof)
}

pub fn verify_ingress_proof_range<C: AsRef<[u8]>>(
    proof: &IngressProof,
    chunks_in_range: &[C],
    chain_id: ChainId,
    geometry: &Geometry,
    signer: IrysAddress,
) -> eyre::Result<IrysAddress> {
    eyre::ensure!(
        chain_id == proof.chain_id,
        "Ingress proof chain ID mismatch"
    );
    let expected_chunk_count: usize = proof
        .chunk_end
        .checked_sub(proof.chunk_start)
        .ok_or_else(|| eyre::eyre!("Ingress proof range end is before its start"))?
        .try_into()?;
    eyre::ensure!(
        expected_chunk_count > 0 && chunks_in_range.len() == expected_chunk_count,
        "Ingress proof chunk count does not match its range"
    );
    let commitment = proof.data_commitment(geometry)?;
    check_ingress_root(proof, chunks_in_range, geometry, signer, commitment)?;
    Ok(signer)
}

/// Build the ingress root from chunk bytes that the caller already accepted.
///
/// `commitment` is the value [`IngressProof::data_commitment`] returned for
/// this proof. This function does not check the chain, the count, or the
/// commitment again.
fn check_ingress_root<C: AsRef<[u8]>>(
    proof: &IngressProof,
    chunks_in_range: &[C],
    geometry: &Geometry,
    signer: IrysAddress,
    commitment: DataCommitment,
) -> eyre::Result<()> {
    let mut builder = IngressTreeBuilder::new(
        *geometry,
        commitment.into(),
        proof.data_size,
        signer.0.0,
        proof.chunk_start,
        proof.chunk_end,
    )?;
    for chunk in chunks_in_range {
        builder.push_chunk(chunk.as_ref())?;
    }
    eyre::ensure!(
        IngressRoot::from(builder.finish()?) == proof.ingress_root,
        "Ingress proof root mismatch"
    );
    Ok(())
}

/// Opens what the signer of `proof` committed for chunk `chunk_index`, with no
/// chunk bytes. Returns the signer and its signer-bound root of that chunk.
///
/// This does not prove that the signer holds the data. The caller checks the
/// signer and the transaction: anyone can sign for any root with a new key.
pub fn verify_ingress_chunk_root(
    proof: &IngressProof,
    chunk_index: u32,
    ingress_path: &IngressPath,
    chain_id: ChainId,
    geometry: &Geometry,
) -> eyre::Result<(IrysAddress, H256)> {
    eyre::ensure!(
        chain_id == proof.chain_id,
        "Ingress proof chain ID mismatch"
    );
    let signer = proof.recover_signer(geometry)?;
    let signer_chunk_root = irys_data_tree::verify_ingress_chunk_root(
        geometry,
        &proof.data_root.into(),
        proof.data_size,
        &proof.ingress_root.into(),
        &signer.0.0,
        proof.chunk_start,
        proof.chunk_end,
        chunk_index,
        ingress_path,
    )?;
    Ok((signer, H256::from(*signer_chunk_root.as_bytes())))
}

/// Checks a signed ingress proof from all bytes of its range, and that these
/// bytes are the named data. Returns the recovered signer.
///
/// The bytes of a partial range cannot give the data root, so a partial range
/// needs `chunk_range_part`, the path that opens the chunk roots of the range.
/// The caller checks the signer and the transaction.
pub fn verify_ingress_proof<C: AsRef<[u8]>>(
    proof: &IngressProof,
    chunks_in_range: &[C],
    chunk_range_part: Option<&DataPath>,
    chain_id: ChainId,
    geometry: &Geometry,
) -> eyre::Result<IrysAddress> {
    eyre::ensure!(
        chain_id == proof.chain_id,
        "Ingress proof chain ID mismatch"
    );
    let signer = proof.recover_signer(geometry)?;
    let commitment = proof.data_commitment(geometry)?;

    let opened_chunk_roots = if let Some(part) = chunk_range_part {
        let chunk_count = proof
            .chunk_end
            .checked_sub(proof.chunk_start)
            .ok_or_else(|| eyre::eyre!("Ingress proof range end is before its start"))?;
        // The part costs a few small hashes, so check it before the range bytes.
        Some(irys_data_tree::verify_chunk_root_range(
            geometry,
            &commitment.into(),
            proof.data_size,
            proof.chunk_start,
            chunk_count,
            part,
        )?)
    } else {
        eyre::ensure!(
            proof.chunk_start == 0 && proof.chunk_end == geometry.chunk_count(proof.data_size)?,
            "A partial ingress proof range needs the chunk-range part of the data"
        );
        None
    };

    // Reject a wrong count before taking a view of every chunk. The part
    // check above still wins when both are wrong.
    let expected_chunk_count: usize = proof
        .chunk_end
        .checked_sub(proof.chunk_start)
        .ok_or_else(|| eyre::eyre!("Ingress proof range end is before its start"))?
        .try_into()?;
    eyre::ensure!(
        expected_chunk_count > 0 && chunks_in_range.len() == expected_chunk_count,
        "Ingress proof chunk count does not match its range"
    );

    // One view of each chunk. A later `as_ref` could return different bytes.
    let chunks: Vec<&[u8]> = chunks_in_range.iter().map(AsRef::as_ref).collect();
    check_ingress_root(proof, &chunks, geometry, signer, commitment)?;

    if let Some(chunk_roots) = opened_chunk_roots {
        for (chunk, chunk_root) in chunks.iter().zip(&chunk_roots) {
            eyre::ensure!(
                irys_data_tree::chunk_root(geometry, chunk)? == *chunk_root,
                "Ingress proof range bytes are not the named data"
            );
        }
    } else {
        let mut builder = DataTreeBuilder::new(*geometry);
        for chunk in &chunks {
            builder.push_chunk(chunk)?;
        }
        eyre::ensure!(
            DataRoot::from(builder.finish()?.data_root()) == proof.data_root,
            "Ingress proof range bytes are not the named data"
        );
    }
    Ok(signer)
}

#[cfg(test)]
mod tests {
    use alloy_rlp::{Decodable as _, Encodable as _};
    use k256::ecdsa::SigningKey;

    use crate::{
        Compact as _, ConsensusConfig, DataRoot, DataTransactionHeader, H256, IngressProofsList,
        IrysAddress, IrysSignature, VersionDiscriminant as _,
        ingress::{BlockIngressProof, IngressProof, IngressProofV2},
        irys::IrysSigner,
    };

    use super::{generate_ingress_proof, generate_ingress_proof_from_root};
    use irys_data_tree::{DataPath, DataTree, VerifyError};

    fn proof_for_range(
        signer: &IrysSigner,
        data_root: DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
        chunks: &[Vec<u8>],
    ) -> eyre::Result<IngressProof> {
        generate_ingress_proof(
            signer,
            H256::repeat_byte(6),
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            chunks.iter().map(|chunk| Ok(chunk.as_slice())),
            17,
            H256::repeat_byte(9),
        )
    }

    #[test]
    fn whole_range_root_is_stable() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunk_size = config.chunk_size;
        let chunks = [
            vec![1_u8; chunk_size as usize],
            vec![2_u8; chunk_size as usize],
            vec![3_u8; 7],
        ];
        let data_size = chunk_size * 2 + 7;
        let data_root = DataRoot(H256::repeat_byte(7));
        let first = proof_for_range(&signer, data_root, data_size, 0, 3, &chunks)?;
        let second = proof_for_range(&signer, data_root, data_size, 0, 3, &chunks)?;

        assert_eq!(first.ingress_root, second.ingress_root);
        Ok(())
    }

    #[test]
    fn transaction_ids_share_a_root_but_not_a_signature_or_proof_id() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let data_root = DataRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let first = proof_for_range(&signer, data_root, config.chunk_size, 0, 1, &chunks)?;
        let second = generate_ingress_proof_from_root(
            &signer,
            H256::repeat_byte(8),
            data_root,
            config.chunk_size,
            0,
            1,
            first.ingress_root,
            17,
            H256::repeat_byte(9),
        )?;

        assert_eq!(first.ingress_root, second.ingress_root);
        assert_ne!(first.signature, second.signature);
        let geometry = &signer.data_tree_geometry;
        assert_ne!(first.id(geometry), second.id(geometry));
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
            DataRoot(H256::repeat_byte(7)),
            chunk_size + 9,
            0,
            2,
            &chunks,
        )?;

        proof.chunk_end = 1;
        assert_ne!(
            proof.recover_signer(&signer.data_tree_geometry)?,
            signer.address()
        );
        Ok(())
    }

    #[test]
    fn id_covers_signed_fields_and_signature() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(
            &signer,
            DataRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            &chunks,
        )?;
        let geometry = &signer.data_tree_geometry;
        let unchanged = proof.clone();
        let mut changed = proof.clone();
        changed.chain_id += 1;

        assert_eq!(proof.id(geometry), unchanged.id(geometry));
        assert_ne!(proof.id(geometry), changed.id(geometry));
        Ok(())
    }

    /// Fixed key for the vector signer. RFC 6979 makes each signature deterministic.
    const VECTOR_SIGNING_KEY: &str =
        "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0";
    const VECTOR_SIGNER_ADDRESS: &str = "64f1a2829e0e698c18e7792d6e74f67d89aa0a32";

    /// 65-byte signature (`as_bytes`) and proof id for `VECTOR_SIGNING_KEY`.
    fn pinned_vector_signature(name: &str) -> (&'static str, &'static str) {
        match name {
            "testing-one-chunk" => (
                "29d40e8c54e8518d825cd6d97f141b83dcac28d4b197100a257f4194559503f14ac4e79e25a2e9f2e00e0a07e73f19f8c174c794dd33ece4cc278029a73043c71b",
                "196bd20f622beff4dab837a45935dad126f05f33e11cbcdf86c64ef3d68c5c23",
            ),
            "mainnet-partial" => (
                "195f02ea58e745471c249a7595c3ef46ac78d6edd83748ad17e0627c99f6575a21cdeac5232c890e21ee99a210cfbb9fddf60fe00f330b1a777109140baa4e501b",
                "5e83583998069deb50169b2732a0f68bf647722e20ab0472a67ea4f27f4c538b",
            ),
            "wide-chain-and-range" => (
                "fba44c13f3adb5be65e16846edba2eb423caa78ffdc03b2854ff6ad8b8b6383a76825cae38b0591f234697fa689eb2a837521de0ad388d3c4c68ee52f76b30d01c",
                "27b000a141d93a0abe8ec2795efe29c06c47a093d43d9f6758bfcca8da8bc0f9",
            ),
            other => panic!("no pinned signature for {other}"),
        }
    }

    /// The vector file comes from the Python reference, not from this code.
    ///
    /// Each case is signed by [`IrysSigner::sign_ingress_proof`] under that
    /// case's geometry. A signer that ignores the geometry still matches a
    /// testing-geometry case.
    #[test]
    fn signing_digest_and_id_match_the_independent_vectors() -> eyre::Result<()> {
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../data-tree/vectors/ingress-proof-signature.json"
        ))?;
        assert_eq!(cases.len(), 3);
        let signing_key = SigningKey::from_slice(hex::decode(VECTOR_SIGNING_KEY)?.as_slice())?;
        let expected_address =
            IrysAddress::from_slice(hex::decode(VECTOR_SIGNER_ADDRESS)?.as_slice());
        for case in &cases {
            let name = case["name"].as_str().expect("vector name");
            let number = |key: &str| case[key].as_u64().expect("vector number");
            let hash = |key: &str| {
                let bytes = hex::decode(case[key].as_str().expect("vector hex")).expect("hex");
                H256::from_slice(&bytes)
            };
            let geometry = irys_data_tree::Geometry::new(
                number("chunk_size"),
                u32::try_from(number("segments_per_chunk"))?,
            )?;
            let digest = hash("digest_hex");
            let mut proof = IngressProof::V2(IngressProofV2 {
                signature: IrysSignature::default(),
                tx_id: hash("tx_id_hex"),
                data_root: DataRoot(hash("data_root_hex")),
                data_size: number("data_size"),
                chunk_start: u32::try_from(number("chunk_start"))?,
                chunk_end: u32::try_from(number("chunk_end"))?,
                ingress_root: crate::IngressRoot(hash("ingress_root_hex")),
                chain_id: number("chain_id"),
                anchor: hash("anchor_hex"),
            });
            let signer = IrysSigner {
                signer: signing_key.clone(),
                chain_id: number("chain_id"),
                data_tree_geometry: geometry,
            };
            assert_eq!(signer.address(), expected_address);
            signer.sign_ingress_proof(&mut proof)?;

            assert_eq!(proof.signing_digest(&geometry), digest.0, "{name}");
            assert_eq!(proof.recover_signer(&geometry)?, expected_address, "{name}");
            let (signature_hex, id_hex) = pinned_vector_signature(name);
            assert_eq!(
                hex::encode(proof.signature.as_bytes()),
                signature_hex,
                "{name}"
            );
            assert_eq!(hex::encode(proof.id(&geometry).0), id_hex, "{name}");
        }
        Ok(())
    }

    #[test]
    fn wrong_geometry_rejects_the_signature() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(
            &signer,
            DataRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            &chunks,
        )?;

        let wrong = irys_data_tree::Geometry::MAINNET;
        assert_ne!(proof.recover_signer(&wrong)?, signer.address());
        assert_ne!(proof.id(&wrong), proof.id(&signer.data_tree_geometry));
        Ok(())
    }

    #[test]
    fn a_proof_signed_the_old_way_is_rejected() -> eyre::Result<()> {
        #[derive(alloy_rlp::RlpEncodable)]
        struct OldIngressSigningPayload {
            tx_id: H256,
            data_root: DataRoot,
            data_size: u64,
            chunk_start: u32,
            chunk_end: u32,
            ingress_root: crate::IngressRoot,
            chain_id: u64,
            anchor: H256,
        }

        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let mut proof = proof_for_range(
            &signer,
            DataRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            &chunks,
        )?;
        let IngressProof::V2(inner) = &proof;
        let mut payload = Vec::new();
        OldIngressSigningPayload {
            tx_id: inner.tx_id,
            data_root: inner.data_root,
            data_size: inner.data_size,
            chunk_start: inner.chunk_start,
            chunk_end: inner.chunk_end,
            ingress_root: inner.ingress_root,
            chain_id: inner.chain_id,
            anchor: inner.anchor,
        }
        .encode(&mut payload);
        let mut wrapped = Vec::new();
        crate::encode_rlp_version(payload, 2, &mut wrapped);
        let prehash = alloy_primitives::keccak256(&wrapped).0;
        let signature: crate::Signature = signer.signer.sign_prehash_recoverable(&prehash)?.into();
        proof.signature = IrysSignature::new(signature);

        assert_ne!(
            proof.recover_signer(&signer.data_tree_geometry)?,
            signer.address()
        );
        Ok(())
    }

    /// The high-s form `(r, n - s, !v)` must not recover. Its id is different.
    #[test]
    fn high_s_ingress_proof_is_rejected() -> eyre::Result<()> {
        use alloy_primitives::U256;

        const SECP256K1N: U256 = alloy_primitives::uint!(
            0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
        );

        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let geometry = signer.data_tree_geometry;
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(
            &signer,
            DataRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            &chunks,
        )?;
        assert_eq!(proof.recover_signer(&geometry)?, signer.address());

        let low_s = proof.signature.reth_signature();
        let high_s = crate::Signature::new(low_s.r(), SECP256K1N - low_s.s(), !low_s.v());
        let mut twin = proof.clone();
        twin.signature = IrysSignature::new(high_s);

        assert!(twin.recover_signer(&geometry).is_err());
        assert_ne!(twin.id(&geometry), proof.id(&geometry));
        Ok(())
    }

    #[test]
    fn each_signed_field_breaks_the_signature() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let geometry = signer.data_tree_geometry;
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(
            &signer,
            DataRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            &chunks,
        )?;
        for field in 0..8 {
            let mut changed = proof.clone();
            match field {
                0 => changed.tx_id.0[0] ^= 1,
                1 => changed.data_root.0.0[0] ^= 1,
                2 => changed.data_size += 1,
                3 => changed.chunk_start += 1,
                4 => changed.chunk_end += 1,
                5 => changed.ingress_root.0.0[0] ^= 1,
                6 => changed.chain_id += 1,
                7 => changed.anchor.0[0] ^= 1,
                _ => unreachable!("field index is 0..8"),
            }
            assert_ne!(
                changed.recover_signer(&geometry)?,
                signer.address(),
                "field {field}"
            );
            assert_ne!(changed.id(&geometry), proof.id(&geometry), "field {field}");
        }
        Ok(())
    }

    #[test]
    fn a_proof_signed_for_another_chain_recovers_and_is_rejected() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let foreign = generate_ingress_proof(
            &signer,
            H256::repeat_byte(6),
            DataRoot(H256::repeat_byte(7)),
            config.chunk_size,
            0,
            1,
            chunks.iter().map(|chunk| Ok(chunk.as_slice())),
            18,
            H256::repeat_byte(9),
        )?;

        assert_eq!(
            foreign.recover_signer(&signer.data_tree_geometry)?,
            signer.address()
        );
        let error =
            super::verify_ingress_proof(&foreign, &chunks, None, 17, &signer.data_tree_geometry)
                .expect_err("the node chain id is not the proof chain id");
        assert!(
            error
                .to_string()
                .contains("Ingress proof chain ID mismatch")
        );
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_another_commitment() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let data_root = DataRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let proof = proof_for_range(&signer, data_root, config.chunk_size, 0, 1, &chunks)?;
        let mut expected = DataTransactionHeader::default();
        expected.id = proof.tx_id;
        expected.data_root = DataRoot(H256::repeat_byte(8));
        expected.data_size = config.chunk_size;

        assert!(proof.pre_validate(&expected, &geometry).is_err());
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_a_range_past_chunk_count() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let data_root = DataRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let mut proof = proof_for_range(&signer, data_root, config.chunk_size, 0, 1, &chunks)?;
        proof.chunk_end = geometry.chunk_count(proof.data_size)? + 1;
        let mut expected = DataTransactionHeader::default();
        expected.id = proof.tx_id;
        expected.data_root = proof.data_root;
        expected.data_size = proof.data_size;

        assert!(proof.pre_validate(&expected, &geometry).is_err());
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_an_empty_range() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let data_root = DataRoot(H256::repeat_byte(7));
        let chunks = [vec![1_u8; config.chunk_size as usize]];
        let mut proof = proof_for_range(&signer, data_root, config.chunk_size, 0, 1, &chunks)?;
        proof.chunk_end = proof.chunk_start;
        let mut expected = DataTransactionHeader::default();
        expected.id = proof.tx_id;
        expected.data_root = proof.data_root;
        expected.data_size = proof.data_size;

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
            DataRoot(H256::repeat_byte(7)),
            chunk_size * 4 + 11,
            2,
            5,
            &chunks,
        )?;

        assert_eq!(
            super::verify_ingress_proof_range(
                &proof,
                &chunks,
                17,
                &config.data_tree_geometry()?,
                signer.address(),
            )?,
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
            DataRoot(H256::repeat_byte(7)),
            chunk_size * 2 + 11,
            1,
            3,
            &chunks,
        )?;

        let geometry = config.data_tree_geometry()?;
        assert!(
            super::verify_ingress_proof_range(
                &proof,
                &chunks[..1],
                17,
                &geometry,
                signer.address(),
            )
            .is_err()
        );
        let wrong_length = [vec![2_u8; chunk_size as usize - 1], vec![3_u8; 11]];
        assert!(
            super::verify_ingress_proof_range(
                &proof,
                &wrong_length,
                17,
                &geometry,
                signer.address(),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn verify_range_rejects_copied_and_changed_ingress_roots() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let other_signer = IrysSigner::random_signer(&config);
        let chunks = [vec![2_u8; config.chunk_size as usize], vec![3_u8; 11]];
        let data_root = DataRoot(H256::repeat_byte(7));
        let data_size = config.chunk_size + 11;
        let proof = proof_for_range(&signer, data_root, data_size, 0, 2, &chunks)?;
        let other_proof = proof_for_range(&other_signer, data_root, data_size, 0, 2, &chunks)?;
        let geometry = config.data_tree_geometry()?;
        let chain_id = proof.chain_id;

        let mut copied_root = proof.clone();
        copied_root.ingress_root = other_proof.ingress_root;
        copied_root.signature = Default::default();
        signer.sign_ingress_proof(&mut copied_root)?;
        let copied_error = super::verify_ingress_proof_range(
            &copied_root,
            &chunks,
            chain_id,
            &geometry,
            signer.address(),
        )
        .unwrap_err();
        assert_eq!(copied_error.to_string(), "Ingress proof root mismatch");

        let mut changed_root = proof;
        changed_root.ingress_root = crate::IngressRoot(H256::repeat_byte(0xa5));
        changed_root.signature = Default::default();
        signer.sign_ingress_proof(&mut changed_root)?;
        let changed_error = super::verify_ingress_proof_range(
            &changed_root,
            &chunks,
            chain_id,
            &geometry,
            signer.address(),
        )
        .unwrap_err();
        assert_eq!(changed_error.to_string(), "Ingress proof root mismatch");
        Ok(())
    }

    /// Two full chunks, then a short one, with their tree.
    fn uploaded_chunks(config: &ConsensusConfig) -> eyre::Result<(Vec<Vec<u8>>, DataTree)> {
        let geometry = config.data_tree_geometry()?;
        let data: Vec<u8> = (0..geometry.chunk_size() * 2 + 11)
            .map(|byte| (byte % 251) as u8)
            .collect();
        let chunks = data
            .chunks(config.chunk_size as usize)
            .map(<[u8]>::to_vec)
            .collect();
        Ok((chunks, DataTree::from_bytes(geometry, &data)?))
    }

    #[test]
    fn standalone_check_accepts_full_and_partial_ranges() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let (chunks, tree) = uploaded_chunks(&config)?;
        let data_root = tree.data_root().into();

        let full = proof_for_range(&signer, data_root, tree.data_size(), 0, 3, &chunks)?;
        assert_eq!(
            super::verify_ingress_proof(&full, &chunks, None, 17, &geometry)?,
            signer.address()
        );

        for (start, end) in [(0_u32, 3_u32), (0, 1), (1, 2), (1, 3), (2, 3)] {
            let range = &chunks[start as usize..end as usize];
            let proof = proof_for_range(&signer, data_root, tree.data_size(), start, end, range)?;
            let part = tree.chunk_root_range_proof(start, end - start)?;
            assert_eq!(
                super::verify_ingress_proof(&proof, range, Some(&part), 17, &geometry)?,
                signer.address(),
                "range {start}..{end}"
            );
        }
        Ok(())
    }

    /// Returns `first` on the first call and `second` on every later call.
    struct AlternatingBytes {
        first: Vec<u8>,
        second: Vec<u8>,
        calls: std::cell::Cell<usize>,
    }

    impl AsRef<[u8]> for AlternatingBytes {
        fn as_ref(&self) -> &[u8] {
            let call = self.calls.get();
            self.calls.set(call + 1);
            if call == 0 { &self.first } else { &self.second }
        }
    }

    #[test]
    fn one_read_of_each_chunk_fixes_the_ingress_proof() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let (chunks, tree) = uploaded_chunks(&config)?;
        let data_root = tree.data_root().into();
        let full = proof_for_range(&signer, data_root, tree.data_size(), 0, 3, &chunks)?;
        let adapters: Vec<AlternatingBytes> = chunks
            .iter()
            .map(|chunk| {
                let mut second = chunk.clone();
                second[0] ^= 1;
                AlternatingBytes {
                    first: chunk.clone(),
                    second,
                    calls: std::cell::Cell::new(0),
                }
            })
            .collect();
        assert_eq!(
            super::verify_ingress_proof(&full, &adapters, None, 17, &geometry)?,
            signer.address()
        );
        assert!(
            adapters.iter().all(|adapter| adapter.calls.get() == 1),
            "one read of each chunk"
        );
        for adapter in &adapters {
            adapter.calls.set(0);
        }
        let part = tree.chunk_root_range_proof(0, 3)?;
        assert_eq!(
            super::verify_ingress_proof(&full, &adapters, Some(&part), 17, &geometry)?,
            signer.address()
        );
        assert!(
            adapters.iter().all(|adapter| adapter.calls.get() == 1),
            "one read of each chunk when the part is present"
        );

        for adapter in &adapters {
            adapter.calls.set(0);
        }
        let error = super::verify_ingress_proof(&full, &adapters[..2], None, 17, &geometry)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "Ingress proof chunk count does not match its range");
        assert!(
            adapters.iter().all(|adapter| adapter.calls.get() == 0),
            "a wrong count reads no chunk"
        );
        Ok(())
    }

    #[test]
    fn verify_ingress_proof_hashes_the_commitment_once() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let (chunks, tree) = uploaded_chunks(&config)?;
        let data_root = tree.data_root().into();
        let full = proof_for_range(&signer, data_root, tree.data_size(), 0, 3, &chunks)?;

        let _ = super::take_ingress_commitment_calls();
        super::verify_ingress_proof(&full, &chunks, None, 17, &geometry)?;
        assert_eq!(super::take_ingress_commitment_calls(), 1);

        let range = &chunks[1..];
        let proof = proof_for_range(&signer, data_root, tree.data_size(), 1, 3, range)?;
        let part = tree.chunk_root_range_proof(1, 2)?;
        let _ = super::take_ingress_commitment_calls();
        super::verify_ingress_proof(&proof, range, Some(&part), 17, &geometry)?;
        assert_eq!(super::take_ingress_commitment_calls(), 1);

        let _ = super::take_ingress_commitment_calls();
        super::verify_ingress_proof_range(&full, &chunks, 17, &geometry, signer.address())?;
        assert_eq!(super::take_ingress_commitment_calls(), 1);
        Ok(())
    }

    #[test]
    fn standalone_check_rejects_every_wrong_input() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let (chunks, tree) = uploaded_chunks(&config)?;
        let data_root = tree.data_root().into();
        let range = &chunks[1..];
        let proof = proof_for_range(&signer, data_root, tree.data_size(), 1, 3, range)?;
        let part = tree.chunk_root_range_proof(1, 2)?;
        let error = |proof: &IngressProof, chunks: &[Vec<u8>], part: Option<&DataPath>, chain| {
            super::verify_ingress_proof(proof, chunks, part, chain, &geometry)
                .unwrap_err()
                .to_string()
        };

        assert_eq!(
            error(&proof, range, Some(&part), 18),
            "Ingress proof chain ID mismatch"
        );
        assert_eq!(
            error(&proof, range, None, 17),
            "A partial ingress proof range needs the chunk-range part of the data"
        );
        // Wrong range bytes would fail too. The part error must come first.
        let wrong_part = tree.chunk_root_range_proof(0, 2)?;
        assert_eq!(
            error(&proof, &[], Some(&wrong_part), 17),
            VerifyError::ChunkIndexMismatch {
                expected: 1,
                actual: 0
            }
            .to_string()
        );
        let mut changed_bytes = range.to_vec();
        changed_bytes[0][0] ^= 1;
        assert_eq!(
            error(&proof, &changed_bytes, Some(&part), 17),
            "Ingress proof root mismatch"
        );

        // A valid signature over bytes that are not the named data.
        let other = [vec![9_u8; chunks[1].len()], vec![9_u8; chunks[2].len()]];
        let other_proof = proof_for_range(&signer, data_root, tree.data_size(), 1, 3, &other)?;
        assert_eq!(
            error(&other_proof, &other, Some(&part), 17),
            "Ingress proof range bytes are not the named data"
        );
        let other_full = [chunks[0].clone(), other[0].clone(), other[1].clone()];
        let other_proof = proof_for_range(&signer, data_root, tree.data_size(), 0, 3, &other_full)?;
        assert_eq!(
            error(&other_proof, &other_full, None, 17),
            "Ingress proof range bytes are not the named data"
        );

        // A different signer over the same fields. The root was bound to the first signer.
        let full = proof_for_range(&signer, data_root, tree.data_size(), 0, 3, &chunks)?;
        let full_part = tree.chunk_root_range_proof(0, 3)?;
        let mut signed_by_another = full.clone();
        signed_by_another.signature = Default::default();
        IrysSigner::random_signer(&config).sign_ingress_proof(&mut signed_by_another)?;
        assert_eq!(
            error(&signed_by_another, &chunks, Some(&full_part), 17),
            "Ingress proof root mismatch"
        );

        // The middle chunk root of the part, not its index prefix.
        let mut middle = full_part.into_bytes();
        let middle_root = irys_data_tree::CHUNK_ROOT_ITEM_SIZE + 4;
        middle[middle_root] ^= 1;
        let middle = DataPath::from_untrusted_bytes(middle);
        let middle_error = error(&full, &chunks, Some(&middle), 17);
        assert_ne!(
            middle_error, "Ingress proof range bytes are not the named data",
            "the part must fail before the chunk bytes"
        );
        assert!(
            middle_error.contains("Chunk root mismatch")
                || middle_error.contains("Commitment mismatch")
                || middle_error.contains("commitment"),
            "{middle_error}"
        );
        Ok(())
    }

    #[test]
    fn ingress_chunk_root_opens_from_the_signed_proof() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let (chunks, tree) = uploaded_chunks(&config)?;
        let data_root = tree.data_root().into();
        let range = &chunks[1..];
        let proof = proof_for_range(&signer, data_root, tree.data_size(), 1, 3, range)?;
        let roots: Vec<_> = range
            .iter()
            .map(|chunk| {
                irys_data_tree::signer_chunk_root(&geometry, &signer.address().0.0, chunk)
                    .expect("uploaded chunk fits one chunk")
            })
            .collect();
        let path = irys_data_tree::ingress_path_from_chunk_roots(1, &roots, 2)?;

        assert_eq!(
            super::verify_ingress_chunk_root(&proof, 2, &path, 17, &geometry)?,
            (signer.address(), H256::from(*roots[1].as_bytes()))
        );
        // Another index, a chunk outside the range, and another chain.
        assert!(super::verify_ingress_chunk_root(&proof, 1, &path, 17, &geometry).is_err());
        assert!(super::verify_ingress_chunk_root(&proof, 0, &path, 17, &geometry).is_err());
        assert!(super::verify_ingress_chunk_root(&proof, 2, &path, 18, &geometry).is_err());

        // The root is bound to the signer and to the range.
        let mut signed_by_another = proof.clone();
        signed_by_another.signature = Default::default();
        IrysSigner::random_signer(&config).sign_ingress_proof(&mut signed_by_another)?;
        assert!(
            super::verify_ingress_chunk_root(&signed_by_another, 2, &path, 17, &geometry).is_err()
        );
        // Same chunk size, another segment count. The path length stays.
        let other_geometry = irys_data_tree::Geometry::new(32, 2).expect("valid geometry");
        assert!(super::verify_ingress_chunk_root(&proof, 2, &path, 17, &other_geometry).is_err());
        let mut another_range = proof;
        another_range.chunk_start = 0;
        another_range.signature = Default::default();
        signer.sign_ingress_proof(&mut another_range)?;
        let path_in_another_range =
            irys_data_tree::ingress_path_from_chunk_roots(0, &[roots[0], roots[0], roots[1]], 2)?;
        assert!(
            super::verify_ingress_chunk_root(
                &another_range,
                2,
                &path_in_another_range,
                17,
                &geometry
            )
            .is_err()
        );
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

    #[test]
    fn block_ingress_proof_round_trips_and_rejects_an_unknown_version() {
        let proof = IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::new(crate::Signature::test_signature()),
            tx_id: H256::repeat_byte(1),
            data_root: DataRoot(H256::repeat_byte(2)),
            data_size: 17,
            chunk_start: 3,
            chunk_end: 7,
            ingress_root: crate::IngressRoot(H256::repeat_byte(4)),
            chain_id: 5,
            anchor: H256::repeat_byte(6),
        })
        .to_block_proof();

        let mut encoded = Vec::new();
        proof.encode(&mut encoded);
        let decoded = BlockIngressProof::decode(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded, proof);

        let mut compact = Vec::new();
        let len = proof.to_compact(&mut compact);
        assert_eq!(compact[0], proof.version());
        let (decoded, remaining) = BlockIngressProof::from_compact(&compact, len);
        assert_eq!(decoded, proof);
        assert!(remaining.is_empty());

        let json = serde_json::to_string(&proof).unwrap();
        assert_eq!(
            serde_json::from_str::<BlockIngressProof>(&json).unwrap(),
            proof
        );

        let mut inner = Vec::new();
        let BlockIngressProof::V2(inner_proof) = &proof;
        inner_proof.encode(&mut inner);
        let mut unknown = Vec::new();
        crate::encode_rlp_version(inner, 1, &mut unknown);
        assert!(BlockIngressProof::decode(&mut unknown.as_slice()).is_err());

        let unknown = json.replace(r#""version":2"#, r#""version":1"#);
        assert_ne!(unknown, json);
        assert!(serde_json::from_str::<BlockIngressProof>(&unknown).is_err());
    }

    #[test]
    #[should_panic(expected = "UnsupportedVersion(1)")]
    fn compact_block_ingress_proof_with_an_unknown_version_panics() {
        let proof = BlockIngressProof::default();
        let mut compact = Vec::new();
        let len = proof.to_compact(&mut compact);
        compact[0] = 1;
        BlockIngressProof::from_compact(&compact, len);
    }

    #[test]
    fn nested_block_ingress_proof_list_round_trips() {
        let first = IngressProof::default().to_block_proof();
        let mut second = first.clone();
        second.chunk_start = 1;
        second.chunk_end = 2;
        let list = IngressProofsList(vec![vec![first], vec![second]]);

        let mut encoded = Vec::new();
        list.encode(&mut encoded);
        assert_eq!(
            IngressProofsList::decode(&mut encoded.as_slice()).unwrap(),
            list
        );

        let mut compact = Vec::new();
        let len = list.to_compact(&mut compact);
        let (decoded, remaining) = IngressProofsList::from_compact(&compact, len);
        assert_eq!(decoded, list);
        assert!(remaining.is_empty());

        let json = serde_json::to_string(&list).unwrap();
        assert_eq!(
            serde_json::from_str::<IngressProofsList>(&json).unwrap(),
            list
        );
    }

    #[test]
    fn block_conversion_preserves_identity_and_signer() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let mut tx = DataTransactionHeader::default();
        tx.id = H256::repeat_byte(11);
        tx.data_root = DataRoot(H256::repeat_byte(12));
        tx.data_size = consensus.chunk_size;
        let proof = generate_ingress_proof_from_root(
            &signer,
            tx.id,
            tx.data_root,
            tx.data_size,
            0,
            1,
            crate::IngressRoot(H256::repeat_byte(13)),
            consensus.chain_id,
            H256::repeat_byte(14),
        )
        .unwrap();

        let geometry = &signer.data_tree_geometry;
        let reconstructed = proof
            .to_block_proof()
            .to_ingress_proof(&tx, consensus.chain_id);
        assert_eq!(reconstructed, proof);
        assert_eq!(reconstructed.id(geometry), proof.id(geometry));
        assert_eq!(
            reconstructed.recover_signer(geometry).unwrap(),
            signer.address()
        );
        assert_eq!(
            reconstructed.recover_signer(geometry).unwrap(),
            proof.recover_signer(geometry).unwrap()
        );
    }

    #[rstest::rstest]
    #[case::tx_id(|tx: &mut DataTransactionHeader, _: &mut u64| tx.id = H256::repeat_byte(21))]
    #[case::data_root(|tx: &mut DataTransactionHeader, _: &mut u64| tx.data_root = DataRoot(H256::repeat_byte(22)))]
    #[case::data_size(|tx: &mut DataTransactionHeader, _: &mut u64| tx.data_size += 1)]
    #[case::chain_id(|_: &mut DataTransactionHeader, chain_id: &mut u64| *chain_id += 1)]
    fn each_omitted_field_is_bound_by_the_signature(
        #[case] change: fn(&mut DataTransactionHeader, &mut u64),
    ) {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let mut tx = DataTransactionHeader::default();
        tx.data_size = consensus.chunk_size;
        let mut chain_id = consensus.chain_id;
        let proof = generate_ingress_proof_from_root(
            &signer,
            tx.id,
            tx.data_root,
            tx.data_size,
            0,
            1,
            crate::IngressRoot(H256::repeat_byte(13)),
            chain_id,
            H256::repeat_byte(14),
        )
        .unwrap();

        change(&mut tx, &mut chain_id);
        let geometry = &signer.data_tree_geometry;
        let rebuilt = proof.to_block_proof().to_ingress_proof(&tx, chain_id);
        assert_ne!(rebuilt.id(geometry), proof.id(geometry));
        assert!(
            rebuilt
                .recover_signer(geometry)
                .map_or(true, |address| address != signer.address())
        );
    }

    #[test]
    fn block_rlp_contains_exactly_the_five_carried_fields_and_version() {
        let proof = IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::new(crate::Signature::test_signature()),
            tx_id: H256::repeat_byte(0xa1),
            data_root: DataRoot(H256::repeat_byte(0xa2)),
            data_size: u64::MAX,
            chunk_start: 128,
            chunk_end: u32::MAX,
            ingress_root: crate::IngressRoot(H256::repeat_byte(0xa3)),
            chain_id: u64::MAX,
            anchor: H256::repeat_byte(0xa4),
        })
        .to_block_proof();
        let carried_payload_length = proof.signature.length()
            + proof.chunk_start.length()
            + proof.chunk_end.length()
            + proof.ingress_root.length()
            + proof.anchor.length()
            + proof.version().length();
        let expected_length = alloy_rlp::Header {
            list: true,
            payload_length: carried_payload_length,
        }
        .length_with_payload();

        let mut encoded = Vec::new();
        proof.encode(&mut encoded);
        assert_eq!(encoded.len(), expected_length);
        assert_eq!(proof.length(), expected_length);
    }
}

#[cfg(test)]
mod prop_ingress_tests {
    use super::*;
    use alloy_rlp::{Decodable as _, Encodable as _};
    use proptest::prelude::*;

    fn arb_ingress_proof_v2() -> impl Strategy<Value = IngressProofV2> {
        (
            proptest::array::uniform32(any::<u8>()),
            proptest::array::uniform32(any::<u8>()),
            any::<u64>(),
            any::<u32>(),
            any::<u32>(),
            proptest::array::uniform32(any::<u8>()),
            any::<u64>(),
            proptest::array::uniform32(any::<u8>()),
        )
            .prop_map(
                |(
                    tx_id,
                    data_root,
                    data_size,
                    chunk_start,
                    chunk_end,
                    ingress_root,
                    chain_id,
                    anchor,
                )| {
                    IngressProofV2 {
                        signature: IrysSignature::default(),
                        tx_id: H256(tx_id),
                        data_root: DataRoot(H256(data_root)),
                        data_size,
                        chunk_start,
                        chunk_end,
                        ingress_root: IngressRoot(H256(ingress_root)),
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
        fn prop_ingress_proof_rlp_includes_signature_but_signing_hash_does_not(
            tx_id in proptest::array::uniform32(any::<u8>()),
            data_root in proptest::array::uniform32(any::<u8>()),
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
                tx_id: H256(tx_id),
                data_root: DataRoot(H256(data_root)),
                data_size,
                chunk_start,
                chunk_end,
                ingress_root: IngressRoot(H256(proof_hash)),
                chain_id,
                anchor: H256(anchor),
            });
            let without_sig = IngressProof::V2(IngressProofV2 {
                signature: IrysSignature::default(),
                tx_id: H256(tx_id),
                data_root: DataRoot(H256(data_root)),
                data_size,
                chunk_start,
                chunk_end,
                ingress_root: IngressRoot(H256(proof_hash)),
                chain_id,
                anchor: H256(anchor),
            });

            prop_assert_ne!(with_sig.signature, without_sig.signature,
                "precondition: signatures must differ");

            let geometry = irys_data_tree::Geometry::TESTING;
            prop_assert_eq!(with_sig.signing_digest(&geometry), without_sig.signing_digest(&geometry));
            prop_assert_ne!(with_sig.id(&geometry), without_sig.id(&geometry),
                "proof identity includes the signature bytes");

            let mut buf1 = bytes::BytesMut::new();
            let mut buf2 = bytes::BytesMut::new();
            with_sig.encode(&mut buf1);
            without_sig.encode(&mut buf2);

            prop_assert_ne!(buf1.as_ref(), buf2.as_ref(),
                "wire encoding must include the proof signature");

            let mut slice = buf1.as_ref();
            let decoded = IngressProof::decode(&mut slice).unwrap();
            prop_assert_eq!(decoded.signature, non_default_sig);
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
