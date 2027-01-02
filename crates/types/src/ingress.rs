use crate::irys::IrysSigner;
use crate::versioning::impl_integer_tagged;
use crate::{
    DataCommitment, DataRoot, DataTransactionHeader, H256, IngressRoot, IrysAddress, IrysSignature,
    VersionDiscriminant, Versioned, VersioningError, compact_with_discriminant, decode_rlp_version,
    encode_rlp_version, split_discriminant, string_u64,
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

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(u8)]
pub enum IngressProof {
    V2(IngressProofV2) = 2,
}

impl_integer_tagged!(IngressProof, tag = "version", {
    2 => V2(IngressProofV2),
});
// The derived impl stores the variant index. The stored byte must be the version,
// so that a stored proof keeps its meaning when a version is added or removed.
impl Compact for IngressProof {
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
                let (inner, rest) = IngressProofV2::from_compact(rest, len.saturating_sub(1));
                (Self::V2(inner), rest)
            }
            other => panic!("{:?}", VersioningError::UnsupportedVersion(other)),
        }
    }
}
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

macro_rules! impl_v2_wrapper {
    ($outer:ident, $inner:ident) => {
        impl Default for $outer {
            fn default() -> Self {
                Self::V2(Default::default())
            }
        }

        impl Deref for $outer {
            type Target = $inner;
            fn deref(&self) -> &Self::Target {
                match self {
                    Self::V2(inner) => inner,
                }
            }
        }

        impl DerefMut for $outer {
            fn deref_mut(&mut self) -> &mut Self::Target {
                match self {
                    Self::V2(inner) => inner,
                }
            }
        }

        impl alloy_rlp::Encodable for $outer {
            fn encode(&self, out: &mut dyn BufMut) {
                let mut buf = Vec::new();
                match self {
                    Self::V2(inner) => inner.encode(&mut buf),
                }
                encode_rlp_version(buf, self.version(), out);
            }
        }

        impl alloy_rlp::Decodable for $outer {
            fn decode(buf: &mut &[u8]) -> Result<Self, alloy_rlp::Error> {
                let (version, inner_buf) = decode_rlp_version(buf)?;
                match version {
                    2 => Ok(Self::V2($inner::decode(&mut &inner_buf[..])?)),
                    _ => Err(alloy_rlp::Error::Custom("Unknown version")),
                }
            }
        }

        impl VersionDiscriminant for $outer {
            fn version(&self) -> u8 {
                match self {
                    Self::V2(_) => 2,
                }
            }
        }
    };
}

impl_v2_wrapper!(BlockIngressProof, BlockIngressProofV2);
impl_v2_wrapper!(IngressProof, IngressProofV2);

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
    #[serde(with = "string_u64")]
    pub data_size: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub ingress_root: IngressRoot,
    #[serde(with = "string_u64")]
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

impl IngressProofV2 {
    /// Checked, panic-free decoder for `#[derive(Compact)]`'s exact wire format.
    ///
    /// Rejects truncated buffers, non-zero reserved flag bits, oversized or
    /// non-minimal integer lengths, non-canonical signature parity (`> 1`),
    /// and trailing bytes.
    pub fn decode_compact_checked(buf: &[u8]) -> Result<Self, &'static str> {
        fn take<'a>(rest: &mut &'a [u8], len: usize) -> Result<&'a [u8], &'static str> {
            let (head, tail) = rest.split_at_checked(len).ok_or("truncated")?;
            *rest = tail;
            Ok(head)
        }

        fn read_be_bytes<const N: usize>(
            rest: &mut &[u8],
            len: usize,
        ) -> Result<[u8; N], &'static str> {
            if len > N {
                return Err("integer length");
            }
            let bytes = take(rest, len)?;
            if bytes.first() == Some(&0) {
                return Err("non-minimal integer");
            }
            let mut padded = [0_u8; N];
            padded[N - len..].copy_from_slice(bytes);
            Ok(padded)
        }

        let mut rest = buf;
        let flag_bytes = take(&mut rest, 2)?;
        let flags = u16::from_le_bytes([flag_bytes[0], flag_bytes[1]]);
        let data_size_len = usize::from(flags & 0x0F);
        let chunk_start_len = usize::from((flags >> 4) & 0x07);
        let chunk_end_len = usize::from((flags >> 7) & 0x07);
        let chain_id_len = usize::from((flags >> 10) & 0x0F);
        if (flags >> 14) != 0 {
            return Err("reserved flag bits");
        }

        let sig_bytes = take(&mut rest, 65)?;
        let parity = sig_bytes[64];
        if parity > 1 {
            return Err("signature parity");
        }
        let r = alloy_primitives::ruint::aliases::U256::from_le_slice(&sig_bytes[0..32]);
        let s = alloy_primitives::ruint::aliases::U256::from_le_slice(&sig_bytes[32..64]);
        let signature = IrysSignature::new(crate::Signature::new(r, s, parity == 1));

        let tx_id = H256::from_slice(take(&mut rest, 32)?);
        let data_root = DataRoot(H256::from_slice(take(&mut rest, 32)?));
        let data_size = u64::from_be_bytes(read_be_bytes(&mut rest, data_size_len)?);
        let chunk_start = u32::from_be_bytes(read_be_bytes(&mut rest, chunk_start_len)?);
        let chunk_end = u32::from_be_bytes(read_be_bytes(&mut rest, chunk_end_len)?);
        let ingress_root = IngressRoot(H256::from_slice(take(&mut rest, 32)?));
        let chain_id = u64::from_be_bytes(read_be_bytes(&mut rest, chain_id_len)?);
        let anchor = H256::from_slice(take(&mut rest, 32)?);
        if !rest.is_empty() {
            return Err("trailing bytes");
        }

        Ok(Self {
            signature,
            tx_id,
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            ingress_root,
            chain_id,
            anchor,
        })
    }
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
        Self::decode_compact_checked(value).map_err(|_| DatabaseError::Decode)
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

fn check_range_chunk_count<C>(proof: &IngressProof, chunks_in_range: &[C]) -> eyre::Result<()> {
    let expected: usize = proof
        .chunk_end
        .checked_sub(proof.chunk_start)
        .ok_or_else(|| eyre::eyre!("Ingress proof range end is before its start"))?
        .try_into()?;
    eyre::ensure!(
        expected > 0 && chunks_in_range.len() == expected,
        "Ingress proof chunk count does not match its range"
    );
    Ok(())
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
    check_range_chunk_count(proof, chunks_in_range)?;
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
    check_range_chunk_count(proof, chunks_in_range)?;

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
    use super::*;
    use crate::{ConsensusConfig, IngressProofsList};
    use alloy_primitives::U256;
    use alloy_rlp::{Decodable as _, Encodable as _};
    use irys_data_tree::{DataPath, DataTree, VerifyError};
    use k256::ecdsa::SigningKey;
    use proptest::prelude::*;

    const CHAIN_ID: u64 = 17;

    /// Fixed key for the vector signer. RFC 6979 makes each signature deterministic.
    const VECTOR_SIGNING_KEY: &str =
        "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0";
    const VECTOR_SIGNER_ADDRESS: &str = "64f1a2829e0e698c18e7792d6e74f67d89aa0a32";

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
            chunks.iter().map(|c| Ok(c.as_slice())),
            CHAIN_ID,
            H256::repeat_byte(9),
        )
    }

    struct UploadedFixture {
        config: ConsensusConfig,
        geometry: Geometry,
        signer: IrysSigner,
        chunks: Vec<Vec<u8>>,
        tree: DataTree,
        data_root: DataRoot,
    }

    impl UploadedFixture {
        /// Two full chunks, then a short one, with their tree.
        fn new() -> eyre::Result<Self> {
            let config = ConsensusConfig::testing();
            let geometry = config.data_tree_geometry()?;
            let signer = IrysSigner::random_signer(&config);
            let data: Vec<u8> = (0..geometry.chunk_size() * 2 + 11)
                .map(|b| (b % 251) as u8)
                .collect();
            let chunks = data
                .chunks(config.chunk_size as usize)
                .map(<[u8]>::to_vec)
                .collect();
            let tree = DataTree::from_bytes(geometry, &data)?;
            let data_root = tree.data_root().into();
            Ok(Self {
                config,
                geometry,
                signer,
                chunks,
                tree,
                data_root,
            })
        }

        fn proof(&self, start: u32, end: u32) -> eyre::Result<IngressProof> {
            proof_for_range(
                &self.signer,
                self.data_root,
                self.tree.data_size(),
                start,
                end,
                &self.chunks[start as usize..end as usize],
            )
        }
    }

    /// 65-byte signature (`as_bytes`) and proof id for `VECTOR_SIGNING_KEY`.
    fn pinned_vector_signature(name: &str) -> (&'static str, &'static str) {
        match name {
            "testing-one-chunk" => (
                "48be4d9b64dec07218243372e2af953142e53816dab37c06c892fa37a4b2c984159694332bfe7feab9ee173ad84563501dacafbe5a32ca172aadd2e919d5e7041c",
                "ab62f83d0bda5312ad1c01f7764f17d4f24574b7a3c92e3453a9687d736ecbab",
            ),
            "mainnet-partial" => (
                "2d3efcbe4f942216a487089607915921097693502c89922a74450e3d5f770a7a796eeb427dcb4a7eab0bc216b8ac89eeaa2a80f9adf496c404d5acaf503ecb4b1c",
                "07896802de5a5eeff77be86bf4bd9715c043a453521bd301c9e94ec2c2a214b7",
            ),
            "wide-chain-and-range" => (
                "6fbb4f61291fc538ff85e497c412ccc63e9c72040ff3fb1efa9321baad44574d3b82772b05b52eb2b9801e7aea92084215b82fa4cc895a70a7d8429f5f2fd5e71c",
                "d0e3f423baaa6e7fbede01b8d42722d6eccabbc579865b97ade3c3f40ae00757",
            ),
            other => panic!("no pinned signature for {other}"),
        }
    }

    /// The vector file comes from the Python reference, not from this code.
    #[test]
    fn signing_digest_and_id_match_the_independent_vectors() -> eyre::Result<()> {
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../data-tree/vectors/ingress-proof-signature.json"
        ))?;
        assert_eq!(cases.len(), 3);
        let signing_key = SigningKey::from_slice(&hex::decode(VECTOR_SIGNING_KEY)?)?;
        let expected_address = IrysAddress::from_slice(&hex::decode(VECTOR_SIGNER_ADDRESS)?);
        for case in &cases {
            let name = case["name"].as_str().expect("vector name");
            let num = |k: &str| case[k].as_u64().expect("vector number");
            let hash = |k: &str| H256::from_slice(&hex::decode(case[k].as_str().unwrap()).unwrap());
            let geometry =
                Geometry::new(num("chunk_size"), u32::try_from(num("segments_per_chunk"))?)?;
            let mut proof = IngressProof::V2(IngressProofV2 {
                signature: IrysSignature::default(),
                tx_id: hash("tx_id_hex"),
                data_root: DataRoot(hash("data_root_hex")),
                data_size: num("data_size"),
                chunk_start: u32::try_from(num("chunk_start"))?,
                chunk_end: u32::try_from(num("chunk_end"))?,
                ingress_root: IngressRoot(hash("ingress_root_hex")),
                chain_id: num("chain_id"),
                anchor: hash("anchor_hex"),
            });
            let signer = IrysSigner {
                signer: signing_key.clone(),
                chain_id: num("chain_id"),
                data_tree_geometry: geometry,
            };
            assert_eq!(signer.address(), expected_address);
            signer.sign_ingress_proof(&mut proof)?;

            assert_eq!(
                proof.signing_digest(&geometry),
                hash("digest_hex").0,
                "{name}"
            );
            assert_eq!(proof.recover_signer(&geometry)?, expected_address, "{name}");
            let (sig_hex, id_hex) = pinned_vector_signature(name);
            assert_eq!(hex::encode(proof.signature.as_bytes()), sig_hex, "{name}");
            assert_eq!(hex::encode(proof.id(&geometry).0), id_hex, "{name}");
        }
        Ok(())
    }

    #[test]
    fn signature_and_id_binding_invariants() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let geometry = signer.data_tree_geometry;
        let cs = config.chunk_size;
        let data_root = DataRoot(H256::repeat_byte(7));

        // Whole-range root is deterministic.
        let multi = [
            vec![1_u8; cs as usize],
            vec![2_u8; cs as usize],
            vec![3_u8; 7],
        ];
        let p1 = proof_for_range(&signer, data_root, cs * 2 + 7, 0, 3, &multi)?;
        let p2 = proof_for_range(&signer, data_root, cs * 2 + 7, 0, 3, &multi)?;
        assert_eq!(p1.ingress_root, p2.ingress_root);

        // Different tx_ids share a root but get distinct signatures and proof ids.
        let chunks = [vec![1_u8; cs as usize]];
        let proof = proof_for_range(&signer, data_root, cs, 0, 1, &chunks)?;
        let other_tx = generate_ingress_proof_from_root(
            &signer,
            H256::repeat_byte(8),
            data_root,
            cs,
            0,
            1,
            proof.ingress_root,
            CHAIN_ID,
            H256::repeat_byte(9),
        )?;
        assert_eq!(proof.ingress_root, other_tx.ingress_root);
        assert_ne!(proof.signature, other_tx.signature);
        assert_ne!(proof.id(&geometry), other_tx.id(&geometry));
        let proof_id = proof.id(&geometry);
        assert_eq!(proof_id, proof.id(&geometry));

        // Every one of the 8 signed fields changes both recovered signer and id.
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
                _ => unreachable!(),
            }
            assert_ne!(
                changed.recover_signer(&geometry)?,
                signer.address(),
                "field {field}"
            );
            assert_ne!(changed.id(&geometry), proof.id(&geometry), "field {field}");
        }

        // Wrong geometry rejects the signature and changes id.
        assert_ne!(proof.recover_signer(&Geometry::MAINNET)?, signer.address());
        assert_ne!(proof.id(&Geometry::MAINNET), proof.id(&geometry));

        // Legacy RLP-prehash signing payload is rejected.
        #[derive(alloy_rlp::RlpEncodable)]
        struct OldPayload {
            tx_id: H256,
            data_root: DataRoot,
            data_size: u64,
            chunk_start: u32,
            chunk_end: u32,
            ingress_root: IngressRoot,
            chain_id: u64,
            anchor: H256,
        }
        let IngressProof::V2(i) = &proof;
        let mut payload = Vec::new();
        OldPayload {
            tx_id: i.tx_id,
            data_root: i.data_root,
            data_size: i.data_size,
            chunk_start: i.chunk_start,
            chunk_end: i.chunk_end,
            ingress_root: i.ingress_root,
            chain_id: i.chain_id,
            anchor: i.anchor,
        }
        .encode(&mut payload);
        let mut wrapped = Vec::new();
        encode_rlp_version(payload, 2, &mut wrapped);
        let sig: crate::Signature = signer
            .signer
            .sign_prehash_recoverable(&keccak256(&wrapped).0)?
            .into();
        let mut old_signed = proof.clone();
        old_signed.signature = IrysSignature::new(sig);
        assert_ne!(old_signed.recover_signer(&geometry)?, signer.address());

        // High-s form (r, n - s, !v) must not recover and gets a different id.
        const SECP256K1N: U256 = alloy_primitives::uint!(
            0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
        );
        let low_s = proof.signature.reth_signature();
        let mut twin = proof.clone();
        twin.signature = IrysSignature::new(crate::Signature::new(
            low_s.r(),
            SECP256K1N - low_s.s(),
            !low_s.v(),
        ));
        assert!(twin.recover_signer(&geometry).is_err());
        assert_ne!(twin.id(&geometry), proof.id(&geometry));

        // Foreign chain recovers signer but fails verify_ingress_proof on chain mismatch.
        let foreign = generate_ingress_proof(
            &signer,
            H256::repeat_byte(6),
            data_root,
            cs,
            0,
            1,
            chunks.iter().map(|c| Ok(c.as_slice())),
            CHAIN_ID + 1,
            H256::repeat_byte(9),
        )?;
        assert_eq!(foreign.recover_signer(&geometry)?, signer.address());
        assert!(
            verify_ingress_proof(&foreign, &chunks, None, CHAIN_ID, &geometry)
                .unwrap_err()
                .to_string()
                .contains("Ingress proof chain ID mismatch")
        );
        Ok(())
    }

    #[test]
    fn pre_validate_rejects_mismatched_commitment_and_bad_ranges() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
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
        let mut expected = DataTransactionHeader::default();
        expected.id = proof.tx_id;
        expected.data_root = proof.data_root;
        expected.data_size = proof.data_size;

        let mut wrong_root = expected.clone();
        wrong_root.data_root = DataRoot(H256::repeat_byte(8));
        assert!(proof.pre_validate(&wrong_root, &geometry).is_err());

        let mut past_end = proof.clone();
        past_end.chunk_end = geometry.chunk_count(proof.data_size)? + 1;
        assert!(past_end.pre_validate(&expected, &geometry).is_err());

        let mut empty = proof;
        empty.chunk_end = empty.chunk_start;
        assert!(empty.pre_validate(&expected, &geometry).is_err());
        Ok(())
    }

    #[test]
    fn verify_range_accepts_middle_range_and_rejects_invalid_inputs() -> eyre::Result<()> {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&config);
        let cs = config.chunk_size;
        let data_root = DataRoot(H256::repeat_byte(7));

        // Middle range with short final chunk.
        let mid_chunks = [
            vec![2_u8; cs as usize],
            vec![3_u8; cs as usize],
            vec![4_u8; 11],
        ];
        let mid = proof_for_range(&signer, data_root, cs * 4 + 11, 2, 5, &mid_chunks)?;
        assert_eq!(
            verify_ingress_proof_range(&mid, &mid_chunks, CHAIN_ID, &geometry, signer.address())?,
            signer.address()
        );

        // Wrong chunk count or wrong chunk length.
        let two = [vec![2_u8; cs as usize], vec![3_u8; 11]];
        let range = proof_for_range(&signer, data_root, cs * 2 + 11, 1, 3, &two)?;
        assert!(
            verify_ingress_proof_range(&range, &two[..1], CHAIN_ID, &geometry, signer.address())
                .is_err()
        );
        let wrong_len = [vec![2_u8; cs as usize - 1], vec![3_u8; 11]];
        assert!(
            verify_ingress_proof_range(&range, &wrong_len, CHAIN_ID, &geometry, signer.address())
                .is_err()
        );

        // Copied root from another signer and arbitrarily mutated root both fail root mismatch.
        let other_signer = IrysSigner::random_signer(&config);
        let proof = proof_for_range(&signer, data_root, cs + 11, 0, 2, &two)?;
        let other = proof_for_range(&other_signer, data_root, cs + 11, 0, 2, &two)?;
        for bad_root in [other.ingress_root, IngressRoot(H256::repeat_byte(0xa5))] {
            let mut tampered = proof.clone();
            tampered.ingress_root = bad_root;
            tampered.signature = Default::default();
            signer.sign_ingress_proof(&mut tampered)?;
            assert_eq!(
                verify_ingress_proof_range(&tampered, &two, CHAIN_ID, &geometry, signer.address())
                    .unwrap_err()
                    .to_string(),
                "Ingress proof root mismatch"
            );
        }
        Ok(())
    }

    #[test]
    fn standalone_check_accepts_ranges_and_hashes_commitment_once() -> eyre::Result<()> {
        let f = UploadedFixture::new()?;
        let full = f.proof(0, 3)?;

        let _ = take_ingress_commitment_calls();
        assert_eq!(
            verify_ingress_proof(&full, &f.chunks, None, CHAIN_ID, &f.geometry)?,
            f.signer.address()
        );
        assert_eq!(take_ingress_commitment_calls(), 1);

        let _ = take_ingress_commitment_calls();
        verify_ingress_proof_range(&full, &f.chunks, CHAIN_ID, &f.geometry, f.signer.address())?;
        assert_eq!(take_ingress_commitment_calls(), 1);

        for (start, end) in [(0_u32, 3_u32), (0, 1), (1, 2), (1, 3), (2, 3)] {
            let range = &f.chunks[start as usize..end as usize];
            let proof = f.proof(start, end)?;
            let part = f.tree.chunk_root_range_proof(start, end - start)?;
            let _ = take_ingress_commitment_calls();
            assert_eq!(
                verify_ingress_proof(&proof, range, Some(&part), CHAIN_ID, &f.geometry)?,
                f.signer.address(),
                "range {start}..{end}"
            );
            assert_eq!(take_ingress_commitment_calls(), 1);
        }
        Ok(())
    }

    #[test]
    fn one_read_of_each_chunk_fixes_the_ingress_proof() -> eyre::Result<()> {
        /// Returns `first` on the first call and `second` on every later call.
        struct AlternatingBytes {
            first: Vec<u8>,
            second: Vec<u8>,
            calls: std::cell::Cell<usize>,
        }
        impl AsRef<[u8]> for AlternatingBytes {
            fn as_ref(&self) -> &[u8] {
                let c = self.calls.get();
                self.calls.set(c + 1);
                if c == 0 { &self.first } else { &self.second }
            }
        }

        let f = UploadedFixture::new()?;
        let full = f.proof(0, 3)?;
        let adapters: Vec<_> = f
            .chunks
            .iter()
            .map(|c| {
                let mut second = c.clone();
                second[0] ^= 1;
                AlternatingBytes {
                    first: c.clone(),
                    second,
                    calls: std::cell::Cell::new(0),
                }
            })
            .collect();
        let part = f.tree.chunk_root_range_proof(0, 3)?;

        for p in [None, Some(&part)] {
            for a in &adapters {
                a.calls.set(0);
            }
            assert_eq!(
                verify_ingress_proof(&full, &adapters, p, CHAIN_ID, &f.geometry)?,
                f.signer.address()
            );
            assert!(adapters.iter().all(|a| a.calls.get() == 1));
        }

        for a in &adapters {
            a.calls.set(0);
        }
        let err = verify_ingress_proof(&full, &adapters[..2], None, CHAIN_ID, &f.geometry)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Ingress proof chunk count does not match its range");
        assert!(adapters.iter().all(|a| a.calls.get() == 0));
        Ok(())
    }

    #[test]
    fn standalone_check_rejects_every_wrong_input() -> eyre::Result<()> {
        let f = UploadedFixture::new()?;
        let range = &f.chunks[1..];
        let proof = f.proof(1, 3)?;
        let part = f.tree.chunk_root_range_proof(1, 2)?;
        let err = |p: &IngressProof, c: &[Vec<u8>], part: Option<&DataPath>, chain| {
            verify_ingress_proof(p, c, part, chain, &f.geometry)
                .unwrap_err()
                .to_string()
        };

        assert_eq!(
            err(&proof, range, Some(&part), 18),
            "Ingress proof chain ID mismatch"
        );
        assert_eq!(
            err(&proof, range, None, CHAIN_ID),
            "A partial ingress proof range needs the chunk-range part of the data"
        );
        // Wrong range bytes would fail too. The part error must come first.
        let wrong_part = f.tree.chunk_root_range_proof(0, 2)?;
        assert_eq!(
            err(&proof, &[], Some(&wrong_part), CHAIN_ID),
            VerifyError::ChunkIndexMismatch {
                expected: 1,
                actual: 0
            }
            .to_string()
        );
        let mut flipped = range.to_vec();
        flipped[0][0] ^= 1;
        assert_eq!(
            err(&proof, &flipped, Some(&part), CHAIN_ID),
            "Ingress proof root mismatch"
        );

        // Valid signature over bytes that are not the named data (partial and full).
        let other = [vec![9_u8; f.chunks[1].len()], vec![9_u8; f.chunks[2].len()]];
        let other_p = proof_for_range(&f.signer, f.data_root, f.tree.data_size(), 1, 3, &other)?;
        assert_eq!(
            err(&other_p, &other, Some(&part), CHAIN_ID),
            "Ingress proof range bytes are not the named data"
        );
        let other_full = [f.chunks[0].clone(), other[0].clone(), other[1].clone()];
        let other_full_p = proof_for_range(
            &f.signer,
            f.data_root,
            f.tree.data_size(),
            0,
            3,
            &other_full,
        )?;
        assert_eq!(
            err(&other_full_p, &other_full, None, CHAIN_ID),
            "Ingress proof range bytes are not the named data"
        );

        // Different signer over the same fields: root was bound to the first signer.
        let full = f.proof(0, 3)?;
        let full_part = f.tree.chunk_root_range_proof(0, 3)?;
        let mut by_other = full.clone();
        by_other.signature = Default::default();
        IrysSigner::random_signer(&f.config).sign_ingress_proof(&mut by_other)?;
        assert_eq!(
            err(&by_other, &f.chunks, Some(&full_part), CHAIN_ID),
            "Ingress proof root mismatch"
        );

        // Mutating a middle chunk root in the part must fail before reading chunk bytes.
        let mut middle = full_part.into_bytes();
        middle[irys_data_tree::CHUNK_ROOT_ITEM_SIZE + 4] ^= 1;
        let middle_err = err(
            &full,
            &f.chunks,
            Some(&DataPath::from_untrusted_bytes(middle)),
            CHAIN_ID,
        );
        assert_ne!(
            middle_err,
            "Ingress proof range bytes are not the named data"
        );
        assert!(
            middle_err.contains("Chunk root mismatch")
                || middle_err.contains("Commitment mismatch")
                || middle_err.contains("commitment"),
            "{middle_err}"
        );
        Ok(())
    }

    #[test]
    fn ingress_chunk_root_opens_from_the_signed_proof() -> eyre::Result<()> {
        let f = UploadedFixture::new()?;
        let range = &f.chunks[1..];
        let proof = f.proof(1, 3)?;
        let roots: Vec<_> = range
            .iter()
            .map(|c| {
                irys_data_tree::signer_chunk_root(&f.geometry, &f.signer.address().0.0, c).unwrap()
            })
            .collect();
        let path = irys_data_tree::ingress_path_from_chunk_roots(1, &roots, 2)?;

        assert_eq!(
            verify_ingress_chunk_root(&proof, 2, &path, CHAIN_ID, &f.geometry)?,
            (f.signer.address(), H256::from(*roots[1].as_bytes()))
        );
        // Wrong index, out-of-range index, wrong chain, wrong geometry.
        assert!(verify_ingress_chunk_root(&proof, 1, &path, CHAIN_ID, &f.geometry).is_err());
        assert!(verify_ingress_chunk_root(&proof, 0, &path, CHAIN_ID, &f.geometry).is_err());
        assert!(verify_ingress_chunk_root(&proof, 2, &path, 18, &f.geometry).is_err());
        let other_geo = Geometry::new(32, 2).expect("valid geometry");
        assert!(verify_ingress_chunk_root(&proof, 2, &path, CHAIN_ID, &other_geo).is_err());

        // Root is bound to signer and range.
        let mut by_other = proof.clone();
        by_other.signature = Default::default();
        IrysSigner::random_signer(&f.config).sign_ingress_proof(&mut by_other)?;
        assert!(verify_ingress_chunk_root(&by_other, 2, &path, CHAIN_ID, &f.geometry).is_err());

        let mut other_range = proof;
        other_range.chunk_start = 0;
        other_range.signature = Default::default();
        f.signer.sign_ingress_proof(&mut other_range)?;
        let other_path =
            irys_data_tree::ingress_path_from_chunk_roots(0, &[roots[0], roots[0], roots[1]], 2)?;
        assert!(
            verify_ingress_chunk_root(&other_range, 2, &other_path, CHAIN_ID, &f.geometry).is_err()
        );
        Ok(())
    }

    #[test]
    fn block_ingress_proof_codecs_version_checks_and_rlp_layout() {
        let block_proof = IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::new(crate::Signature::test_signature()),
            tx_id: H256::repeat_byte(0xa1),
            data_root: DataRoot(H256::repeat_byte(0xa2)),
            data_size: u64::MAX,
            chunk_start: 128,
            chunk_end: u32::MAX,
            ingress_root: IngressRoot(H256::repeat_byte(0xa3)),
            chain_id: u64::MAX,
            anchor: H256::repeat_byte(0xa4),
        })
        .to_block_proof();

        // RLP layout contains exactly the 5 carried fields + version tag.
        let carried_len = block_proof.signature.length()
            + block_proof.chunk_start.length()
            + block_proof.chunk_end.length()
            + block_proof.ingress_root.length()
            + block_proof.anchor.length()
            + block_proof.version().length();
        let expected_len = alloy_rlp::Header {
            list: true,
            payload_length: carried_len,
        }
        .length_with_payload();
        let mut rlp = Vec::new();
        block_proof.encode(&mut rlp);
        assert_eq!(rlp.len(), expected_len);
        assert_eq!(block_proof.length(), expected_len);
        assert_eq!(
            BlockIngressProof::decode(&mut rlp.as_slice()).unwrap(),
            block_proof
        );

        // Compact + JSON round-trips for BlockIngressProof and nested IngressProofsList.
        let mut compact = Vec::new();
        let len = block_proof.to_compact(&mut compact);
        assert_eq!(compact[0], block_proof.version());
        let (dec, rem) = BlockIngressProof::from_compact(&compact, len);
        assert_eq!(dec, block_proof);
        assert!(rem.is_empty());

        let json = serde_json::to_string(&block_proof).unwrap();
        assert_eq!(
            serde_json::from_str::<BlockIngressProof>(&json).unwrap(),
            block_proof
        );

        let mut second = IngressProof::default().to_block_proof();
        second.chunk_start = 1;
        second.chunk_end = 2;
        let list = IngressProofsList(vec![
            vec![IngressProof::default().to_block_proof()],
            vec![second],
        ]);
        let mut buf = Vec::new();
        list.encode(&mut buf);
        assert_eq!(
            IngressProofsList::decode(&mut buf.as_slice()).unwrap(),
            list
        );
        buf.clear();
        let len = list.to_compact(&mut buf);
        let (dec, rem) = IngressProofsList::from_compact(&buf, len);
        assert_eq!(dec, list);
        assert!(rem.is_empty());
        assert_eq!(
            serde_json::from_str::<IngressProofsList>(&serde_json::to_string(&list).unwrap())
                .unwrap(),
            list
        );

        // Unknown version 1 rejected in RLP (both IngressProof and BlockIngressProof) and JSON.
        let mut inner = Vec::new();
        IngressProofV2::default().encode(&mut inner);
        let mut v1 = Vec::new();
        encode_rlp_version(inner, 1, &mut v1);
        assert!(IngressProof::decode(&mut v1.as_slice()).is_err());

        let mut inner = Vec::new();
        let BlockIngressProof::V2(bp_inner) = &block_proof;
        bp_inner.encode(&mut inner);
        v1.clear();
        encode_rlp_version(inner, 1, &mut v1);
        assert!(BlockIngressProof::decode(&mut v1.as_slice()).is_err());

        let bad_json = json.replace(r#""version":2"#, r#""version":1"#);
        assert_ne!(bad_json, json);
        assert!(serde_json::from_str::<BlockIngressProof>(&bad_json).is_err());
    }

    #[test]
    #[should_panic(expected = "UnsupportedVersion(1)")]
    fn compact_block_ingress_proof_with_an_unknown_version_panics() {
        let mut compact = Vec::new();
        let len = BlockIngressProof::default().to_compact(&mut compact);
        compact[0] = 1;
        BlockIngressProof::from_compact(&compact, len);
    }

    #[test]
    fn block_conversion_preserves_identity_and_binds_omitted_fields() {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let geometry = &signer.data_tree_geometry;
        let mut tx = DataTransactionHeader::default();
        tx.id = H256::repeat_byte(11);
        tx.data_root = DataRoot(H256::repeat_byte(12));
        tx.data_size = config.chunk_size;
        let proof = generate_ingress_proof_from_root(
            &signer,
            tx.id,
            tx.data_root,
            tx.data_size,
            0,
            1,
            IngressRoot(H256::repeat_byte(13)),
            config.chain_id,
            H256::repeat_byte(14),
        )
        .unwrap();

        let bp = proof.to_block_proof();
        let reconstructed = bp.to_ingress_proof(&tx, config.chain_id);
        assert_eq!(reconstructed, proof);
        assert_eq!(reconstructed.id(geometry), proof.id(geometry));
        assert_eq!(
            reconstructed.recover_signer(geometry).unwrap(),
            signer.address()
        );

        // Each omitted field (tx_id, data_root, data_size, chain_id) is bound by the signature.
        let mutations: [fn(&mut DataTransactionHeader, &mut u64); 4] = [
            |t, _| t.id = H256::repeat_byte(21),
            |t, _| t.data_root = DataRoot(H256::repeat_byte(22)),
            |t, _| t.data_size += 1,
            |_, cid| *cid += 1,
        ];
        for mutate in mutations {
            let (mut t, mut cid) = (tx.clone(), config.chain_id);
            mutate(&mut t, &mut cid);
            let rebuilt = bp.to_ingress_proof(&t, cid);
            assert_ne!(rebuilt.id(geometry), proof.id(geometry));
            assert!(
                rebuilt
                    .recover_signer(geometry)
                    .is_ok_and(|a| a != signer.address())
                    || rebuilt.recover_signer(geometry).is_err()
            );
        }
    }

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
        fn prop_ingress_proof_codecs_and_signature_invariants(inner in arb_ingress_proof_v2()) {
            let without_sig = IngressProof::V2(inner.clone());
            let mut with_sig = IngressProof::V2(inner);
            let sig = IrysSignature::new(crate::Signature::test_signature());
            with_sig.signature = sig;

            // RLP round-trip & length consistency.
            let mut buf_unsigned = bytes::BytesMut::new();
            without_sig.encode(&mut buf_unsigned);
            prop_assert_eq!(without_sig.length(), buf_unsigned.len());
            let mut slice = buf_unsigned.as_ref();
            prop_assert_eq!(&IngressProof::decode(&mut slice).unwrap(), &without_sig);
            prop_assert!(slice.is_empty());

            // Compact round-trip.
            let mut compact = Vec::new();
            let len = without_sig.to_compact(&mut compact);
            let (dec, rem) = IngressProof::from_compact(&compact, len);
            prop_assert_eq!(&dec, &without_sig);
            prop_assert!(rem.is_empty());

            // Signature is excluded from signing_digest, included in proof id and RLP wire bytes.
            let geometry = Geometry::TESTING;
            prop_assert_eq!(with_sig.signing_digest(&geometry), without_sig.signing_digest(&geometry));
            prop_assert_ne!(with_sig.id(&geometry), without_sig.id(&geometry));

            let mut buf_signed = bytes::BytesMut::new();
            with_sig.encode(&mut buf_signed);
            prop_assert_ne!(buf_signed.as_ref(), buf_unsigned.as_ref());
            prop_assert_eq!(IngressProof::decode(&mut buf_signed.as_ref()).unwrap().signature, sig);
        }
    }

    #[test]
    fn ingress_proof_v2_serializes_u64_fields_as_strings() {
        let proof = IngressProofV2 {
            data_size: u64::MAX,
            chain_id: (1_u64 << 54) + 7,
            ..Default::default()
        };
        let json = serde_json::to_value(&proof).unwrap();
        assert_eq!(json["dataSize"], serde_json::json!(u64::MAX.to_string()));
        assert_eq!(
            json["chainId"],
            serde_json::json!(((1_u64 << 54) + 7).to_string())
        );
        let roundtrip: IngressProofV2 = serde_json::from_value(json).unwrap();
        assert_eq!(roundtrip, proof);
    }
}
