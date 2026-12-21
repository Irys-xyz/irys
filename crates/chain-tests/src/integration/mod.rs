mod block_stream;
mod cache_service;
mod data_tree_v2;
mod tx_receipt;
mod tx_receipt_client;

use irys_types::{DataLedger, IrysBlockHeader, NodeConfig};

fn receipt_node_config(migration_depth: Option<u32>) -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.num_chunks_in_partition = 8;
            if let Some(depth) = migration_depth {
                consensus.block_migration_depth = depth;
            }
            consensus.hardforks.cascade = None;
            consensus.match_fission_geometry();
        })
        .with_genesis_peer_discovery_timeout(1000)
}

fn ledger_total(header: &IrysBlockHeader, ledger: DataLedger) -> eyre::Result<u64> {
    header
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .map(|entry| entry.total_chunks)
        .ok_or_else(|| eyre::eyre!("block {} has no {ledger:?} ledger", header.block_hash()))
}
