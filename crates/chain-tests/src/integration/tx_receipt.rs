//! End-to-end transaction inclusion receipts.

use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{ApiClient as _, ApiClientExt as _, IrysApiClient};
use irys_chain::IrysNodeCtx;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, NodeConfig, TxRootAnchor, irys::IrysSigner, verify_tx_receipt,
    verify_tx_receipt_against_anchor,
};
use std::time::Duration;

const WAIT_SECONDS: usize = 30;

fn receipt_config() -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.num_chunks_in_partition = 8;
            consensus.num_chunks_in_recall_range = 2;
            consensus.entropy_packing_iterations = 1;
            consensus.block_migration_depth = 1;
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
            consensus.hardforks.cascade = None;
            consensus.match_fission_geometry();
        })
        .with_genesis_peer_discovery_timeout(1000)
}

async fn wait_for_ledger_block(
    node: &IrysNodeTest<IrysNodeCtx>,
    tx_id: irys_types::H256,
    ledger: DataLedger,
) -> eyre::Result<irys_types::IrysBlockHeader> {
    node.future_or_mine_on_timeout(
        node.wait_for_block_containing_tx(tx_id, ledger, WAIT_SECONDS),
        Duration::from_secs(5),
    )
    .await?
}

fn anchor_from_block_index(
    node: &IrysNodeTest<IrysNodeCtx>,
    header: &irys_types::IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<TxRootAnchor> {
    let index = node.node_ctx.block_index_guard.read();
    let item = index.get_item(header.height).ok_or_else(|| {
        eyre::eyre!(
            "block index has no receipt block at height {}",
            header.height
        )
    })?;
    let ledger_item = item
        .ledgers
        .iter()
        .find(|entry| entry.ledger == ledger)
        .ok_or_else(|| eyre::eyre!("block index receipt block has no {ledger:?} ledger"))?;
    let previous_total_chunks = header
        .height
        .checked_sub(1)
        .and_then(|height| index.get_item(height))
        .and_then(|item| {
            item.ledgers
                .into_iter()
                .find(|entry| entry.ledger == ledger)
        })
        .map_or(0, |entry| entry.total_chunks);

    Ok(TxRootAnchor {
        block_hash: item.block_hash,
        ledger_id: u32::from(ledger),
        tx_root: ledger_item.tx_root,
        total_chunks: ledger_item.total_chunks,
        previous_total_chunks,
    })
}

#[test_log::test(tokio::test)]
async fn slow_heavy_two_node_transaction_receipts_verify() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = receipt_config();
    // The testing geometry is not the mainnet one, so the receipt must use the configured one.
    let geometry = config.consensus_config().data_tree_geometry()?;
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);

    let genesis = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", WAIT_SECONDS)
        .await;
    let peer = IrysNodeTest::new(genesis.testing_peer())
        .start_with_name("PEER")
        .await;

    let chunk_size = usize::try_from(geometry.chunk_size())?;
    let data: Vec<u8> = (0..(2 * chunk_size + 13))
        .map(|index| (index % 251) as u8)
        .collect();
    let mut tx = genesis.create_signed_data_tx(&user, data.clone()).await?;
    tx.header.prefix_size = 32;
    tx.header.metadata_format = 1;
    tx = user.sign_transaction(tx)?;
    genesis.post_data_tx_raw(&tx.header).await;

    let submit_block = wait_for_ledger_block(&genesis, tx.header.id, DataLedger::Submit).await?;
    peer.wait_until_height(submit_block.height, WAIT_SECONDS)
        .await?;

    let client = IrysApiClient::default();
    // No chunk is uploaded yet: the two 404 answers must not be mixed up.
    for (ledger, message) in [
        ("submit", "this node does not store a chunk path"),
        ("publish", "not included in the Publish ledger"),
    ] {
        let range = [("chunk_start", "0"), ("chunk_end", "3")];
        let (status, body) =
            receipt_http(genesis.get_peer_addr(), tx.header.id, ledger, &range).await?;
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains(message), "{ledger}: {body}");
    }
    client.upload_chunks(genesis.get_peer_addr(), &tx).await?;
    genesis
        .wait_for_ingress_proofs(vec![tx.header.id], WAIT_SECONDS)
        .await?;
    let publish_block = wait_for_ledger_block(&genesis, tx.header.id, DataLedger::Publish).await?;
    let confirmation_block = genesis.mine_block().await?;
    peer.wait_until_height(confirmation_block.height, WAIT_SECONDS)
        .await?;
    peer.wait_for_block_in_index(submit_block.height, false, WAIT_SECONDS)
        .await?;
    peer.wait_for_block_in_index(publish_block.height, false, WAIT_SECONDS)
        .await?;

    let submit = client
        .get_tx_receipt(genesis.get_peer_addr(), tx.header.id, DataLedger::Submit)
        .await?
        .ok_or_else(|| eyre::eyre!("Submit receipt is missing"))?;
    let publish = client
        .get_tx_receipt(genesis.get_peer_addr(), tx.header.id, DataLedger::Publish)
        .await?
        .ok_or_else(|| eyre::eyre!("Publish receipt is missing"))?;
    let submit_header = client
        .get_block_by_hash(peer.get_peer_addr(), submit.block_hash, true)
        .await?
        .ok_or_else(|| eyre::eyre!("peer has no Submit block header"))?
        .irys;
    let publish_header = client
        .get_block_by_hash(peer.get_peer_addr(), publish.block_hash, true)
        .await?
        .ok_or_else(|| eyre::eyre!("peer has no Publish block header"))?
        .irys;

    let submit_anchor = anchor_from_block_index(&peer, &submit_header, DataLedger::Submit)?;
    let publish_anchor = anchor_from_block_index(&peer, &publish_header, DataLedger::Publish)?;
    let submit_verified = verify_tx_receipt(
        &submit,
        &submit_header,
        submit_anchor.previous_total_chunks,
        &geometry,
    )?;
    let publish_verified = verify_tx_receipt(
        &publish,
        &publish_header,
        publish_anchor.previous_total_chunks,
        &geometry,
    )?;
    assert_eq!(
        verify_tx_receipt_against_anchor(&submit, &submit_anchor, &geometry)?,
        submit_verified
    );
    assert_eq!(
        verify_tx_receipt_against_anchor(&publish, &publish_anchor, &geometry)?,
        publish_verified
    );
    assert_eq!(submit_verified.data_root, tx.header.data_root);
    assert_eq!(publish_verified.data_root, tx.header.data_root);
    assert_eq!(submit_verified.prefix_size, 32);
    assert_eq!(publish_verified.prefix_size, 32);
    let expected_block_range = 0..tx.header.data_size.div_ceil(geometry.chunk_size());
    assert_eq!(submit_verified.block_chunk_range, expected_block_range);
    assert_eq!(
        publish_verified.block_chunk_range,
        submit_verified.block_chunk_range
    );
    assert_eq!(
        submit_verified.ledger_chunk_offset,
        submit_anchor.previous_total_chunks
    );
    assert_eq!(
        publish_verified.ledger_chunk_offset,
        publish_anchor.previous_total_chunks
    );
    assert_eq!(submit.tx_path.as_ref(), publish.tx_path.as_ref());
    assert_eq!(submit.tx_path.as_ref().len(), 16);
    assert_eq!(
        u64::from_be_bytes(submit.tx_path.as_ref()[..8].try_into()?),
        0
    );
    assert_eq!(
        u64::from_be_bytes(submit.tx_path.as_ref()[8..16].try_into()?),
        tx.header.data_size.div_ceil(geometry.chunk_size())
    );
    assert_ne!(
        submit_anchor.tx_root, publish_anchor.tx_root,
        "the ledger ID changes the leaf and root, not the plain one-leaf path"
    );

    let tree = irys_data_tree::DataTree::from_bytes(geometry, &data)?;
    let plain = receipt_http_body(genesis.get_peer_addr(), tx.header.id, "publish", None).await?;
    assert!(
        !plain.contains("chunkRange"),
        "a receipt with no chunk query must omit chunkRange: {plain}"
    );
    let mut opened = [None, None, None];
    for (start, end) in [(0_u32, 1_u32), (1, 2), (2, 3), (0, 3)] {
        let body = receipt_http_body(
            genesis.get_peer_addr(),
            tx.header.id,
            "publish",
            Some((start, end)),
        )
        .await?;
        let with_chunks: irys_types::TxReceipt = serde_json::from_str(&body)?;
        let part = with_chunks.chunk_range.as_ref().ok_or_else(|| {
            eyre::eyre!("publish receipt has no chunk range for {start}..{end}: {body}")
        })?;
        let with_verified =
            verify_tx_receipt_against_anchor(&with_chunks, &publish_anchor, &geometry)?;
        assert_eq!(with_verified, publish_verified);
        let roots =
            irys_types::verify_chunk_range_proof(&with_verified, part, start, end, &geometry)?;
        assert_eq!(roots.roots().len(), usize::try_from(end - start)?);
        for (offset, root) in roots.roots().iter().copied().enumerate() {
            let index = usize::try_from(start)? + offset;
            let expected = tree.chunk_root(u32::try_from(index)?)?;
            assert_eq!(
                root.0,
                *expected.as_bytes(),
                "chunk {index} root does not match the data tree"
            );
            match opened[index] {
                None => opened[index] = Some(root),
                Some(previous) => assert_eq!(previous, root, "chunk {index} root changed"),
            }
        }
    }
    assert!(opened.iter().all(Option::is_some));

    let addr = genesis.get_peer_addr();
    let tx_id = tx.header.id;
    assert_receipt_status(
        addr,
        tx_id,
        &[("chunk_start", "0")],
        reqwest::StatusCode::BAD_REQUEST,
        "chunk_start and chunk_end must both be set",
    )
    .await?;
    assert_receipt_status(
        addr,
        tx_id,
        &[("chunk_end", "1")],
        reqwest::StatusCode::BAD_REQUEST,
        "chunk_start and chunk_end must both be set",
    )
    .await?;
    assert_receipt_status(
        addr,
        tx_id,
        &[("chunk_start", "1"), ("chunk_end", "1")],
        reqwest::StatusCode::BAD_REQUEST,
        "chunk range is empty",
    )
    .await?;
    assert_receipt_status(
        addr,
        tx_id,
        &[("chunk_start", "0"), ("chunk_end", "257")],
        reqwest::StatusCode::BAD_REQUEST,
        "chunk range is longer than 256 chunks",
    )
    .await?;
    assert_receipt_status(
        addr,
        tx_id,
        &[("chunk_start", "3"), ("chunk_end", "4")],
        reqwest::StatusCode::NOT_FOUND,
        "chunk range is past the end of the transaction",
    )
    .await?;

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

async fn assert_receipt_status(
    peer: std::net::SocketAddr,
    tx_id: irys_types::H256,
    query: &[(&str, &str)],
    status: reqwest::StatusCode,
    message: &str,
) -> eyre::Result<()> {
    let (got, body) = receipt_http(peer, tx_id, "publish", query).await?;
    assert_eq!(got, status, "{body}");
    assert!(
        body.contains(message),
        "receipt status {got} body {body} does not contain {message}"
    );
    Ok(())
}

async fn receipt_http_body(
    peer: std::net::SocketAddr,
    tx_id: irys_types::H256,
    ledger: &str,
    chunks: Option<(u32, u32)>,
) -> eyre::Result<String> {
    let mut query = Vec::new();
    let start;
    let end;
    if let Some((chunk_start, chunk_end)) = chunks {
        start = chunk_start.to_string();
        end = chunk_end.to_string();
        query.push(("chunk_start", start.as_str()));
        query.push(("chunk_end", end.as_str()));
    }
    let (status, body) = receipt_http(peer, tx_id, ledger, &query).await?;
    if status != reqwest::StatusCode::OK {
        eyre::bail!("receipt returned {status}: {body}");
    }
    Ok(body)
}

async fn receipt_http(
    peer: std::net::SocketAddr,
    tx_id: irys_types::H256,
    ledger: &str,
    query: &[(&str, &str)],
) -> eyre::Result<(reqwest::StatusCode, String)> {
    let mut url = irys_api_client::peer_base_url(peer)?;
    url.path_segments_mut()
        .map_err(|()| eyre::eyre!("peer URL cannot be a base"))?
        .pop_if_empty()
        .extend(["tx", &tx_id.to_string(), "receipt"]);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("ledger", ledger);
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?
        .get(url)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    Ok((status, body))
}
