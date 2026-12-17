use irys_types::DataLedger;
mod api;
mod chunk_check;
mod client;
mod commitment_anchor_window;
mod epoch_partition_assignments_endpoint;
mod external_api;
mod hardfork_tests;
mod ingress_status;
mod ledger_offset_endpoint;
mod mempool_txs;
mod partition_intervals_endpoint;
mod pricing_endpoint;
mod reth_rpc;
mod same_path_forms_and_probes;
mod supply_endpoint;
mod tx_commitments;
mod tx_duplicates;

pub(crate) async fn client_request(url: &str) -> reqwest::Response {
    let client = reqwest::Client::new();

    client.get(url).send().await.expect("client request")
}

pub(crate) async fn info_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{}{}", address, "/v1/info")).await
}

pub(crate) async fn block_index_endpoint_request(
    address: &str,
    height: u64,
    limit: u64,
) -> reqwest::Response {
    client_request(&format!(
        "{}{}?fromHeight={}&order=ASC&limit={}",
        address, "/v1/blocks", height, limit
    ))
    .await
}

pub(crate) async fn chunk_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{}{}", address, "/v1/chunks/ledger/0/0")).await
}

pub(crate) async fn price_endpoint_request(
    address: &str,
    ledger: DataLedger,
    data_size_bytes: u64,
) -> reqwest::Response {
    let ledger = u32::from(ledger);
    client_request(&format!(
        "{address:}/v1/prices/{ledger:}/{data_size_bytes:}"
    ))
    .await
}

pub(crate) async fn network_config_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{}{}", address, "/v1/network/config")).await
}

pub(crate) async fn peer_list_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{}{}", address, "/v1/network/peers")).await
}
