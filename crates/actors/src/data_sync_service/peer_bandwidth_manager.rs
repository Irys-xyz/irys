use crate::data_sync_service::peer_stats::PeerStats;
use irys_types::{Config, IrysAddress, PeerAddress, PeerListItem, partition::PartitionAssignment};

#[derive(Debug)]
pub struct PeerBandwidthManager {
    pub partition_assignments: Vec<PartitionAssignment>,
    pub peer_address: PeerAddress,
    pub miner_address: IrysAddress,
    pub(crate) stats: PeerStats,
}

impl PeerBandwidthManager {
    pub fn new(
        miner_address: &IrysAddress,
        peer_list_item: &PeerListItem,
        config: &Config,
    ) -> Self {
        Self {
            partition_assignments: Vec::new(),
            peer_address: peer_list_item.address,
            miner_address: *miner_address,
            stats: PeerStats::new(
                100, // Default target bandwidth (MB/s)
                config.consensus.chunk_size,
                config.node_config.data_sync.chunk_request_timeout,
            ),
        }
    }

    /// True when this peer advertises a partition assignment for the given ledger/slot.
    ///
    /// Assignees can serve `GET /chunk/ledger/{ledger}/{offset}`. Peers that only
    /// appear as ingress-proof signers (empty matching assignments) must be
    /// fetched via data_commitment + tx_offset instead.
    pub fn is_assigned_to(&self, ledger_id: u32, slot_index: Option<usize>) -> bool {
        self.partition_assignments.iter().any(|assignment| {
            assignment.ledger_id == Some(ledger_id) && assignment.slot_index == slot_index
        })
    }

    /// Set max concurrency (upper bound). Values above `concurrency_ceiling`
    /// clamp to that ceiling, so a healthy peer cannot grow an unbounded in-flight allowance.
    pub fn set_max_concurrency(&mut self, concurrency: usize) {
        let ceiling = self.stats.concurrency_ceiling as usize;
        self.stats.max_concurrency = concurrency.min(ceiling) as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::PeerBandwidthManager;
    use irys_types::{
        Config, IrysAddress, IrysPeerId, NodeConfig, PeerAddress, PeerListItem, PeerScore,
        ProtocolVersion,
    };
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    /// The optimizer adds 3 or 5 every tick. That step has to stop at the
    /// ceiling `PeerStats::new` already computed, and a later step must be
    /// able to return to that ceiling after a lower value.
    #[test]
    fn set_max_concurrency_does_not_exceed_the_construction_ceiling() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let miner = IrysAddress::from([3_u8; 20]);
        let api = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
        let peer = PeerListItem {
            peer_id: IrysPeerId::from(miner),
            mining_address: miner,
            address: PeerAddress {
                gossip: api,
                api,
                ..Default::default()
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            is_online: true,
            protocol_version: ProtocolVersion::default(),
            ..Default::default()
        };
        let mut manager = PeerBandwidthManager::new(&miner, &peer, &config);
        let ceiling = manager.stats.max_concurrency as usize;
        assert!(
            ceiling > 1,
            "ceiling {ceiling} is too small to prove the cap"
        );

        manager.set_max_concurrency(ceiling + 5);
        assert_eq!(manager.stats.max_concurrency as usize, ceiling);

        manager.set_max_concurrency(1);
        assert_eq!(manager.stats.max_concurrency, 1);

        manager.set_max_concurrency(ceiling + 5);
        assert_eq!(manager.stats.max_concurrency as usize, ceiling);
    }
}
