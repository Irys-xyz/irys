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
use std::hash::Hash;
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

type SeenPeers = Arc<RwLock<HashSet<IrysPeerId>>>;
type PeerCache<K> = Cache<K, SeenPeers>;

fn peer_cache<K: Hash + Eq + Send + Sync + 'static>(capacity: u64) -> PeerCache<K> {
    Cache::builder()
        .time_to_live(GOSSIP_CACHE_TTL)
        .max_capacity(capacity)
        .build()
}

fn peers_for<K: Hash + Eq + Send + Sync + 'static>(cache: &PeerCache<K>, key: K) -> SeenPeers {
    cache.get(&key).unwrap_or_else(|| {
        let peers = SeenPeers::default();
        cache.insert(key, Arc::clone(&peers));
        peers
    })
}

/// Tracks which peers have seen what data to avoid sending duplicates.
/// Each kind has an independent eviction budget.
#[derive(Debug)]
pub struct GossipCache {
    chunks: PeerCache<ChunkKey>,
    transactions: PeerCache<IrysTransactionId>,
    blocks: PeerCache<BlockHash>,
    payloads: PeerCache<B256>,
    ingress_proofs: PeerCache<H256>,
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
            chunks: peer_cache(GOSSIP_CACHE_MAX_CHUNKS),
            transactions: peer_cache(GOSSIP_CACHE_MAX_TRANSACTIONS),
            blocks: peer_cache(GOSSIP_CACHE_MAX_BLOCKS),
            payloads: peer_cache(GOSSIP_CACHE_MAX_PAYLOADS),
            ingress_proofs: peer_cache(GOSSIP_CACHE_MAX_INGRESS_PROOFS),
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

    /// Record that a peer has seen some data.
    pub(crate) fn record_seen(&self, peer_id: IrysPeerId, key: GossipCacheKey) -> GossipResult<()> {
        let peers = match key {
            GossipCacheKey::Chunk(key) => peers_for(&self.chunks, key),
            GossipCacheKey::Transaction(key) => peers_for(&self.transactions, key),
            GossipCacheKey::Block(key) => peers_for(&self.blocks, key),
            GossipCacheKey::ExecutionPayload(key) => peers_for(&self.payloads, key),
            GossipCacheKey::IngressProof(key) => peers_for(&self.ingress_proofs, key),
        };
        peers.write().unwrap().insert(peer_id);
        Ok(())
    }

    pub(crate) fn peers_that_have_seen(
        &self,
        key: &GossipCacheKey,
    ) -> GossipResult<HashSet<IrysPeerId>> {
        let peers = match key {
            GossipCacheKey::Chunk(key) => self.chunks.get(key),
            GossipCacheKey::Transaction(key) => self.transactions.get(key),
            GossipCacheKey::Block(key) => self.blocks.get(key),
            GossipCacheKey::ExecutionPayload(key) => self.payloads.get(key),
            GossipCacheKey::IngressProof(key) => self.ingress_proofs.get(key),
        };
        Ok(peers
            .map(|set| set.read().unwrap().clone())
            .unwrap_or_default())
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
    fn each_kind_has_its_own_capacity_and_five_minute_ttl() {
        let cache = GossipCache::new();
        for (policy, capacity) in [
            (cache.chunks.policy(), 50_000),
            (cache.transactions.policy(), 20_000),
            (cache.blocks.policy(), 1_000),
            (cache.payloads.policy(), 1_000),
            (cache.ingress_proofs.policy(), 64_000),
        ] {
            assert_eq!(policy.max_capacity(), Some(capacity));
            assert_eq!(policy.time_to_live(), Some(Duration::from_secs(300)));
            assert_eq!(policy.time_to_idle(), None);
        }
    }

    #[test]
    fn seen_peers_are_independent_per_kind() {
        let cache = GossipCache::new();
        let hash = H256::zero();
        let keys = [
            GossipCacheKey::Chunk(ChunkKey(hash)),
            GossipCacheKey::Transaction(hash),
            GossipCacheKey::Block(hash),
            GossipCacheKey::ExecutionPayload(B256::ZERO),
            GossipCacheKey::IngressProof(hash),
        ];
        let mut expected = Vec::new();
        for (key, byte) in keys.into_iter().zip(1_u8..) {
            let peer = IrysPeerId::from([byte; 20]);
            cache.record_seen(peer, key).unwrap();
            cache.record_seen(peer, key).unwrap();
            cache.record_seen(IrysPeerId::ZERO, key).unwrap();
            expected.push(HashSet::from([peer, IrysPeerId::ZERO]));
        }
        for (key, peers) in keys.iter().zip(expected) {
            assert_eq!(cache.peers_that_have_seen(key).unwrap(), peers);
        }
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
