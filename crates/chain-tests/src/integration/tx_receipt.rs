//! End-to-end transaction inclusion receipts.

use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{ApiClient as _, ApiClientExt as _, IrysApiClient};
use irys_chain::IrysNodeCtx;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, NodeConfig, ReceiptHeaderOpening, TxRootAnchor, irys::IrysSigner,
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
    Ok(TxRootAnchor {
        block_hash: item.block_hash,
        ledger_id: u32::from(ledger),
        tx_root: ledger_item.tx_root,
        total_chunks: ledger_item.total_chunks,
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
        &submit,
        &submit_header,
        submit_previous,
        chain_id,
        &geometry,
    )?;
    let publish_verified = verify_tx_receipt(
        &publish,
        &publish_header,
        publish_previous,
        chain_id,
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
    // Testing fission is active at timestamp 0, so a mined block is version 2.
    assert!(matches!(publish_header, irys_types::IrysBlockHeader::V2(_)));
    let publish_opening =
        ReceiptHeaderOpening::from_header(&publish_header, DataLedger::Publish, chain_id)?;
    assert_eq!(
        verify_tx_receipt_with_header_opening(
            &publish,
            &publish_opening,
            publish.block_hash,
            &geometry,
        )?,
        publish_verified
    );
    let submit_opening =
        ReceiptHeaderOpening::from_header(&submit_header, DataLedger::Submit, chain_id)?;
    assert_eq!(
        verify_tx_receipt_with_header_opening(
            &submit,
            &submit_opening,
            submit.block_hash,
            &geometry,
        )?,
        submit_verified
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
    assert_eq!(submit_verified.ledger_chunk_offset, submit_previous);
    assert_eq!(publish_verified.ledger_chunk_offset, publish_previous);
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

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}
