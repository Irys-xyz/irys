//! End-to-end transaction inclusion receipts.

use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{ApiClient as _, ApiClientExt as _, IrysApiClient};
use irys_chain::IrysNodeCtx;
use irys_database::db::IrysDatabaseExt as _;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, H256, IrysBlockHeader, NodeConfig, ReceiptHeaderOpening, TxReceipt, TxReceiptError,
    TxReceiptStatus, TxRootAnchor,
    data_tree::{Geometry, NotedVerifyError},
    irys::IrysSigner,
    verify_tx_receipt, verify_tx_receipt_against_anchor, verify_tx_receipt_with_header_opening,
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

fn anchor_from_block_index(
    node: &IrysNodeTest<IrysNodeCtx>,
    header: &IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<TxRootAnchor> {
    let idx = node.node_ctx.block_index_guard.read();
    let item = idx
        .get_item(header.height)
        .ok_or_else(|| eyre::eyre!("missing index row {}", header.height))?;
    let entry = item
        .ledgers
        .iter()
        .find(|e| e.ledger == ledger)
        .ok_or_else(|| eyre::eyre!("missing {ledger:?}"))?;
    let previous_total_chunks = header
        .height
        .checked_sub(1)
        .and_then(|h| idx.get_item(h))
        .and_then(|i| i.ledgers.into_iter().find(|e| e.ledger == ledger))
        .map_or(0, |e| e.total_chunks);
    Ok(TxRootAnchor {
        block_hash: item.block_hash,
        ledger_id: u32::from(ledger),
        tx_root: entry.tx_root,
        total_chunks: entry.total_chunks,
        previous_total_chunks,
    })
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
    let mut tx = genesis.create_signed_data_tx(&user, data).await?;
    tx.header.prefix_size = 32;
    tx.header.metadata_format = 1;
    tx = user.sign_transaction(tx)?;
    genesis.post_data_tx_raw(&tx.header).await;

    let submit_block = wait_for_ledger_block(&genesis, tx.header.id, DataLedger::Submit).await?;
    peer.wait_until_height(submit_block.height, WAIT_SECONDS)
        .await?;

    let client = IrysApiClient::default();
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

    let chain_id = peer.node_ctx.config.consensus.chain_id;
    let testing_chunks = tx.header.data_size.div_ceil(g.chunk_size());
    let mainnet_chunks = tx.header.data_size.div_ceil(Geometry::MAINNET.chunk_size());
    let (mut paths, mut roots) = (Vec::new(), Vec::new());
    for ledger in [DataLedger::Submit, DataLedger::Publish] {
        let receipt = fetch_receipt(&client, &genesis, tx.header.id, ledger).await?;
        let header = client
            .get_block_by_hash(peer.get_peer_addr(), receipt.block_hash, true)
            .await?
            .ok_or_else(|| eyre::eyre!("peer has no {ledger:?} header"))?
            .irys;
        let anchor = anchor_from_block_index(&peer, &header, ledger)?;
        let prev = anchor.previous_total_chunks;
        let v = verify_tx_receipt(tx.header.id, ledger, &receipt, &header, prev, chain_id, &g)?;
        assert_eq!(
            verify_tx_receipt_against_anchor(tx.header.id, &receipt, &anchor, &g)?,
            v
        );
        // Testing fission is active at timestamp 0, so a mined block is version 2.
        assert!(matches!(header, IrysBlockHeader::V2(_)));
        let opening = ReceiptHeaderOpening::from_header(&header, ledger, chain_id)?;
        assert_eq!(
            verify_tx_receipt_with_header_opening(
                receipt.tx_id,
                ledger,
                &receipt,
                &opening,
                anchor.block_hash,
                prev,
                &g,
            )?,
            v
        );
        assert_eq!(v.data_root(), tx.header.data_root);
        assert_eq!(v.prefix_size(), 32);
        assert_eq!(v.block_chunk_range(), 0..testing_chunks);
        assert_eq!(v.ledger_chunk_offset(), prev);
        let path = receipt.tx_path.as_ref();
        assert_eq!(path.len(), 40);
        assert_eq!(u64::from_be_bytes(path[32..40].try_into()?), testing_chunks);

        // Mainnet's chunk is larger, so the opened width does not match the entry width.
        let wrong_geo = if ledger == DataLedger::Submit {
            verify_tx_receipt(
                tx.header.id,
                ledger,
                &receipt,
                &header,
                prev,
                chain_id,
                &Geometry::MAINNET,
            )
        } else {
            verify_tx_receipt_against_anchor(tx.header.id, &receipt, &anchor, &Geometry::MAINNET)
        };
        assert!(
            matches!(
                wrong_geo,
                Err(TxReceiptError::TransactionPath(NotedVerifyError::RangeWidthMismatch { expected, actual, .. }))
                    if expected == mainnet_chunks && actual == testing_chunks
            ),
            "{wrong_geo:?}"
        );
        paths.push(path.to_vec());
        roots.push(anchor.tx_root);
    }

    // A one-leaf noted proof contains the entry hash, so Submit and Publish differ.
    assert_ne!(paths[0], paths[1]);
    assert_ne!(
        roots[0], roots[1],
        "ledger ID changes entry hash, leaf, and root"
    );

    peer.stop().await;
    genesis.stop().await;
    Ok(())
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
    let tx1 = node.create_signed_data_tx(&user, vec![7_u8; 64]).await?;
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
    // Prune only the mempool copy; the resident sealed block must suffice before migration.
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

    let chain_id = node.node_ctx.config.consensus.chain_id;
    let r1 = fetch_receipt(&client, &node, tx1.header.id, DataLedger::Submit).await?;
    let prev1 = previous_ledger_total(&node, &b1, DataLedger::Submit)?;
    let v1 = verify_tx_receipt(
        tx1.header.id,
        DataLedger::Submit,
        &r1,
        &b1,
        prev1,
        chain_id,
        &g,
    )?;
    let e1 = b1
        .data_ledgers
        .iter()
        .find(|e| e.ledger_id == u32::from(DataLedger::Submit))
        .unwrap();
    let a1 = TxRootAnchor {
        block_hash: b1.block_hash(),
        ledger_id: u32::from(DataLedger::Submit),
        tx_root: e1.tx_root,
        total_chunks: e1.total_chunks,
        previous_total_chunks: prev1,
    };
    assert_eq!(
        verify_tx_receipt_against_anchor(tx1.header.id, &r1, &a1, &g)?,
        v1
    );
    assert_eq!(v1.data_root(), tx1.header.data_root);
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
        &pending2,
        &b2,
        prev2,
        chain_id,
        &g,
    )?;
    let p2 = pending2.tx_path.as_ref();
    eyre::ensure!(
        p2.len() >= 40 && p2.len().is_multiple_of(40),
        "tx path not 40-byte noted steps"
    );
    // The first noted step is the leaf: entry hash, then the exclusive end.
    let leaf_end = u64::from_be_bytes(p2[32..40].try_into()?);
    assert_eq!(v2.block_chunk_range(), 0..leaf_end);
    assert_eq!(leaf_end, ledger_total(&b2, DataLedger::Submit)? - prev2);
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
    assert_eq!(
        (final2.block_hash, &final2.tx_path),
        (pending2.block_hash, &pending2.tx_path)
    );
    verify_tx_receipt(
        tx2.header.id,
        DataLedger::Submit,
        &final2,
        &b2,
        prev2,
        chain_id,
        &g,
    )?;

    node.stop().await;
    Ok(())
}
