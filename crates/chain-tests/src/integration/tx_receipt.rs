//! End-to-end transaction inclusion receipts.

use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{ApiClient as _, ApiClientExt as _, IrysApiClient};
use irys_chain::IrysNodeCtx;
use irys_database::db::IrysDatabaseExt as _;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, NodeConfig, ReceiptHeaderOpening, TxReceiptError, TxRootAnchor,
    data_tree::{Geometry, NotedVerifyError},
    irys::IrysSigner,
    verify_tx_receipt, verify_tx_receipt_against_anchor, verify_tx_receipt_with_header_opening,
};
use std::time::Duration;

const WAIT_SECONDS: usize = 30;

fn receipt_config() -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.num_chunks_in_partition = 8;
            consensus.num_chunks_in_recall_range = 2;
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
    Ok(TxRootAnchor {
        block_hash: item.block_hash,
        ledger_id: u32::from(ledger),
        tx_root: ledger_item.tx_root,
        total_chunks: ledger_item.total_chunks,
        previous_total_chunks: previous_total_chunks(node, header, ledger),
    })
}

fn previous_total_chunks(
    node: &IrysNodeTest<IrysNodeCtx>,
    header: &irys_types::IrysBlockHeader,
    ledger: DataLedger,
) -> u64 {
    let index = node.node_ctx.block_index_guard.read();
    header
        .height
        .checked_sub(1)
        .and_then(|height| index.get_item(height))
        .and_then(|item| {
            item.ledgers
                .into_iter()
                .find(|entry| entry.ledger == ledger)
        })
        .map_or(0, |entry| entry.total_chunks)
}

#[test_log::test(tokio::test)]
async fn slow_heavy_two_node_transaction_receipts_verify() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = receipt_config();
    let geometry = config.consensus_config().data_tree_geometry()?;
    assert_eq!(geometry, Geometry::TESTING);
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
    let chain_id = peer.node_ctx.config.consensus.chain_id;
    let submit_previous = previous_total_chunks(&peer, &submit_header, DataLedger::Submit);
    let publish_previous = previous_total_chunks(&peer, &publish_header, DataLedger::Publish);
    let submit_verified = verify_tx_receipt(
        tx.header.id,
        DataLedger::Submit,
        &submit,
        &submit_header,
        submit_previous,
        chain_id,
        &geometry,
    )?;
    let publish_verified = verify_tx_receipt(
        tx.header.id,
        DataLedger::Publish,
        &publish,
        &publish_header,
        publish_previous,
        chain_id,
        &geometry,
    )?;
    assert_eq!(
        verify_tx_receipt_against_anchor(tx.header.id, &submit, &submit_anchor, &geometry)?,
        submit_verified
    );
    assert_eq!(
        verify_tx_receipt_against_anchor(tx.header.id, &publish, &publish_anchor, &geometry)?,
        publish_verified
    );
    // Testing fission is active at timestamp 0, so a mined block is version 2.
    assert!(matches!(publish_header, irys_types::IrysBlockHeader::V2(_)));
    let publish_opening =
        ReceiptHeaderOpening::from_header(&publish_header, DataLedger::Publish, chain_id)?;
    assert_eq!(
        verify_tx_receipt_with_header_opening(
            publish.tx_id,
            DataLedger::Publish,
            &publish,
            &publish_opening,
            publish_anchor.block_hash,
            publish_previous,
            &geometry,
        )?,
        publish_verified
    );
    let submit_opening =
        ReceiptHeaderOpening::from_header(&submit_header, DataLedger::Submit, chain_id)?;
    assert_eq!(
        verify_tx_receipt_with_header_opening(
            submit.tx_id,
            DataLedger::Submit,
            &submit,
            &submit_opening,
            submit_anchor.block_hash,
            submit_previous,
            &geometry,
        )?,
        submit_verified
    );
    // Mainnet's chunk is larger, so the opened width is not the entry width.
    let testing_chunks = tx.header.data_size.div_ceil(geometry.chunk_size());
    let mainnet_chunks = tx.header.data_size.div_ceil(Geometry::MAINNET.chunk_size());
    let wrong_width = |result: Result<_, TxReceiptError>| {
        assert!(
            matches!(
                result,
                Err(TxReceiptError::TransactionPath(
                    NotedVerifyError::RangeWidthMismatch {
                        expected,
                        actual,
                        ..
                    }
                )) if expected == mainnet_chunks && actual == testing_chunks
            ),
            "{result:?}"
        );
    };
    wrong_width(verify_tx_receipt(
        tx.header.id,
        DataLedger::Submit,
        &submit,
        &submit_header,
        submit_anchor.previous_total_chunks,
        chain_id,
        &Geometry::MAINNET,
    ));
    wrong_width(verify_tx_receipt_against_anchor(
        tx.header.id,
        &publish,
        &publish_anchor,
        &Geometry::MAINNET,
    ));
    assert_eq!(submit_verified.data_root(), tx.header.data_root);
    assert_eq!(publish_verified.data_root(), tx.header.data_root);
    assert_eq!(submit_verified.prefix_size(), 32);
    assert_eq!(publish_verified.prefix_size(), 32);
    let expected_block_range = 0..tx.header.data_size.div_ceil(geometry.chunk_size());
    assert_eq!(submit_verified.block_chunk_range(), expected_block_range);
    assert_eq!(
        publish_verified.block_chunk_range(),
        submit_verified.block_chunk_range()
    );
    assert_eq!(submit_verified.ledger_chunk_offset(), submit_previous);
    assert_eq!(publish_verified.ledger_chunk_offset(), publish_previous);
    assert_eq!(
        submit_verified.ledger_chunk_offset(),
        submit_anchor.previous_total_chunks
    );
    assert_eq!(
        publish_verified.ledger_chunk_offset(),
        publish_anchor.previous_total_chunks
    );
    let submit_path = submit.tx_path.as_ref();
    let publish_path = publish.tx_path.as_ref();
    // A one-leaf noted proof contains the entry hash, so the ledgers differ.
    assert_ne!(submit_path, publish_path);
    assert_eq!(submit_path.len(), 40);
    assert_eq!(publish_path.len(), 40);
    let chunk_count = tx.header.data_size.div_ceil(geometry.chunk_size());
    assert_eq!(
        u64::from_be_bytes(submit_path[32..40].try_into()?),
        chunk_count
    );
    assert_eq!(
        u64::from_be_bytes(publish_path[32..40].try_into()?),
        chunk_count
    );
    assert_ne!(
        submit_anchor.tx_root, publish_anchor.tx_root,
        "the ledger ID changes the entry hash, the noted leaf, and the root"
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
        let with_verified = verify_tx_receipt_against_anchor(
            tx.header.id,
            &with_chunks,
            &publish_anchor,
            &geometry,
        )?;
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
    for (query, status, message) in [
        (
            &[("chunk_start", "0")][..],
            reqwest::StatusCode::BAD_REQUEST,
            "chunk_start and chunk_end must both be set",
        ),
        (
            &[("chunk_end", "1")],
            reqwest::StatusCode::BAD_REQUEST,
            "chunk_start and chunk_end must both be set",
        ),
        (
            &[("chunk_start", "1"), ("chunk_end", "1")],
            reqwest::StatusCode::BAD_REQUEST,
            "chunk range is empty",
        ),
        (
            &[("chunk_start", "0"), ("chunk_end", "257")],
            reqwest::StatusCode::BAD_REQUEST,
            "chunk range is longer than 256 chunks",
        ),
        (
            &[("chunk_start", "3"), ("chunk_end", "4")],
            reqwest::StatusCode::NOT_FOUND,
            "chunk range is past the end of the transaction",
        ),
    ] {
        assert_receipt_status(addr, tx_id, query, status, message).await?;
    }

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

fn unmigrated_receipt_config() -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.num_chunks_in_partition = 8;
            consensus.num_chunks_in_recall_range = 2;
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
            consensus.hardforks.cascade = None;
            consensus.match_fission_geometry();
        })
        .with_genesis_peer_discovery_timeout(1000)
}

fn ledger_total(header: &irys_types::IrysBlockHeader, ledger: DataLedger) -> eyre::Result<u64> {
    header
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .map(|entry| entry.total_chunks)
        .ok_or_else(|| eyre::eyre!("block {} has no {ledger:?} ledger", header.block_hash()))
}

/// A Submit receipt for a canonical block that has not migrated still verifies
/// after the mempool copy of the header is gone.
#[test_log::test(tokio::test)]
async fn slow_heavy_unmigrated_submit_receipt_verifies_without_mempool_header() -> eyre::Result<()>
{
    initialize_tracing();
    let mut config = unmigrated_receipt_config();
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);

    let node = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", WAIT_SECONDS)
        .await;

    let data = vec![7_u8; 64];
    let tx = node.create_signed_data_tx(&user, data.clone()).await?;
    node.post_data_tx_raw(&tx.header).await;
    let submit_block = wait_for_ledger_block(&node, tx.header.id, DataLedger::Submit).await?;
    eyre::ensure!(
        node.node_ctx
            .block_index_guard
            .read()
            .get_item(submit_block.height)
            .is_none(),
        "inclusion block {} is already in the block index",
        submit_block.height
    );
    // The cache holds the path. The header is still only in the mempool.
    node.upload_chunks(&tx).await?;

    node.node_ctx
        .mempool_guard
        .atomic_state()
        .remove_valid_submit_ledger_tx(&tx.header.id)
        .await;
    let remaining = node
        .node_ctx
        .mempool_guard
        .get_data_txs(&[tx.header.id])
        .await?;
    eyre::ensure!(
        !remaining.contains_key(&tx.header.id),
        "mempool still has the transaction header"
    );
    let stored = node
        .node_ctx
        .db
        .view_eyre(|db_tx| irys_database::tx_header_by_txid(db_tx, &tx.header.id))?;
    eyre::ensure!(
        stored.is_none(),
        "tx header is in the database before the block migrates"
    );

    let client = IrysApiClient::default();
    let receipt = client
        .get_tx_receipt(node.get_peer_addr(), tx.header.id, DataLedger::Submit)
        .await?
        .ok_or_else(|| {
            eyre::eyre!(
                "Submit receipt is missing for an included transaction whose header is not in the mempool"
            )
        })?;
    let previous_total = if submit_block.height == 0 {
        0
    } else {
        let parent = node.get_block_by_hash(&submit_block.previous_block_hash)?;
        ledger_total(&parent, DataLedger::Submit)?
    };
    let geometry = node.node_ctx.config.data_tree_geometry();
    assert_eq!(geometry, Geometry::TESTING);
    let chain_id = node.node_ctx.config.consensus.chain_id;
    let verified = verify_tx_receipt(
        tx.header.id,
        DataLedger::Submit,
        &receipt,
        &submit_block,
        previous_total,
        chain_id,
        &geometry,
    )?;
    let ledger_entry = submit_block
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
        .ok_or_else(|| eyre::eyre!("inclusion block has no Submit ledger"))?;
    assert_eq!(
        verify_tx_receipt_against_anchor(
            tx.header.id,
            &receipt,
            &TxRootAnchor {
                block_hash: submit_block.block_hash(),
                ledger_id: u32::from(DataLedger::Submit),
                tx_root: ledger_entry.tx_root,
                total_chunks: ledger_entry.total_chunks,
                previous_total_chunks: previous_total,
            },
            &geometry,
        )?,
        verified
    );
    assert_eq!(verified.data_root(), tx.header.data_root);

    let (status, body) = receipt_http(
        node.get_peer_addr(),
        tx.header.id,
        "submit",
        &[("chunk_start", "0"), ("chunk_end", "1")],
    )
    .await?;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let with_chunks: irys_types::TxReceipt = serde_json::from_str(&body)?;
    let part = with_chunks
        .chunk_range
        .as_ref()
        .ok_or_else(|| eyre::eyre!("unmigrated submit receipt has no chunk range: {body}"))?;
    let range_verified = verify_tx_receipt(
        tx.header.id,
        DataLedger::Submit,
        &with_chunks,
        &submit_block,
        previous_total,
        chain_id,
        &geometry,
    )?;
    assert_eq!(range_verified, verified);
    let roots = irys_types::verify_chunk_range_proof(&range_verified, part, 0, 1, &geometry)?;
    assert_eq!(roots.roots().len(), 1);
    let tree = irys_data_tree::DataTree::from_bytes(geometry, &data)?;
    assert_eq!(roots.roots()[0].0, *tree.chunk_root(0)?.as_bytes());

    node.stop().await;
    Ok(())
}

/// A fresh inclusion is pending. The same receipt is final once the stored
/// finalized height reaches that block. The proof does not depend on status.
#[test_log::test(tokio::test)]
async fn slow_heavy_receipt_status_is_pending_then_final() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = receipt_config();
    config.consensus.get_mut().block_tree_depth = 3;
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);

    let node = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", WAIT_SECONDS)
        .await;

    let tx = node.create_signed_data_tx(&user, vec![7_u8; 64]).await?;
    node.post_data_tx_raw(&tx.header).await;
    let submit_block = wait_for_ledger_block(&node, tx.header.id, DataLedger::Submit).await?;
    eyre::ensure!(
        submit_block.height > 0,
        "a genesis inclusion is already at the stored finalized height"
    );

    let client = IrysApiClient::default();
    let pending = client
        .get_tx_receipt(node.get_peer_addr(), tx.header.id, DataLedger::Submit)
        .await?
        .ok_or_else(|| eyre::eyre!("Submit receipt is missing for a fresh inclusion"))?;
    assert_eq!(pending.status, irys_types::TxReceiptStatus::Pending);
    // The parent leaves the block tree once finality prunes it. Read the total first.
    let previous_total = if submit_block.height == 0 {
        0
    } else {
        let parent = node.get_block_by_hash(&submit_block.previous_block_hash)?;
        ledger_total(&parent, DataLedger::Submit)?
    };

    let mut finalized =
        irys_domain::forkchoice_markers::stored_finalized_height(&node.node_ctx.db)?;
    for _ in 0..20 {
        if finalized >= submit_block.height {
            break;
        }
        node.mine_blocks(1).await?;
        finalized = irys_domain::forkchoice_markers::stored_finalized_height(&node.node_ctx.db)?;
    }
    eyre::ensure!(
        finalized >= submit_block.height,
        "stored finalized height {finalized} did not reach inclusion height {}",
        submit_block.height
    );

    let final_receipt = client
        .get_tx_receipt(node.get_peer_addr(), tx.header.id, DataLedger::Submit)
        .await?
        .ok_or_else(|| eyre::eyre!("Submit receipt is missing after finality"))?;
    assert_eq!(final_receipt.status, irys_types::TxReceiptStatus::Final);
    assert_eq!(final_receipt.block_hash, pending.block_hash);
    assert_eq!(final_receipt.tx_path, pending.tx_path);

    let geometry = node.node_ctx.config.data_tree_geometry();
    assert_eq!(geometry, Geometry::TESTING);
    let chain_id = node.node_ctx.config.consensus.chain_id;
    verify_tx_receipt(
        tx.header.id,
        DataLedger::Submit,
        &final_receipt,
        &submit_block,
        previous_total,
        chain_id,
        &geometry,
    )?;

    node.stop().await;
    Ok(())
}

/// The second Submit inclusion has a nonzero parent total. The ledger offset
/// is that total plus the block-relative start from the path. A route that
/// drops the previous total cannot return this receipt.
#[test_log::test(tokio::test)]
async fn slow_heavy_later_block_receipt_adds_the_previous_ledger_total() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = receipt_config();
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);

    let node = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", WAIT_SECONDS)
        .await;

    let first_tx = node.create_signed_data_tx(&user, vec![7_u8; 64]).await?;
    node.post_data_tx_raw(&first_tx.header).await;
    let first_block = wait_for_ledger_block(&node, first_tx.header.id, DataLedger::Submit).await?;
    let first_total = ledger_total(&first_block, DataLedger::Submit)?;
    eyre::ensure!(first_total > 0, "the first inclusion adds no chunks");

    let later_tx = node.create_signed_data_tx(&user, vec![9_u8; 64]).await?;
    node.post_data_tx_raw(&later_tx.header).await;
    let later_block = wait_for_ledger_block(&node, later_tx.header.id, DataLedger::Submit).await?;
    eyre::ensure!(
        later_block.height > first_block.height,
        "the second transaction is not in a later block"
    );

    let parent = node.get_block_by_hash(&later_block.previous_block_hash)?;
    let previous_total = ledger_total(&parent, DataLedger::Submit)?;
    assert_eq!(previous_total, first_total);
    assert!(previous_total > 0);

    let client = IrysApiClient::default();
    let receipt = client
        .get_tx_receipt(node.get_peer_addr(), later_tx.header.id, DataLedger::Submit)
        .await?
        .ok_or_else(|| eyre::eyre!("Submit receipt is missing for the later inclusion"))?;
    let geometry = node.node_ctx.config.data_tree_geometry();
    assert_eq!(geometry, Geometry::TESTING);
    let chain_id = node.node_ctx.config.consensus.chain_id;
    let verified = verify_tx_receipt(
        later_tx.header.id,
        DataLedger::Submit,
        &receipt,
        &later_block,
        previous_total,
        chain_id,
        &geometry,
    )?;
    let path = receipt.tx_path.as_ref();
    eyre::ensure!(
        path.len() >= 40 && path.len().is_multiple_of(40),
        "tx path is not a sequence of 40-byte noted steps"
    );
    // The first noted step is the leaf: entry hash, then the exclusive end.
    let proved_leaf_end = u64::from_be_bytes(path[32..40].try_into()?);
    let later_total = ledger_total(&later_block, DataLedger::Submit)?;
    assert_eq!(verified.block_chunk_range().end, proved_leaf_end);
    assert_eq!(proved_leaf_end, later_total - previous_total);
    assert_eq!(verified.block_chunk_range().start, 0);
    assert_eq!(verified.ledger_chunk_offset(), previous_total);

    node.stop().await;
    Ok(())
}
