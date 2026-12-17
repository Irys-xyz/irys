use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Deserialize a number from either a string or a number
fn deserialize_number_from_string<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrNum {
        String(String),
        Number(u64),
    }

    match StringOrNum::deserialize(deserializer)? {
        StringOrNum::String(s) => s.parse().map_err(serde::de::Error::custom),
        StringOrNum::Number(n) => Ok(n),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeInfo {
    pub version: String,
    #[serde(rename = "peerCount")]
    pub peer_count: u64,
    #[serde(rename = "chainId")]
    pub chain_id: String,
    pub height: String,
    #[serde(rename = "blockHash")]
    pub block_hash: String,
    #[serde(rename = "blockIndexHeight")]
    pub block_index_height: String,
    #[serde(rename = "blockIndexHash")]
    pub block_index_hash: String,
    #[serde(rename = "pendingBlocks")]
    pub pending_blocks: String,
    #[serde(rename = "isSyncing")]
    pub is_syncing: bool,
    #[serde(rename = "currentSyncHeight")]
    #[serde(deserialize_with = "deserialize_number_from_string")]
    pub current_sync_height: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerAddress {
    pub gossip: String,
    pub api: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    pub peer_id: String,
    pub mining_address: String,
    pub version: String,
    pub protocol_version: u32,
    pub is_online: bool,
    pub is_self: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub address: PeerAddress,
    pub consensus_config_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerListResponse {
    #[serde(rename = "self")]
    pub self_peer: PeerInfo,
    pub peers: Vec<PeerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainHeight {
    pub height: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StorageChunkCountsResponse {
    pub data_chunks: String,
    pub packed_chunks: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChunkCounts {
    pub data: u64,
    pub packed: u64,
}

impl ChunkCounts {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
pub struct NodeMetrics {
    pub info: Option<NodeInfo>,
    pub chain_height: Option<ChainHeight>,
    pub peer_count: usize,
    pub chunk_counts: PartitionChunkCounts,
    pub total_chunk_offsets: TotalChunkOffsets,
    pub last_updated: DateTime<Utc>,
    pub response_times: Vec<u64>,
    pub error_count: u32,
    pub uptime_percentage: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PartitionChunkCounts {
    pub publish_0: ChunkCounts,
    pub submit_0: ChunkCounts,
    pub submit_1: ChunkCounts,
}

#[derive(Debug, Clone, Default)]
pub struct TotalChunkOffsets {
    pub publish: Option<u64>,
    pub submit: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MempoolStatus {
    pub data_tx_count: u32,
    pub commitment_tx_count: u32,
    pub pending_chunks_count: u32,
    pub pending_pledges_count: u32,
    pub recent_valid_tx_count: u32,
    pub recent_invalid_tx_count: u32,
    #[serde(deserialize_with = "deserialize_number_from_string")]
    pub data_tx_total_size: u64,
    pub config: Value, // Using Value since we don't need to parse the config
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MiningInfo {
    // Block info
    #[serde(deserialize_with = "deserialize_number_from_string")]
    pub block_height: u64,
    pub block_hash: String,
    pub block_mined_at: Option<DateTime<Utc>>,

    // Difficulty info
    pub current_difficulty: String,
    pub cumulative_difficulty: String,
    pub last_difficulty_adjustment_at: Option<DateTime<Utc>>,

    // Mining rewards
    pub miner_address: String,
    pub reward_address: String,
    pub reward_amount: String,

    // VDF info (includes vdf_difficulty and next_vdf_difficulty)
    pub vdf_limiter_info: Value, // Using Value since it's a complex nested structure
}

impl PartitionChunkCounts {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Default for NodeMetrics {
    fn default() -> Self {
        Self {
            info: None,
            chain_height: None,
            peer_count: 0,
            chunk_counts: PartitionChunkCounts::default(),
            total_chunk_offsets: TotalChunkOffsets::default(),
            last_updated: Utc::now(),
            response_times: Vec::new(),
            error_count: 0,
            uptime_percentage: 100.0,
        }
    }
}

impl NodeMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_response_time(&mut self, time_ms: u64) {
        const RESPONSE_TIME_WINDOW_SIZE: usize = 50;
        self.response_times.push(time_ms);
        if self.response_times.len() > RESPONSE_TIME_WINDOW_SIZE {
            self.response_times.remove(0);
        }
    }

    pub fn average_response_time(&self) -> Option<f64> {
        if self.response_times.is_empty() {
            None
        } else {
            Some(self.response_times.iter().sum::<u64>() as f64 / self.response_times.len() as f64)
        }
    }

    pub fn is_healthy(&self) -> bool {
        const MAX_HEALTHY_RESPONSE_TIME_MS: f64 = 5000.0;

        self.info.is_some()
            && self.chain_height.is_some()
            && self
                .average_response_time()
                .is_some_and(|t| t < MAX_HEALTHY_RESPONSE_TIME_MS)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockAtHeight {
    pub block_hash: String,
    pub cumulative_diff: String,
    pub mined_at: Option<DateTime<Utc>>,
    pub solution_hash: String,
    pub is_tip: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkInfo {
    #[serde(deserialize_with = "deserialize_number_from_string")]
    pub height: u64,
    pub block_count: usize,
    pub blocks: Vec<BlockAtHeight>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockTreeForksResponse {
    #[serde(deserialize_with = "deserialize_number_from_string")]
    pub current_tip_height: u64,
    pub current_tip_hash: String,
    pub forks: Vec<ForkInfo>,
    pub total_fork_count: usize,
}

// Re-export ConsensusConfig from irys_types as NodeConfig for compatibility
pub use irys_types::config::ConsensusConfig as NodeConfig;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_corrected_peer_mempool_and_mining_forms() {
        let peers: PeerListResponse = serde_json::from_value(serde_json::json!({
            "self": {
                "peerId": "self",
                "miningAddress": "miner",
                "version": "1.0.0",
                "protocolVersion": 2,
                "isOnline": true,
                "isSelf": true,
                "lastSeenAt": "2023-11-14T22:13:20.000Z",
                "address": {"gossip": "127.0.0.1:1", "api": "127.0.0.1:2"},
                "consensusConfigHash": "hash"
            },
            "peers": []
        }))
        .unwrap();
        assert_eq!(peers.self_peer.peer_id, "self");

        let status: MempoolStatus = serde_json::from_value(serde_json::json!({
            "dataTxCount": 1,
            "commitmentTxCount": 2,
            "pendingChunksCount": 3,
            "pendingPledgesCount": 4,
            "recentValidTxCount": 5,
            "recentInvalidTxCount": 6,
            "dataTxTotalSize": "7",
            "config": {},
            "dataTxCapacityPct": 1.0,
            "commitmentAddressCapacityPct": 2.0
        }))
        .unwrap();
        assert_eq!(status.data_tx_total_size, 7);

        let mining: MiningInfo = serde_json::from_value(serde_json::json!({
            "blockHeight": "8",
            "blockHash": "block",
            "blockMinedAt": "2023-11-14T22:13:20.000Z",
            "currentDifficulty": "9",
            "cumulativeDifficulty": "10",
            "lastDifficultyAdjustmentAt": "2023-11-14T22:13:19.000Z",
            "minerAddress": "miner",
            "rewardAddress": "reward",
            "rewardAmount": "11",
            "vdfLimiterInfo": {}
        }))
        .unwrap();
        assert_eq!(mining.block_height, 8);
        assert_eq!(
            mining.block_mined_at.unwrap().timestamp_millis(),
            1_700_000_000_000
        );
    }
}
