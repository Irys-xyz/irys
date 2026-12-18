use crate::{
    BlockHash, ChunkKey, CommitmentTransaction, DataTransactionHeader, H256, IngressProof,
    IrysAddress, IrysBlockHeader, IrysPeerId, IrysTransactionId, UnpackedChunk,
};
use alloy_primitives::B256;
use reth_ethereum_primitives::Block;
use reth_primitives_traits::SealedBlock;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;

pub mod v1 {
    use crate::{
        BlockHash, ChunkKey, CommitmentTransaction, DataTransactionHeader, GossipCacheKey, H256,
        IngressProof, IrysBlockHeader, UnpackedChunk,
    };
    use alloy_primitives::B256;
    use reth_ethereum_primitives::Block;
    use reth_primitives_traits::SealedBlock;
    use serde::{Deserialize, Serialize};
    use std::fmt::Debug;
    use std::sync::Arc;

    #[derive(Clone, Debug)]
    pub struct GossipBroadcastMessageV1 {
        pub key: GossipCacheKey,
        pub data: GossipDataV1,
    }

    impl GossipBroadcastMessageV1 {
        pub fn new(key: GossipCacheKey, data: GossipDataV1) -> Self {
            Self { key, data }
        }

        pub fn data_type_and_id(&self) -> String {
            self.data.data_type_and_id()
        }
    }

    impl From<SealedBlock<Block>> for GossipBroadcastMessageV1 {
        fn from(sealed_block: SealedBlock<Block>) -> Self {
            let key = GossipCacheKey::sealed_evm_block(&sealed_block);
            let value = GossipDataV1::from(sealed_block);
            Self::new(key, value)
        }
    }

    impl From<DataTransactionHeader> for GossipBroadcastMessageV1 {
        fn from(transaction: DataTransactionHeader) -> Self {
            let key = GossipCacheKey::transaction(&transaction);
            let value = GossipDataV1::Transaction(transaction);
            Self::new(key, value)
        }
    }

    impl From<CommitmentTransaction> for GossipBroadcastMessageV1 {
        fn from(commitment_tx: CommitmentTransaction) -> Self {
            let key = GossipCacheKey::commitment_transaction(&commitment_tx);
            let value = GossipDataV1::CommitmentTransaction(commitment_tx);
            Self::new(key, value)
        }
    }

    impl GossipBroadcastMessageV1 {
        /// The cache key is the proof id under `geometry`. The sender must use
        /// the same trusted geometry the receiver uses to check the signature.
        pub fn ingress_proof(
            ingress_proof: IngressProof,
            geometry: &irys_data_tree::Geometry,
        ) -> Self {
            let key = GossipCacheKey::ingress_proof(&ingress_proof, geometry);
            let value = GossipDataV1::IngressProof(ingress_proof);
            Self::new(key, value)
        }
    }

    impl From<Arc<IrysBlockHeader>> for GossipBroadcastMessageV1 {
        fn from(block: Arc<IrysBlockHeader>) -> Self {
            let key = GossipCacheKey::irys_block(&block);
            let value = GossipDataV1::Block(block);
            Self::new(key, value)
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub enum GossipDataV1 {
        Chunk(UnpackedChunk),
        Transaction(DataTransactionHeader),
        CommitmentTransaction(CommitmentTransaction),
        Block(Arc<IrysBlockHeader>),
        ExecutionPayload(Block),
        IngressProof(IngressProof),
    }

    /// Compare two [`GossipDataV1`] values for equality.
    ///
    /// Uses [`DataTransactionHeader::eq_tx`] for the `Transaction` variant
    /// (which intentionally excludes metadata fields that don't survive serialization roundtrips).
    /// This is a standalone function rather than a `PartialEq` impl to avoid silently applying
    /// these custom comparison semantics wherever `==` is used.
    pub fn cmp_gossip_data_v1(a: &GossipDataV1, b: &GossipDataV1) -> bool {
        match (a, b) {
            (GossipDataV1::Chunk(a), GossipDataV1::Chunk(b)) => a == b,
            (GossipDataV1::Transaction(a), GossipDataV1::Transaction(b)) => a.eq_tx(b),
            (GossipDataV1::CommitmentTransaction(a), GossipDataV1::CommitmentTransaction(b)) => {
                a == b
            }
            (GossipDataV1::Block(a), GossipDataV1::Block(b)) => a == b,
            (GossipDataV1::ExecutionPayload(a), GossipDataV1::ExecutionPayload(b)) => a == b,
            (GossipDataV1::IngressProof(a), GossipDataV1::IngressProof(b)) => a == b,
            _ => false,
        }
    }

    impl From<SealedBlock<Block>> for GossipDataV1 {
        fn from(sealed_block: SealedBlock<Block>) -> Self {
            Self::ExecutionPayload(sealed_block.into_block())
        }
    }

    impl GossipDataV1 {
        pub fn data_type_and_id(&self) -> String {
            match self {
                Self::Chunk(chunk) => {
                    format!("chunk data root {}", chunk.data_root)
                }
                Self::Transaction(tx) => {
                    format!("transaction {}", tx.id)
                }
                Self::CommitmentTransaction(commitment_tx) => {
                    format!("commitment transaction {}", commitment_tx.id())
                }
                Self::Block(block) => {
                    format!("block {} height: {}", block.block_hash, block.height)
                }
                Self::ExecutionPayload(execution_payload_data) => {
                    format!(
                        "execution payload for EVM block number {:?}",
                        execution_payload_data.number
                    )
                }
                Self::IngressProof(ingress_proof) => {
                    format!(
                        "ingress proof tx {} data root {:?} size {}",
                        ingress_proof.tx_id, ingress_proof.data_root, ingress_proof.data_size,
                    )
                }
            }
        }
    }

    #[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
    pub enum GossipDataRequestV1 {
        ExecutionPayload(B256),
        Block(BlockHash),
        Chunk(ChunkKey),
        Transaction(H256),
    }

    impl Debug for GossipDataRequestV1 {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Block(hash) => write!(f, "block header {hash:?}"),
                Self::ExecutionPayload(block_hash) => {
                    write!(f, "execution payload for block {block_hash:?}")
                }
                Self::Chunk(chunk_key) => {
                    write!(f, "chunk {chunk_key:?}")
                }
                Self::Transaction(tx_id) => {
                    write!(f, "transaction {tx_id:?}")
                }
            }
        }
    }
}

pub mod v2 {
    use crate::{
        BlockBody, BlockHash, ChunkKey, ChunkPathHash, CommitmentTransaction, DataRoot,
        DataTransactionHeader, GossipCacheKey, H256, IngressProof, IrysBlockHeader, TxChunkOffset,
        UnpackedChunk,
    };
    use alloy_primitives::B256;
    use reth_ethereum_primitives::Block;
    use reth_primitives_traits::SealedBlock;
    use serde::{Deserialize, Serialize};
    use std::fmt::Debug;
    use std::sync::Arc;

    /// Metadata for announcing a cached chunk without loading its body.
    /// The proof hash prevents claims for different proofs from sharing one fetch.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ChunkAnnouncement {
        pub data_root: DataRoot,
        pub data_size: u64,
        pub tx_offset: TxChunkOffset,
        pub chunk_path_hash: ChunkPathHash,
    }

    impl From<&UnpackedChunk> for ChunkAnnouncement {
        fn from(chunk: &UnpackedChunk) -> Self {
            Self {
                data_root: chunk.data_root,
                data_size: chunk.data_size,
                tx_offset: chunk.tx_offset,
                chunk_path_hash: chunk.chunk_path_hash(),
            }
        }
    }

    /// Internal payload carried across the gossip broadcast channel.
    ///
    /// Wire responses and pushes still use [`GossipDataV2`]; `ChunkAnnouncement`
    /// exists only so callers like cache re-announcement can advertise a held
    /// chunk from index metadata without reading the 256 KiB chunk body.
    #[derive(Clone, Debug)]
    pub enum GossipBroadcastDataV2 {
        Data(GossipDataV2),
        ChunkAnnouncement(ChunkAnnouncement),
    }

    impl GossipBroadcastDataV2 {
        pub fn data_type_and_id(&self) -> String {
            match self {
                Self::Data(data) => data.data_type_and_id(),
                Self::ChunkAnnouncement(ann) => {
                    format!(
                        "chunk announcement {} offset {} ({})",
                        ann.data_root, ann.tx_offset, ann.chunk_path_hash
                    )
                }
            }
        }
    }

    /// How a chunk re-broadcast reaches peers. Only chunk data reads it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum ChunkBroadcastMode {
        /// Send the full body (origin ingest, and every non-chunk type).
        #[default]
        Push,
        /// Send a `ChunkAnnouncement`; peers fetch the body if they lack it.
        Announce,
        /// Send only a `ChunkAnnouncement`, to V2 peers that accept one.
        /// Never pushes a body: not to V1 peers, not to peers remembered as
        /// lacking the route, and not after a 404. Used to re-announce
        /// cached bodies that no replica has confirmed yet.
        AnnounceOnly,
    }

    #[derive(Clone, Debug)]
    pub struct GossipBroadcastMessageV2 {
        pub key: GossipCacheKey,
        pub data: GossipBroadcastDataV2,
        pub chunk_mode: ChunkBroadcastMode,
    }

    impl GossipBroadcastMessageV2 {
        pub fn new(key: GossipCacheKey, data: GossipDataV2) -> Self {
            Self {
                key,
                data: GossipBroadcastDataV2::Data(data),
                chunk_mode: ChunkBroadcastMode::Push,
            }
        }

        pub fn chunk_announcement(
            announcement: ChunkAnnouncement,
            geometry: &irys_data_tree::Geometry,
        ) -> Self {
            let data_commitment = crate::data_tree::data_commitment(
                geometry,
                announcement.data_root,
                announcement.data_size,
            );
            Self {
                key: GossipCacheKey::Chunk(crate::data_tree::chunk_key(
                    data_commitment,
                    announcement.tx_offset,
                )),
                data: GossipBroadcastDataV2::ChunkAnnouncement(announcement),
                chunk_mode: ChunkBroadcastMode::AnnounceOnly,
            }
        }

        #[must_use]
        pub fn with_chunk_mode(mut self, chunk_mode: ChunkBroadcastMode) -> Self {
            self.chunk_mode = chunk_mode;
            self
        }

        pub fn data_type_and_id(&self) -> String {
            self.data.data_type_and_id()
        }
    }

    #[cfg(test)]
    mod chunk_mode_tests {
        use super::*;

        #[test]
        fn broadcast_message_defaults_to_push_and_can_announce() {
            let chunk = Arc::new(crate::UnpackedChunk::default());
            let msg = GossipBroadcastMessageV2::chunk(chunk, &irys_data_tree::Geometry::TESTING);
            assert_eq!(msg.chunk_mode, ChunkBroadcastMode::Push);
            let msg = msg.with_chunk_mode(ChunkBroadcastMode::Announce);
            assert_eq!(msg.chunk_mode, ChunkBroadcastMode::Announce);
        }
    }

    impl From<SealedBlock<Block>> for GossipBroadcastMessageV2 {
        fn from(sealed_block: SealedBlock<Block>) -> Self {
            let key = GossipCacheKey::sealed_evm_block(&sealed_block);
            let value = GossipDataV2::from(sealed_block);
            Self::new(key, value)
        }
    }

    impl GossipBroadcastMessageV2 {
        pub fn chunk(chunk: Arc<UnpackedChunk>, geometry: &irys_data_tree::Geometry) -> Self {
            let key = GossipCacheKey::chunk(&chunk, geometry);
            Self::new(key, GossipDataV2::Chunk(chunk))
        }

        /// The cache key is the proof id under `geometry`. The sender must use
        /// the same trusted geometry the receiver uses to check the signature.
        pub fn ingress_proof(
            ingress_proof: IngressProof,
            geometry: &irys_data_tree::Geometry,
        ) -> Self {
            let key = GossipCacheKey::ingress_proof(&ingress_proof, geometry);
            let value = GossipDataV2::IngressProof(ingress_proof);
            Self::new(key, value)
        }
    }

    impl From<DataTransactionHeader> for GossipBroadcastMessageV2 {
        fn from(transaction: DataTransactionHeader) -> Self {
            let key = GossipCacheKey::transaction(&transaction);
            let value = GossipDataV2::Transaction(transaction);
            Self::new(key, value)
        }
    }

    impl From<CommitmentTransaction> for GossipBroadcastMessageV2 {
        fn from(commitment_tx: CommitmentTransaction) -> Self {
            let key = GossipCacheKey::commitment_transaction(&commitment_tx);
            let value = GossipDataV2::CommitmentTransaction(commitment_tx);
            Self::new(key, value)
        }
    }

    impl From<Arc<IrysBlockHeader>> for GossipBroadcastMessageV2 {
        fn from(block: Arc<IrysBlockHeader>) -> Self {
            let key = GossipCacheKey::irys_block(&block);
            let value = GossipDataV2::BlockHeader(block);
            Self::new(key, value)
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub enum GossipDataV2 {
        Chunk(Arc<UnpackedChunk>),
        Transaction(DataTransactionHeader),
        CommitmentTransaction(CommitmentTransaction),
        BlockHeader(Arc<IrysBlockHeader>),
        BlockBody(Arc<BlockBody>),
        ExecutionPayload(Block),
        IngressProof(IngressProof),
    }

    /// Compare two [`GossipDataV2`] values for equality.
    ///
    /// Uses [`DataTransactionHeader::eq_tx`] for the `Transaction` variant and
    /// [`cmp_block_body`](crate::cmp_block_body) for the `BlockBody` variant.
    /// This is a standalone function rather than a `PartialEq` impl to avoid silently applying
    /// these custom comparison semantics wherever `==` is used.
    pub fn cmp_gossip_data_v2(a: &GossipDataV2, b: &GossipDataV2) -> bool {
        match (a, b) {
            (GossipDataV2::Chunk(a), GossipDataV2::Chunk(b)) => a == b,
            (GossipDataV2::Transaction(a), GossipDataV2::Transaction(b)) => a.eq_tx(b),
            (GossipDataV2::CommitmentTransaction(a), GossipDataV2::CommitmentTransaction(b)) => {
                a == b
            }
            (GossipDataV2::BlockHeader(a), GossipDataV2::BlockHeader(b)) => a == b,
            (GossipDataV2::BlockBody(a), GossipDataV2::BlockBody(b)) => crate::cmp_block_body(a, b),
            (GossipDataV2::ExecutionPayload(a), GossipDataV2::ExecutionPayload(b)) => a == b,
            (GossipDataV2::IngressProof(a), GossipDataV2::IngressProof(b)) => a == b,
            _ => false,
        }
    }

    impl From<SealedBlock<Block>> for GossipDataV2 {
        fn from(sealed_block: SealedBlock<Block>) -> Self {
            Self::ExecutionPayload(sealed_block.into_block())
        }
    }

    impl From<super::v1::GossipDataV1> for GossipDataV2 {
        fn from(v1: super::v1::GossipDataV1) -> Self {
            match v1 {
                super::v1::GossipDataV1::Chunk(chunk) => Self::Chunk(Arc::new(chunk)),
                super::v1::GossipDataV1::Transaction(tx) => Self::Transaction(tx),
                super::v1::GossipDataV1::CommitmentTransaction(tx) => {
                    Self::CommitmentTransaction(tx)
                }
                super::v1::GossipDataV1::Block(block) => Self::BlockHeader(block),
                super::v1::GossipDataV1::ExecutionPayload(payload) => {
                    Self::ExecutionPayload(payload)
                }
                super::v1::GossipDataV1::IngressProof(proof) => Self::IngressProof(proof),
            }
        }
    }

    impl GossipDataV2 {
        pub fn to_v1(&self) -> Option<super::v1::GossipDataV1> {
            match self {
                Self::Chunk(chunk) => {
                    Some(super::v1::GossipDataV1::Chunk(UnpackedChunk::clone(chunk)))
                }
                Self::Transaction(tx) => Some(super::v1::GossipDataV1::Transaction(tx.clone())),
                Self::CommitmentTransaction(commitment_tx) => Some(
                    super::v1::GossipDataV1::CommitmentTransaction(commitment_tx.clone()),
                ),
                Self::BlockHeader(block) => Some(super::v1::GossipDataV1::Block(block.clone())),
                Self::ExecutionPayload(execution_payload_data) => Some(
                    super::v1::GossipDataV1::ExecutionPayload(execution_payload_data.clone()),
                ),
                Self::IngressProof(_) => None,
                Self::BlockBody(_) => None, // BlockBody does not exist in v1
            }
        }

        pub fn data_type_and_id(&self) -> String {
            match self {
                Self::Chunk(chunk) => {
                    format!("chunk data root {}", chunk.data_root)
                }
                Self::Transaction(tx) => {
                    format!("transaction {}", tx.id)
                }
                Self::CommitmentTransaction(commitment_tx) => {
                    format!("commitment transaction {}", commitment_tx.id())
                }
                Self::BlockHeader(block) => {
                    format!("block {} height: {}", block.block_hash, block.height)
                }
                Self::BlockBody(block_body) => {
                    format!("block body for block {}", block_body.block_hash)
                }
                Self::ExecutionPayload(execution_payload_data) => {
                    format!(
                        "execution payload for EVM block number {:?}",
                        execution_payload_data.number
                    )
                }
                Self::IngressProof(ingress_proof) => {
                    format!(
                        "ingress proof tx {} data root {:?} size {}",
                        ingress_proof.tx_id, ingress_proof.data_root, ingress_proof.data_size,
                    )
                }
            }
        }
    }

    #[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
    pub enum GossipDataRequestV2 {
        ExecutionPayload(B256),
        BlockHeader(BlockHash),
        BlockBody(BlockHash),
        /// Retained for wire compatibility.
        /// Generic gossip pulls do not serve chunk bodies.
        Chunk(ChunkKey),
        Transaction(H256),
    }

    impl GossipDataRequestV2 {
        pub fn to_v1(&self) -> Option<super::v1::GossipDataRequestV1> {
            match self {
                Self::ExecutionPayload(b256) => {
                    Some(super::v1::GossipDataRequestV1::ExecutionPayload(*b256))
                }
                Self::BlockHeader(block_hash) => {
                    Some(super::v1::GossipDataRequestV1::Block(*block_hash))
                }
                Self::Chunk(chunk_key) => Some(super::v1::GossipDataRequestV1::Chunk(*chunk_key)),
                Self::Transaction(tx_id) => {
                    Some(super::v1::GossipDataRequestV1::Transaction(*tx_id))
                }
                Self::BlockBody(_) => None, // BlockBody does not exist in v1
            }
        }
    }

    impl From<super::v1::GossipDataRequestV1> for GossipDataRequestV2 {
        fn from(v1: super::v1::GossipDataRequestV1) -> Self {
            match v1 {
                super::v1::GossipDataRequestV1::ExecutionPayload(b256) => {
                    Self::ExecutionPayload(b256)
                }
                super::v1::GossipDataRequestV1::Block(block_hash) => Self::BlockHeader(block_hash),
                super::v1::GossipDataRequestV1::Chunk(chunk_key) => Self::Chunk(chunk_key),
                super::v1::GossipDataRequestV1::Transaction(tx_id) => Self::Transaction(tx_id),
            }
        }
    }

    impl Debug for GossipDataRequestV2 {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::BlockHeader(hash) => write!(f, "block header {hash:?}"),
                Self::BlockBody(block_hash) => write!(f, "block body {:?}", block_hash),
                Self::ExecutionPayload(block_hash) => {
                    write!(f, "execution payload for block {block_hash:?}")
                }
                Self::Chunk(chunk_key) => {
                    write!(f, "chunk {chunk_key:?}")
                }
                Self::Transaction(tx_id) => {
                    write!(f, "transaction {tx_id:?}")
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum GossipCacheKey {
    Chunk(ChunkKey),
    Transaction(IrysTransactionId),
    Block(BlockHash),
    ExecutionPayload(B256),
    IngressProof(H256),
}

impl GossipCacheKey {
    pub fn chunk(chunk: &UnpackedChunk, geometry: &irys_data_tree::Geometry) -> Self {
        Self::Chunk(chunk.chunk_key(geometry))
    }

    pub fn transaction(transaction: &DataTransactionHeader) -> Self {
        Self::Transaction(transaction.id)
    }

    pub fn commitment_transaction(commitment_tx: &CommitmentTransaction) -> Self {
        Self::Transaction(commitment_tx.id())
    }

    pub fn irys_block(block: &IrysBlockHeader) -> Self {
        Self::Block(block.block_hash)
    }

    pub fn sealed_evm_block(sealed_block: &SealedBlock<Block>) -> Self {
        Self::ExecutionPayload(sealed_block.hash())
    }

    /// Keyed by [`IngressProof::id`], a hash of the signing digest and the
    /// signature. A reanchor keeps the ingress root but signs a new anchor, so
    /// the repaired proof must not collide with the original in a peer's
    /// gossip cache. `geometry` is the trusted geometry used to derive the
    /// data commitment inside the digest.
    pub fn ingress_proof(
        ingress_proof: &IngressProof,
        geometry: &irys_data_tree::Geometry,
    ) -> Self {
        Self::IngressProof(ingress_proof.id(geometry))
    }
}

/// V1 GossipRequest - uses miner_address for identification (backward compatibility)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GossipRequestV1<T> {
    pub miner_address: IrysAddress,
    pub data: T,
}

/// V2 GossipRequest - uses peer_id for identification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GossipRequestV2<T> {
    pub peer_id: IrysPeerId,
    /// Miner address still included for staking checks and verification
    pub miner_address: IrysAddress,
    pub data: T,
}

impl<T> GossipRequestV1<T> {
    pub fn into_v2(self, peer_id: IrysPeerId) -> GossipRequestV2<T> {
        GossipRequestV2 {
            peer_id,
            miner_address: self.miner_address,
            data: self.data,
        }
    }
}

/// Legacy type alias for backward compatibility - maps to V1
pub type GossipRequest<T> = GossipRequestV1<T>;

/// Conversion from V2 to V1 (simple projection)
impl<T> From<GossipRequestV2<T>> for GossipRequestV1<T> {
    fn from(v2: GossipRequestV2<T>) -> Self {
        Self {
            miner_address: v2.miner_address,
            data: v2.data,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{ConsensusConfig, GossipCacheKey, H256, IngressProof, irys::IrysSigner};

    #[test]
    fn ingress_proof_cache_key_uses_the_signature_id() {
        let config = ConsensusConfig::testing();
        let geometry = config
            .data_tree_geometry()
            .expect("testing geometry is valid");
        let mut first = IngressProof::default();
        IrysSigner::random_signer(&config)
            .sign_ingress_proof(&mut first)
            .expect("sign first ingress proof");
        let mut second = first.clone();
        IrysSigner::random_signer(&config)
            .sign_ingress_proof(&mut second)
            .expect("sign second ingress proof");

        assert_eq!(first.ingress_root, second.ingress_root);
        assert_eq!(
            GossipCacheKey::ingress_proof(&first, &geometry),
            GossipCacheKey::IngressProof(first.id(&geometry))
        );
        assert_ne!(
            GossipCacheKey::ingress_proof(&first, &geometry),
            GossipCacheKey::ingress_proof(&second, &geometry)
        );
    }

    /// A reanchor keeps the ingress root and re-signs the proof. Gossip must
    /// treat the re-signed proof as new data, or a peer that saw the original
    /// drops the repair.
    #[test]
    fn ingress_proof_gossip_key_changes_when_the_proof_is_re_signed() -> eyre::Result<()> {
        let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
        let geometry = &signer.data_tree_geometry;
        let mut original = IngressProof::default();
        signer.sign_ingress_proof(&mut original)?;

        let mut reanchored = original.clone();
        reanchored.anchor = H256::random();
        signer.sign_ingress_proof(&mut reanchored)?;

        assert_eq!(reanchored.ingress_root, original.ingress_root);
        assert_ne!(
            GossipCacheKey::ingress_proof(&reanchored, geometry),
            GossipCacheKey::ingress_proof(&original, geometry)
        );
        assert_eq!(
            GossipCacheKey::ingress_proof(&original.clone(), geometry),
            GossipCacheKey::ingress_proof(&original, geometry),
            "an unchanged proof keeps its key, so gossip still deduplicates it"
        );
        Ok(())
    }
}
