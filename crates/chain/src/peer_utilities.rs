use crate::metrics;
use irys_api_client::{ApiClient as _, IrysApiClient};
use irys_api_routes::PublicRoute;
pub use irys_reth_node_bridge::node::{RethNode, RethNodeAddOns, RethNodeHandle, RethNodeProvider};
use irys_types::{
    BlockIndexItem, BlockIndexQuery, CommitmentTransaction, H256, IrysBlockHeader,
    IrysTransactionResponse,
};
use std::net::SocketAddr;
use tracing::warn;

pub async fn client_request(url: &str) -> reqwest::Response {
    let client = reqwest::Client::new();
    client.get(url).send().await.expect("client request")
}

pub async fn info_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{}{}", address, "/v1/info")).await
}

pub async fn block_index_endpoint_request(
    address: &str,
    height: u64,
    limit: u64,
) -> reqwest::Response {
    client_request(&format!(
        "{}{}?fromHeight={}&order=ASC&limit={}",
        address,
        PublicRoute::Blocks.template(),
        height,
        limit
    ))
    .await
}

pub async fn chunk_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!(
        "{}{}",
        address,
        PublicRoute::chunk_by_ledger_offset(0, 0)
    ))
    .await
}

pub async fn network_config_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{}{}", address, "/v1/network/config")).await
}

pub async fn peer_list_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!(
        "{}{}",
        address,
        PublicRoute::NetworkPeers.template()
    ))
    .await
}

pub async fn fetch_genesis_block(
    peer: &SocketAddr,
    max_peer_response_bytes: u64,
) -> Option<IrysBlockHeader> {
    let api_client = IrysApiClient::new(max_peer_response_bytes);
    let block_index_genesis = api_client
        .get_block_index(
            *peer,
            BlockIndexQuery {
                height: 0,
                limit: 1,
            },
        )
        .await
        .expect("expected genesis block index from trusted peer");

    fetch_block(
        peer,
        &api_client,
        block_index_genesis
            .first()
            .expect("genesis block index entry"),
    )
    .await
}

pub async fn fetch_genesis_commitments(
    peer: &SocketAddr,
    irys_block_header: &IrysBlockHeader,
    max_peer_response_bytes: u64,
) -> eyre::Result<Vec<CommitmentTransaction>> {
    let api_client = IrysApiClient::new(max_peer_response_bytes);
    let system_txs: Vec<H256> = irys_block_header
        .system_ledgers
        .iter()
        .flat_map(|ledger| ledger.tx_ids.0.clone())
        .collect();

    Ok(api_client
        .get_transactions(*peer, &system_txs)
        .await?
        .into_iter()
        .filter_map(|tx| match tx {
            IrysTransactionResponse::Commitment(commitment_tx) => Some(commitment_tx),
            IrysTransactionResponse::Storage(_) => None,
        })
        .collect())
}

#[tracing::instrument(level = "trace", skip_all, fields(peer.address = %peer, tx.id = %txn_id))]
pub async fn fetch_txn(
    peer: &SocketAddr,
    api_client: &IrysApiClient,
    txn_id: H256,
) -> Option<IrysTransactionResponse> {
    match api_client.get_transaction(*peer, txn_id).await {
        Ok(transaction) => Some(transaction),
        Err(error) => {
            warn!("Failed to fetch transaction {txn_id} from {peer}: {error}");
            metrics::record_peer_fetch_error("txn_request_failed");
            None
        }
    }
}

//TODO spread requests across peers
#[tracing::instrument(level = "trace", skip_all, fields(peer.address = %peer, block.hash = %block_index_item.block_hash))]
pub async fn fetch_block(
    peer: &SocketAddr,
    api_client: &IrysApiClient,
    block_index_item: &BlockIndexItem,
) -> Option<IrysBlockHeader> {
    let url = format!(
        "http://{}{}",
        peer,
        PublicRoute::block(&block_index_item.block_hash.to_string())
    );
    match api_client
        .get_block_by_hash(*peer, block_index_item.block_hash, false)
        .await
    {
        Ok(Some(combined)) => Some(combined.irys),
        Ok(None) => {
            warn!("Empty block response from {url}");
            metrics::record_peer_fetch_error("block_http_error");
            None
        }
        Err(error) => {
            warn!("Error reading block from {url}: {error}");
            metrics::record_peer_fetch_error("block_request_failed");
            None
        }
    }
}
