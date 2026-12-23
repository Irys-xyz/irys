//! End-to-end transaction inclusion receipts.

use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{ApiClient as _, ApiClientExt as _, IrysApiClient};
use irys_chain::IrysNodeCtx;
use irys_database::db::IrysDatabaseExt as _;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, H256, IrysBlockHeader, NodeConfig, TxReceipt, TxReceiptError, TxReceiptStatus,
    data_tree::{Geometry, TxRootVerifyError},
    irys::IrysSigner,
    verify_tx_receipt,
};
use std::time::Duration;

pub(super) const WAIT_SECONDS: usize = 30;

pub(super) fn receipt_config(
    migration_depth: Option<u32>,
    block_tree_depth: Option<u64>,
) -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|c| {
            c.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            c.num_chunks_in_partition = 8;
            c.num_chunks_in_recall_range = 2;
            if let Some(d) = migration_depth {
                c.block_migration_depth = d;
            }
            if let Some(d) = block_tree_depth {
                c.block_tree_depth = d;
            }
            c.hardforks.frontier.number_of_ingress_proofs_total = 1;
            c.hardforks.cascade = None;
            c.match_fission_geometry();
        })
        .with_genesis_peer_discovery_timeout(1000)
}

pub(super) async fn start_genesis_with_user(
    mut config: NodeConfig,
) -> (IrysNodeTest<IrysNodeCtx>, IrysSigner) {
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);
    let genesis = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", WAIT_SECONDS)
        .await;
    (genesis, user)
}

pub(super) fn ledger_total(header: &IrysBlockHeader, ledger: DataLedger) -> eyre::Result<u64> {
    header
        .data_ledgers
        .iter()
        .find(|e| e.ledger_id == u32::from(ledger))
        .map(|e| e.total_chunks)
        .ok_or_else(|| eyre::eyre!("block {} has no {ledger:?} ledger", header.block_hash()))
}

pub(super) async fn fetch_receipt(
    client: &IrysApiClient,
    node: &IrysNodeTest<IrysNodeCtx>,
    tx_id: H256,
    ledger: DataLedger,
) -> eyre::Result<TxReceipt> {
    client
        .get_tx_receipt(node.get_peer_addr(), tx_id, ledger)
        .await?
        .ok_or_else(|| eyre::eyre!("{ledger:?} receipt missing for {tx_id}"))
}

fn previous_ledger_total(
    node: &IrysNodeTest<IrysNodeCtx>,
    header: &IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<u64> {
    if header.height == 0 {
        return Ok(0);
    }
    ledger_total(
        &node.get_block_by_hash(&header.previous_block_hash)?,
        ledger,
    )
}

async fn wait_for_ledger_block(
    node: &IrysNodeTest<IrysNodeCtx>,
    tx_id: H256,
    ledger: DataLedger,
) -> eyre::Result<IrysBlockHeader> {
    node.future_or_mine_on_timeout(
        node.wait_for_block_containing_tx(tx_id, ledger, WAIT_SECONDS),
        Duration::from_secs(5),
    )
    .await?
}

#[test_log::test(tokio::test)]
async fn slow_heavy_two_node_transaction_receipts_verify() -> eyre::Result<()> {
    initialize_tracing();
    let config = receipt_config(Some(1), None);
    let g = config.consensus_config().data_tree_geometry()?;
    assert_eq!(g, Geometry::TESTING);
    let (genesis, user) = start_genesis_with_user(config).await;
    let peer = IrysNodeTest::new(genesis.testing_peer())
        .start_with_name("PEER")
        .await;

    let cs = usize::try_from(g.chunk_size())?;
    let data: Vec<u8> = (0..(2 * cs + 13)).map(|i| (i % 251) as u8).collect();
    let mut tx = genesis.create_signed_data_tx(&user, data.clone()).await?;
    tx.header.prefix_size = 32;
    tx.header.metadata_format = 1;
    tx = user.sign_transaction(tx)?;
    genesis.post_data_tx_raw(&tx.header).await;

    let submit_block = wait_for_ledger_block(&genesis, tx.header.id, DataLedger::Submit).await?;
    peer.wait_until_height(submit_block.height, WAIT_SECONDS)
        .await?;

    let client = IrysApiClient::default();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    // No chunk is uploaded yet: the two 404 answers must not be mixed up.
    for (ledger, message) in [
        ("submit", "this node does not store a chunk path"),
        ("publish", "not included in the Publish ledger"),
    ] {
        let range = [("chunk_start", "0"), ("chunk_end", "3")];
        let (status, body) =
            receipt_http(&http, genesis.get_peer_addr(), tx.header.id, ledger, &range).await?;
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains(message), "{ledger}: {body}");
    }
    client.upload_chunks(genesis.get_peer_addr(), &tx).await?;
    genesis
        .wait_for_ingress_proofs(vec![tx.header.id], WAIT_SECONDS)
        .await?;
    let publish_block = wait_for_ledger_block(&genesis, tx.header.id, DataLedger::Publish).await?;
    let conf = genesis.mine_block().await?;
    peer.wait_until_height(conf.height, WAIT_SECONDS).await?;
    for h in [submit_block.height, publish_block.height] {
        peer.wait_for_block_in_index(h, false, WAIT_SECONDS).await?;
    }

    let testing_chunks = tx.header.data_size.div_ceil(g.chunk_size());
    let (mut paths, mut roots) = (Vec::new(), Vec::new());
    let mut publish_state = None;
    for ledger in [DataLedger::Submit, DataLedger::Publish] {
        let receipt = fetch_receipt(&client, &genesis, tx.header.id, ledger).await?;
        let header = client
            .get_block_by_hash(peer.get_peer_addr(), receipt.proof.block_hash, false)
            .await?
            .ok_or_else(|| eyre::eyre!("peer has no {ledger:?} header"))?
            .irys;
        // Testing fission is active at timestamp 0, so a mined block is version 2.
        assert!(matches!(header, IrysBlockHeader::V2(_)));
        let prev = previous_ledger_total(&peer, &header, ledger)?;
        let trusted_block_hash = header.block_hash();
        let v = verify_tx_receipt(tx.header.id, ledger, &receipt.proof, trusted_block_hash, &g)?;
        assert_eq!(v.data_root(), tx.header.data_root);
        assert_eq!(v.prefix_size(), 32);
        assert_eq!(v.block_chunk_range(), 0..testing_chunks);
        assert_eq!(v.ledger_chunk_offset(), prev);
        // Single-transaction block has depth 0, so tx_path is 0 bytes.
        let path = receipt.proof.tx_path.as_ref();
        assert_eq!(path.len(), 0);

        // Mainnet's chunk is larger, so leaf width differs and fails root verification.
        let wrong_geo = verify_tx_receipt(
            tx.header.id,
            ledger,
            &receipt.proof,
            trusted_block_hash,
            &Geometry::MAINNET,
        );
        assert_eq!(
            wrong_geo,
            Err(TxReceiptError::TransactionPath(TxRootVerifyError::TxRoot(
                irys_data_tree::TxRootError::RootMismatch
            ))),
            "{wrong_geo:?}"
        );
        paths.push(path.to_vec());
        roots.push(receipt.proof.header_proof.tx_root);
        if ledger == DataLedger::Publish {
            publish_state = Some((trusted_block_hash, v));
        }
    }

    assert_ne!(
        roots[0], roots[1],
        "ledger ID changes entry hash, leaf, and root"
    );

    let (publish_block_hash, publish_verified) = publish_state.expect("publish ledger verified");
    let tree = irys_data_tree::DataTree::from_bytes(g, &data)?;
    let addr = genesis.get_peer_addr();
    let tx_id = tx.header.id;
    let (status, plain) = receipt_http(&http, addr, tx_id, "publish", &[]).await?;
    assert_eq!(status, reqwest::StatusCode::OK, "{plain}");
    assert!(
        !plain.contains("chunkRange"),
        "a receipt with no chunk query must omit chunkRange: {plain}"
    );
    for (start, end) in [(0_u32, 1_u32), (1, 2), (2, 3), (0, 3)] {
        let (s, e) = (start.to_string(), end.to_string());
        let (status, body) = receipt_http(
            &http,
            addr,
            tx_id,
            "publish",
            &[("chunk_start", &s), ("chunk_end", &e)],
        )
        .await?;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        let with_chunks: irys_types::TxReceipt = serde_json::from_str(&body)?;
        let part = with_chunks.chunk_range.as_ref().ok_or_else(|| {
            eyre::eyre!("publish receipt has no chunk range for {start}..{end}: {body}")
        })?;
        let with_verified = verify_tx_receipt(
            tx_id,
            DataLedger::Publish,
            &with_chunks.proof,
            publish_block_hash,
            &g,
        )?;
        assert_eq!(with_verified, publish_verified);
        let roots = irys_types::verify_chunk_range_proof(&with_verified, part, start, end, &g)?;
        let expected: Vec<_> = (start..end)
            .map(|i| irys_types::H256(*tree.chunk_root(i).unwrap().as_bytes()))
            .collect();
        assert_eq!(roots.roots(), expected.as_slice(), "range {start}..{end}");
    }

    let bad = reqwest::StatusCode::BAD_REQUEST;
    let not_found = reqwest::StatusCode::NOT_FOUND;
    for (query, status, message) in [
        (
            &[("chunk_start", "0")][..],
            bad,
            "chunk_start and chunk_end must both be set",
        ),
        (
            &[("chunk_end", "1")],
            bad,
            "chunk_start and chunk_end must both be set",
        ),
        (
            &[("chunk_start", "1"), ("chunk_end", "1")],
            bad,
            "chunk range is empty",
        ),
        (
            &[("chunk_start", "0"), ("chunk_end", "257")],
            bad,
            "chunk range is longer than 256 chunks",
        ),
        (
            &[("chunk_start", "3"), ("chunk_end", "4")],
            not_found,
            "chunk range is past the end of the transaction",
        ),
    ] {
        let (got, body) = receipt_http(&http, addr, tx_id, "publish", query).await?;
        assert_eq!(got, status, "{body}");
        assert!(
            body.contains(message),
            "status {got} body {body} missing {message}"
        );
    }

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

async fn receipt_http(
    client: &reqwest::Client,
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
    let response = client.get(url).send().await?;
    let status = response.status();
    let body = response.text().await?;
    Ok((status, body))
}

/// Covers single-node receipt invariants on one node:
/// 1. An unmigrated canonical block's Submit receipt verifies after pruning the mempool header.
/// 2. A later block's Submit receipt adds the nonzero previous ledger total.
/// 3. Receipt status transitions from `Pending` to `Final` with an unchanged proof.
#[test_log::test(tokio::test)]
async fn slow_heavy_single_node_receipt_lifecycle() -> eyre::Result<()> {
    initialize_tracing();
    // Migration depth 2 and block_tree_depth 3 keep fresh inclusions unmigrated until confirmed
    // while still reaching finality within a few mined blocks.
    let (node, user) = start_genesis_with_user(receipt_config(Some(2), Some(3))).await;
    let g = node.node_ctx.config.data_tree_geometry();
    assert_eq!(g, Geometry::TESTING);
    let client = IrysApiClient::default();

    // 1. Unmigrated Submit receipt verifies without a mempool or DB header.
    let data1 = vec![7_u8; 64];
    let tx1 = node.create_signed_data_tx(&user, data1.clone()).await?;
    node.post_data_tx_raw(&tx1.header).await;
    let b1 = wait_for_ledger_block(&node, tx1.header.id, DataLedger::Submit).await?;
    eyre::ensure!(
        node.node_ctx
            .block_index_guard
            .read()
            .get_item(b1.height)
            .is_none(),
        "block already indexed"
    );
    // The cache holds the path. Prune only the mempool copy; the resident sealed block must suffice before migration.
    node.upload_chunks(&tx1).await?;
    node.node_ctx
        .mempool_guard
        .atomic_state()
        .batch_prune_data_txs(&[(tx1.header.id, tx1.header.anchor)])
        .await?;
    eyre::ensure!(
        !node
            .node_ctx
            .mempool_guard
            .get_data_txs(&[tx1.header.id])
            .await?
            .contains_key(&tx1.header.id)
    );
    let stored = node
        .node_ctx
        .db
        .view_eyre(|tx| irys_database::tx_header_by_txid(tx, &tx1.header.id))?;
    eyre::ensure!(stored.is_none(), "tx header in DB before migration");

    let r1 = fetch_receipt(&client, &node, tx1.header.id, DataLedger::Submit).await?;
    let v1 = verify_tx_receipt(
        tx1.header.id,
        DataLedger::Submit,
        &r1.proof,
        b1.block_hash(),
        &g,
    )?;
    assert_eq!(v1.data_root(), tx1.header.data_root);

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let (status, body) = receipt_http(
        &http,
        node.get_peer_addr(),
        tx1.header.id,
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
        tx1.header.id,
        DataLedger::Submit,
        &with_chunks.proof,
        b1.block_hash(),
        &g,
    )?;
    assert_eq!(range_verified, v1);
    let roots = irys_types::verify_chunk_range_proof(&range_verified, part, 0, 1, &g)?;
    assert_eq!(roots.roots().len(), 1);
    let tree = irys_data_tree::DataTree::from_bytes(g, &data1)?;
    assert_eq!(roots.roots()[0].0, *tree.chunk_root(0)?.as_bytes());
    let first_total = ledger_total(&b1, DataLedger::Submit)?;
    eyre::ensure!(first_total > 0, "first inclusion adds no chunks");

    // 2. Later block receipt adds the nonzero previous ledger total and starts Pending.
    let tx2 = node.create_signed_data_tx(&user, vec![9_u8; 64]).await?;
    node.post_data_tx_raw(&tx2.header).await;
    let b2 = wait_for_ledger_block(&node, tx2.header.id, DataLedger::Submit).await?;
    eyre::ensure!(b2.height > b1.height, "second tx not in later block");
    // Read parent total before finality prunes the parent from the block tree.
    let prev2 = previous_ledger_total(&node, &b2, DataLedger::Submit)?;
    assert_eq!(prev2, first_total);
    assert!(prev2 > 0);

    let pending2 = fetch_receipt(&client, &node, tx2.header.id, DataLedger::Submit).await?;
    assert_eq!(pending2.status, TxReceiptStatus::Pending);
    let v2 = verify_tx_receipt(
        tx2.header.id,
        DataLedger::Submit,
        &pending2.proof,
        b2.block_hash(),
        &g,
    )?;
    let p2 = pending2.proof.tx_path.as_ref();
    eyre::ensure!(
        p2.len().is_multiple_of(40),
        "tx path not 40-byte tx_root steps"
    );
    let expected_chunks = ledger_total(&b2, DataLedger::Submit)? - prev2;
    assert_eq!(v2.block_chunk_range(), 0..expected_chunks);
    assert_eq!(v2.ledger_chunk_offset(), prev2);

    // 3. Receipt becomes Final once stored finalized height reaches the inclusion block.
    let mut finalized =
        irys_domain::forkchoice_markers::stored_finalized_height(&node.node_ctx.db)?;
    for _ in 0..20 {
        if finalized >= b2.height {
            break;
        }
        node.mine_blocks(1).await?;
        finalized = irys_domain::forkchoice_markers::stored_finalized_height(&node.node_ctx.db)?;
    }
    eyre::ensure!(
        finalized >= b2.height,
        "finalized {finalized} < {}",
        b2.height
    );
    let final2 = fetch_receipt(&client, &node, tx2.header.id, DataLedger::Submit).await?;
    assert_eq!(final2.status, TxReceiptStatus::Final);
    assert_eq!(final2.proof, pending2.proof);
    verify_tx_receipt(
        tx2.header.id,
        DataLedger::Submit,
        &final2.proof,
        b2.block_hash(),
        &g,
    )?;

    node.stop().await;
    Ok(())
}

/// The saved leaves, the transaction headers, and a damaged row must all give
/// the same receipt. Only a final block's receipt is cached permanently.
#[test_log::test(tokio::test)]
async fn heavy_receipt_is_the_same_from_saved_leaves_and_from_headers() -> eyre::Result<()> {
    use irys_database::{
        reth_db::transaction::DbTxMut as _, tables::IrysTxRootLeaves,
        tx_root_leaves::tx_root_leaves,
    };

    initialize_tracing();
    let config = receipt_config(Some(2), Some(5));
    let g = config.consensus_config().data_tree_geometry()?;
    let cs = usize::try_from(g.chunk_size())?;
    let (node, user) = start_genesis_with_user(config).await;
    let db = &node.node_ctx.db;

    let mut tx_ids = Vec::new();
    for byte in 1..=3_u8 {
        let tx = node
            .create_signed_data_tx(&user, vec![byte; cs * usize::from(byte)])
            .await?;
        node.post_data_tx_raw(&tx.header).await;
        node.wait_for_mempool(tx.header.id, WAIT_SECONDS).await?;
        tx_ids.push(tx.header.id);
    }
    let block = node.mine_block().await?;
    assert_eq!(
        block.data_ledgers[DataLedger::Submit].tx_ids.len(),
        tx_ids.len(),
        "one block must hold every transaction"
    );

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let peer = node.get_peer_addr();
    let fetch = async |tx_id: H256| -> eyre::Result<(String, TxReceipt)> {
        let mut url = irys_api_client::peer_base_url(peer)?;
        url.path_segments_mut()
            .map_err(|()| eyre::eyre!("peer URL cannot be a base"))?
            .pop_if_empty()
            .extend(["tx", &tx_id.to_string(), "receipt"]);
        url.query_pairs_mut().append_pair("ledger", "submit");
        let response = http.get(url).send().await?.error_for_status()?;
        let cache = response.headers()["cache-control"].to_str()?.to_owned();
        Ok((cache, response.json().await?))
    };

    let mut pending = Vec::new();
    for tx_id in &tx_ids {
        let (cache, receipt) = fetch(*tx_id).await?;
        assert_eq!(cache, "no-cache");
        assert_eq!(receipt.status, TxReceiptStatus::Pending);
        verify_tx_receipt(
            *tx_id,
            DataLedger::Submit,
            &receipt.proof,
            block.block_hash(),
            &g,
        )?;
        pending.push(receipt);
    }

    node.mine_blocks(8).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        while irys_domain::forkchoice_markers::stored_finalized_height(db)? < block.height {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        eyre::Ok(())
    })
    .await??;
    let submit = DataLedger::Submit.get_id();
    let saved = db
        .view_eyre(|tx| tx_root_leaves(tx, &block.block_hash(), submit))?
        .expect("migration saves the leaves");
    assert_eq!(saved.len(), tx_ids.len());

    let check_final = async |source: &str| -> eyre::Result<()> {
        for (tx_id, expected) in tx_ids.iter().zip(&pending) {
            let (cache, receipt) = fetch(*tx_id).await?;
            assert_eq!(cache, "public, max-age=31536000, immutable", "{source}");
            assert_eq!(receipt.status, TxReceiptStatus::Final, "{source}");
            assert_eq!(receipt.proof, expected.proof, "{source}");
        }
        Ok(())
    };
    check_final("saved leaves").await?;

    db.update_eyre(|tx| Ok(tx.put::<IrysTxRootLeaves>(block.block_hash(), vec![0xff; 9])?))?;
    check_final("damaged row").await?;

    let mut wrong = saved;
    wrong[0].leaf_hash[0] ^= 1;
    db.update_eyre(|tx| {
        irys_database::tx_root_leaves::insert_tx_root_leaves(
            tx,
            block.block_hash(),
            &[(submit, wrong)],
        )
    })?;
    check_final("wrong leaf").await?;

    db.update_eyre(|tx| {
        tx.delete::<IrysTxRootLeaves>(block.block_hash(), None)?;
        Ok(())
    })?;
    check_final("no row").await?;

    node.stop().await;
    Ok(())
}
