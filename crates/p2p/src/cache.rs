// I have absolutely no idea how to name this module to satisfy this lint
#![allow(
    clippy::module_name_repetitions,
    reason = "I have no idea how to name this module to satisfy this lint"
)]
use crate::types::GossipResult;
use core::time::Duration;
use irys_types::{BlockHash, ChunkKey, GossipCacheKey, H256, IrysPeerId, IrysTransactionId};
use moka::sync::Cache;
use reth::revm::primitives::B256;
use std::collections::HashSet;
use std::sync::{Arc, RwLock};

/// TTL duration for cache entries
const GOSSIP_CACHE_TTL: Duration = Duration::from_secs(300); // 5 minutes
// Twice 20 MB/s target ingress divided by 256 KiB chunks over the TTL, rounded up.
const GOSSIP_CACHE_MAX_CHUNKS: u64 = 50_000;
// Twice 310 txs per 12-second block over the TTL, rounded up for burst headroom.
const GOSSIP_CACHE_MAX_TRANSACTIONS: u64 = 20_000;
// Chosen as 40 times the 25 target blocks per TTL; inbound blocks have no count limit.
const GOSSIP_CACHE_MAX_BLOCKS: u64 = 1_000;
// Matches the execution-payload cache bound and is 40 times the target payloads per TTL.
const GOSSIP_CACHE_MAX_PAYLOADS: u64 = 1_000;
// Twice 110 publish txs times 10 proofs per tx over 25 blocks, rounded up.
const GOSSIP_CACHE_MAX_INGRESS_PROOFS: u64 = 64_000;

/// Tracks which peers have seen what data to avoid sending duplicates
#[derive(Debug)]
pub struct GossipCache {
    /// Maps data identifiers to a set of peer IDs that have seen the data
    chunks: Cache<ChunkKey, Arc<RwLock<HashSet<IrysPeerId>>>>,
    transactions: Cache<IrysTransactionId, Arc<RwLock<HashSet<IrysPeerId>>>>,
    blocks: Cache<BlockHash, Arc<RwLock<HashSet<IrysPeerId>>>>,
    payloads: Cache<B256, Arc<RwLock<HashSet<IrysPeerId>>>>,
    ingress_proofs: Cache<H256, Arc<RwLock<HashSet<IrysPeerId>>>>,
}

impl Default for GossipCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GossipCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            chunks: Cache::builder()
                .time_to_live(GOSSIP_CACHE_TTL)
                .max_capacity(GOSSIP_CACHE_MAX_CHUNKS)
                .build(),
            transactions: Cache::builder()
                .time_to_live(GOSSIP_CACHE_TTL)
                .max_capacity(GOSSIP_CACHE_MAX_TRANSACTIONS)
                .build(),
            blocks: Cache::builder()
                .time_to_live(GOSSIP_CACHE_TTL)
                .max_capacity(GOSSIP_CACHE_MAX_BLOCKS)
                .build(),
            payloads: Cache::builder()
                .time_to_live(GOSSIP_CACHE_TTL)
                .max_capacity(GOSSIP_CACHE_MAX_PAYLOADS)
                .build(),
            ingress_proofs: Cache::builder()
                .time_to_live(GOSSIP_CACHE_TTL)
                .max_capacity(GOSSIP_CACHE_MAX_INGRESS_PROOFS)
                .build(),
        }
    }

    pub(crate) fn seen_block_from_any_peer(&self, block_hash: &BlockHash) -> GossipResult<bool> {
        Ok(self.blocks.contains_key(block_hash))
    }

    pub(crate) fn seen_execution_payload_from_any_peer(
        &self,
        evm_block_hash: &B256,
    ) -> GossipResult<bool> {
        Ok(self.payloads.contains_key(evm_block_hash))
    }

    pub(crate) fn seen_transaction_from_any_peer(
        &self,
        transaction_id: &IrysTransactionId,
    ) -> GossipResult<bool> {
        Ok(self.transactions.contains_key(transaction_id))
    }

    pub(crate) fn seen_ingress_proof_from_any_peer(
        &self,
        ingress_proof_id: &H256,
    ) -> GossipResult<bool> {
        Ok(self.ingress_proofs.contains_key(ingress_proof_id))
    }

    /// Record that a peer has seen some data
    ///
    /// # Errors
    ///
    /// This function will return an error if the cache cannot be accessed.
    pub(crate) fn record_seen(&self, peer_id: IrysPeerId, key: GossipCacheKey) -> GossipResult<()> {
        match key {
            GossipCacheKey::Chunk(chunk_key) => {
                let peer_set = self.chunks.get(&chunk_key).unwrap_or_else(|| {
                    let new_set = Arc::new(RwLock::new(HashSet::new()));
                    self.chunks.insert(chunk_key, new_set.clone());
                    new_set
                });
                peer_set.write().unwrap().insert(peer_id);
            }
            GossipCacheKey::Transaction(irys_transaction_hash) => {
                let peer_set = self
                    .transactions
                    .get(&irys_transaction_hash)
                    .unwrap_or_else(|| {
                        let new_set = Arc::new(RwLock::new(HashSet::new()));
                        self.transactions
                            .insert(irys_transaction_hash, new_set.clone());
                        new_set
                    });
                peer_set.write().unwrap().insert(peer_id);
            }
            GossipCacheKey::Block(irys_block_hash) => {
                let peer_set = self.blocks.get(&irys_block_hash).unwrap_or_else(|| {
                    let new_set = Arc::new(RwLock::new(HashSet::new()));
                    self.blocks.insert(irys_block_hash, new_set.clone());
                    new_set
                });
                peer_set.write().unwrap().insert(peer_id);
            }
            GossipCacheKey::ExecutionPayload(payload_block_hash) => {
                let peer_set = self.payloads.get(&payload_block_hash).unwrap_or_else(|| {
                    let new_set = Arc::new(RwLock::new(HashSet::new()));
                    self.payloads.insert(payload_block_hash, new_set.clone());
                    new_set
                });
                peer_set.write().unwrap().insert(peer_id);
            }
            GossipCacheKey::IngressProof(proof_hash) => {
                let peer_set = self.ingress_proofs.get(&proof_hash).unwrap_or_else(|| {
                    let new_set = Arc::new(RwLock::new(HashSet::new()));
                    self.ingress_proofs.insert(proof_hash, new_set.clone());
                    new_set
                });
                peer_set.write().unwrap().insert(peer_id);
            }
        }
        Ok(())
    }

    pub(crate) fn peers_that_have_seen(
        &self,
        cache_key: &GossipCacheKey,
    ) -> GossipResult<HashSet<IrysPeerId>> {
        let result = match cache_key {
            GossipCacheKey::Chunk(chunk_key) => self
                .chunks
                .get(chunk_key)
                .map(|arc| arc.read().unwrap().clone())
                .unwrap_or_default(),
            GossipCacheKey::Transaction(transaction_id) => self
                .transactions
                .get(transaction_id)
                .map(|arc| arc.read().unwrap().clone())
                .unwrap_or_default(),
            GossipCacheKey::Block(block_hash) => self
                .blocks
                .get(block_hash)
                .map(|arc| arc.read().unwrap().clone())
                .unwrap_or_default(),
            GossipCacheKey::ExecutionPayload(evm_block_hash) => self
                .payloads
                .get(evm_block_hash)
                .map(|arc| arc.read().unwrap().clone())
                .unwrap_or_default(),
            GossipCacheKey::IngressProof(proof_hash) => self
                .ingress_proofs
                .get(proof_hash)
                .map(|arc| arc.read().unwrap().clone())
                .unwrap_or_default(),
        };

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{
        Base64, ConsensusConfig, DataRoot, TxChunkOffset, UnpackedChunk, data_tree::Geometry,
        ingress::generate_ingress_proof_from_root, irys::IrysSigner,
    };

    /// This fixture gives two indices the same dummy proof bytes.
    /// The seen cache keys chunks by index, so each gets its own entry.
    #[test]
    fn seen_cache_tells_two_indices_apart() {
        let geometry = Geometry::TESTING;
        let chunk_at = |index: u32| UnpackedChunk {
            data_root: DataRoot(H256([0x42; 32])),
            data_size: 16,
            data_path: Base64(vec![1, 2, 3]),
            bytes: Base64(vec![9_u8; 8]),
            tx_offset: TxChunkOffset::from(index),
        };
        let first = GossipCacheKey::chunk(&chunk_at(0), &geometry);
        let second = GossipCacheKey::chunk(&chunk_at(1), &geometry);
        assert_ne!(first, second);

        let cache = GossipCache::new();
        let peer = IrysPeerId::from(irys_types::IrysAddress::random());
        cache.record_seen(peer, first).unwrap();

        assert_eq!(cache.peers_that_have_seen(&first).unwrap().len(), 1);
        assert!(cache.peers_that_have_seen(&second).unwrap().is_empty());
        cache.record_seen(peer, second).unwrap();
        assert_eq!(cache.peers_that_have_seen(&second).unwrap().len(), 1);
    }

    #[test]
    fn reanchored_proof_is_not_deduplicated_as_seen() {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let tx_id = H256::random();
        let first = generate_ingress_proof_from_root(
            &signer,
            tx_id,
            DataRoot(H256::random()),
            config.chunk_size,
            0,
            1,
            irys_types::IngressRoot(H256::random()),
            config.chain_id,
            H256::random(),
        )
        .expect("sign first proof");
        let reanchored = generate_ingress_proof_from_root(
            &signer,
            tx_id,
            first.data_root,
            first.data_size,
            first.chunk_start,
            first.chunk_end,
            first.ingress_root,
            first.chain_id,
            H256::random(),
        )
        .expect("sign reanchored proof");
        let geometry = signer.data_tree_geometry;
        assert_ne!(first.id(&geometry), reanchored.id(&geometry));

        let cache = GossipCache::new();
        let peer = IrysPeerId::from(signer.address());
        cache
            .record_seen(peer, GossipCacheKey::ingress_proof(&first, &geometry))
            .expect("record first proof");

        assert!(
            cache
                .seen_ingress_proof_from_any_peer(&first.id(&geometry))
                .unwrap()
        );
        assert!(
            !cache
                .seen_ingress_proof_from_any_peer(&reanchored.id(&geometry))
                .unwrap()
        );
    }

    #[test]
    fn blocks_do_not_exceed_the_capacity() {
        let cache = GossipCache::new();

        for value in 0..=GOSSIP_CACHE_MAX_BLOCKS {
            cache
                .record_seen(
                    IrysPeerId::ZERO,
                    GossipCacheKey::Block(H256::from_low_u64_be(value)),
                )
                .unwrap();
        }
        cache.blocks.run_pending_tasks();

        assert!(cache.blocks.entry_count() <= GOSSIP_CACHE_MAX_BLOCKS);
    }

    #[test]
    fn chunks_do_not_exceed_the_capacity() {
        let cache = GossipCache::new();

        for value in 0..=GOSSIP_CACHE_MAX_CHUNKS {
            cache
                .record_seen(
                    IrysPeerId::ZERO,
                    GossipCacheKey::Chunk(irys_types::ChunkKey(H256::from_low_u64_be(value))),
                )
                .unwrap();
        }
        cache.chunks.run_pending_tasks();

        assert!(cache.chunks.entry_count() <= GOSSIP_CACHE_MAX_CHUNKS);
    }

    #[test]
    fn transactions_do_not_exceed_the_capacity() {
        let cache = GossipCache::new();
        let peer = IrysPeerId::from(irys_types::IrysAddress::from([7_u8; 20]));
        let key = GossipCacheKey::Transaction(H256::from_low_u64_be(1));
        cache.record_seen(peer, key).unwrap();
        assert!(
            cache.peers_that_have_seen(&key).unwrap().contains(&peer),
            "the lookup returns the peer that saw the transaction"
        );

        for value in 0..=GOSSIP_CACHE_MAX_TRANSACTIONS {
            cache
                .record_seen(
                    IrysPeerId::ZERO,
                    GossipCacheKey::Transaction(H256::from_low_u64_be(value)),
                )
                .unwrap();
        }
        cache.transactions.run_pending_tasks();

        assert!(cache.transactions.entry_count() <= GOSSIP_CACHE_MAX_TRANSACTIONS);
    }

    #[test]
    fn payloads_do_not_exceed_the_capacity() {
        let cache = GossipCache::new();
        let peer = IrysPeerId::from(irys_types::IrysAddress::from([7_u8; 20]));
        let key =
            GossipCacheKey::ExecutionPayload(B256::from(reth::revm::primitives::U256::from(1_u64)));
        cache.record_seen(peer, key).unwrap();
        assert!(
            cache.peers_that_have_seen(&key).unwrap().contains(&peer),
            "the lookup returns the peer that saw the execution payload"
        );

        for value in 0..=GOSSIP_CACHE_MAX_PAYLOADS {
            cache
                .record_seen(
                    IrysPeerId::ZERO,
                    GossipCacheKey::ExecutionPayload(B256::from(
                        reth::revm::primitives::U256::from(value),
                    )),
                )
                .unwrap();
        }
        cache.payloads.run_pending_tasks();

        assert!(cache.payloads.entry_count() <= GOSSIP_CACHE_MAX_PAYLOADS);
    }

    #[test]
    fn ingress_proofs_do_not_exceed_the_capacity() {
        let cache = GossipCache::new();

        for value in 0..=GOSSIP_CACHE_MAX_INGRESS_PROOFS {
            cache
                .record_seen(
                    IrysPeerId::ZERO,
                    GossipCacheKey::IngressProof(H256::from_low_u64_be(value)),
                )
                .unwrap();
        }
        cache.ingress_proofs.run_pending_tasks();

        assert!(cache.ingress_proofs.entry_count() <= GOSSIP_CACHE_MAX_INGRESS_PROOFS);
    }
}
