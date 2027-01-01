use crate::utils::IrysNodeTest;
use irys_actors::block_validation::poa_is_valid;
use irys_packing::{capacity_single::compute_entropy_chunk, xor_vec_u8_arrays_in_place};
use irys_testing_utils::initialize_tracing;
use irys_types::submodules::StorageSubmodulesConfig;
use irys_types::{
    Base64, DataLedger, DataTransaction, DataTransactionLedger, LedgerChunkOffset, NodeConfig,
    PoaData, TxChunkOffset,
};
use tracing::info;

//==============================================================================
// Proper PoA test
//==============================================================================
// Start a node
// Post enough transactions to add an additional submit ledger slot
// Mine an epoch block to get the submit ledger slots updated
// Create poa's for each of the chunks and validate them
// (this will validate chunks in the first and second submit ledger slot)
#[tokio::test]
async fn multi_slot_poa_test() -> eyre::Result<()> {
    // SAFETY: test code; env var set before other threads spawn.
    unsafe { std::env::set_var("RUST_LOG", "info") };
    initialize_tracing();

    let seconds_to_wait = 20;
    let chunk_size: usize = 32;

    let node_config = NodeConfig::testing().with_consensus(|consensus| {
        consensus.chunk_size = chunk_size as u64;
        consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(3);
        consensus.epoch.num_blocks_in_epoch = 2;
        consensus.num_chunks_in_partition = 6;
        consensus.num_chunks_in_recall_range = 2;
        consensus.entropy_packing_iterations = 1_000;
        consensus.block_migration_depth = 1;
        consensus.match_fission_geometry();
    });

    // 5 submodules: Publish, OneYear, ThirtyDay and two Submit slots.
    let genesis_node = IrysNodeTest::new_genesis(node_config.clone());
    StorageSubmodulesConfig::load_for_test(genesis_node.cfg.base_directory.clone(), 5)?;
    let genesis_node = genesis_node
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.stop_mining();
    let genesis_signer = genesis_node.node_ctx.config.irys_signer();

    // Create a bunch of TX chunks
    let tx_data = vec![
        vec![[0; 32], [1; 32], [2; 32]], // tx0
        vec![[3; 32], [4; 32], [5; 32]], // tx1
        vec![[6; 32], [7; 32], [8; 32]], // tx2
    ];

    // Build a vec of signed data transactions from the chunks
    let mut txs: Vec<DataTransaction> = Vec::new();

    for tx_data_chunks in &tx_data {
        let mut data: Vec<u8> = Vec::new();
        for chunk in tx_data_chunks {
            data.extend_from_slice(chunk);
        }
        let tx = genesis_node
            .create_signed_data_tx(&genesis_signer, data)
            .await
            .expect("to create a signed data tx");
        txs.push(tx);
    }

    // Post the data transactions to fill the submit ledger
    genesis_node.post_data_tx_raw(&txs[0].header).await;
    genesis_node.post_data_tx_raw(&txs[1].header).await;
    genesis_node.post_data_tx_raw(&txs[2].header).await;

    // Mine a block to get the tx stored in the ledger
    let new_block = genesis_node.mine_block().await?;
    info!(
        "new_block:\n{:?}",
        new_block.data_ledgers[DataLedger::Submit]
    );

    let mut sorted_headers = Vec::new();
    let mut sorted_txs = Vec::new();
    for txid in &new_block.data_ledgers[DataLedger::Submit].tx_ids.0 {
        let tx = txs.iter().find(|tx| tx.header.id == *txid).unwrap().clone();
        sorted_headers.push(tx.header.clone());
        sorted_txs.push(tx);
    }

    // Validate the calculated tx_root matches the one in the block
    let (tx_root, tx_path) = DataTransactionLedger::merklize_tx_root(
        DataLedger::Submit.get_id(),
        &sorted_headers,
        chunk_size as u64,
    )?;
    assert_eq!(tx_root, new_block.data_ledgers[DataLedger::Submit].tx_root);

    // Create the new epoch to expand the submit ledger to 2 slots
    let epoch_block = genesis_node.mine_block().await?;
    info!(
        "epoch_block:\n{:?}",
        epoch_block.data_ledgers[DataLedger::Submit]
    );

    genesis_node
        .wait_until_height_confirmed(new_block.height, 20)
        .await?;
    genesis_node
        .wait_until_block_index_height(new_block.height, 20)
        .await?;

    let max_submit_chunk_offset = new_block.data_ledgers[DataLedger::Submit]
        .total_chunks
        .saturating_sub(1);
    genesis_node
        .wait_until_block_bounds_available(
            DataLedger::Submit,
            LedgerChunkOffset::from(max_submit_chunk_offset),
            20,
        )
        .await?;

    // Get the epoch snapshot of the latest block
    let block_tree = genesis_node.node_ctx.block_tree_guard.clone();
    let epoch_snapshot = block_tree
        .read()
        .get_epoch_snapshot(&epoch_block.block_hash)
        .expect("to look up the epoch snapshot");

    // Setup some working variables
    let block_index_guard = &genesis_node.node_ctx.block_index_guard.clone();
    let block_tree_guard = &genesis_node.node_ctx.block_tree_guard.clone();
    let db = &genesis_node.node_ctx.db.clone();
    let num_chunks_in_partition = node_config.consensus_config().num_chunks_in_partition;
    let entropy_packing_iterations = node_config.consensus_config().entropy_packing_iterations;
    let chain_id = node_config.consensus_config().chain_id;

    // Loop though the tx and their chunks validating entropy and data PoAs for each chunk
    for tx_index in 0..3 {
        for chunk_index in 0..3 {
            // Calculate the various chunk offsets
            let ledger_chunk_offset = tx_index as u64 * 3 /*chunks per tx */ + chunk_index as u64;
            let slot_index = (ledger_chunk_offset / num_chunks_in_partition) as usize;
            let partition_chunk_offset =
                (ledger_chunk_offset - (slot_index as u64 * num_chunks_in_partition)) as u32;

            // Lookup the partition assignment and partition_hash for this chunk offset
            let partition_assignments =
                epoch_snapshot.get_partition_assignments(genesis_signer.address());

            // The chunks are in the Submit ledger, so take that ledger's partition for the
            // slot: a PoA must name the ledger its partition is assigned to.
            let pa = partition_assignments
                .iter()
                .find(|pa| {
                    pa.ledger_id == Some(DataLedger::Submit.into())
                        && pa.slot_index == Some(slot_index)
                })
                .expect("to find partition assignment for slot");

            let partition_hash = pa.partition_hash;

            // Create the entropy chunk
            let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
            compute_entropy_chunk(
                genesis_signer.address(),
                partition_chunk_offset as u64,
                partition_hash.into(),
                entropy_packing_iterations,
                chunk_size,
                &mut entropy_chunk,
                chain_id,
            );

            // Get the bytes of the unpacked chunk from the transaction
            let mut poa_chunk = if let Some(data) = &sorted_txs[tx_index].data {
                let data = &data.0; // assuming there's a tuple wrapper
                data[chunk_index * chunk_size
                    ..std::cmp::min((chunk_index + 1) * chunk_size, data.len())]
                    .to_vec()
            } else {
                panic!("cannot retrieve chunk from tx");
            };

            // Create the data chunk
            xor_vec_u8_arrays_in_place(&mut poa_chunk, &entropy_chunk);

            info!("checking partition chunk offset {partition_chunk_offset} as poa");

            // Create a PoA for the entropy chunk
            let entropy_poa = PoaData {
                tx_path: None,
                data_path: None,
                chunk: Some(Base64(entropy_chunk)),
                ledger_id: Some(DataLedger::Submit.into()),
                partition_chunk_offset,
                partition_hash,
            };

            // Validate the entropy chunk PoA. Parent for the hypothetical
            // validating block is `new_block` — its height anchors the PoA
            // pre-check on a parent-deterministic view of the chain.
            poa_is_valid(
                &entropy_poa,
                block_index_guard,
                block_tree_guard,
                db,
                new_block.block_hash,
                new_block.height,
                &epoch_snapshot,
                &node_config.consensus_config(),
                &genesis_signer.address(),
                0,
            )?;

            // Create a PoA for the data chunks
            let data_poa = PoaData {
                tx_path: Some(Base64(tx_path[tx_index].proof.clone())),
                data_path: Some(
                    sorted_txs[tx_index]
                        .chunk_proof(TxChunkOffset::from(u32::try_from(chunk_index).unwrap()))
                        .unwrap(),
                ),
                chunk: Some(Base64(poa_chunk.clone())),
                ledger_id: Some(DataLedger::Submit.into()),
                partition_chunk_offset,
                partition_hash,
            };

            // Validate the data chunk PoA
            poa_is_valid(
                &data_poa,
                block_index_guard,
                block_tree_guard,
                db,
                new_block.block_hash,
                new_block.height,
                &epoch_snapshot,
                &node_config.consensus_config(),
                &genesis_signer.address(),
                0,
            )?;
        }
    }

    // Orderly shutdown
    genesis_node.stop().await;

    Ok(())
}

//==============================================================================
// Regression: data-PoA at the tip validates via block_tree fallback
//==============================================================================
/// Regression test for the `block_tree` fallback that fixes the P0 #2 stall
/// in REVIEW.md — locks in that data-PoA blocks at the tip validate even
/// before the parent is migrated to the `block_index`.
///
/// Prior to the fix, `poa_is_valid`'s data-path required the parent's item
/// to be in the persistent `block_index`, which only contains blocks
/// migrated `block_migration_depth` deep below the canonical tip. With the
/// mainnet default `block_migration_depth = 6`, a block at height `H` only
/// migrates once the canonical tip reaches `H + 6`, so when a child of `H`
/// arrived for pre-validation the lookup `block_index.get_item(H)` returned
/// `None` and the child stalled indefinitely.
///
/// The fix walks the parent chain in `block_tree` when the parent is not
/// yet indexed (the un-migrated window). The config invariant
/// `block_tree_depth > block_migration_depth` guarantees `block_tree`
/// always covers that window.
///
/// Distinct from `multi_slot_poa_test` (above), which forces migration by
/// overriding `block_migration_depth = 1` and explicitly awaiting
/// `wait_until_block_index_height` — masking the at-tip code path.
#[test_log::test(tokio::test)]
async fn data_poa_at_tip_validates_via_block_tree_fallback() -> eyre::Result<()> {
    let seconds_to_wait = 20;
    let chunk_size: usize = 32;

    // Use the mainnet default `block_migration_depth = 6`. This is the whole
    // point of the test — with depth=1 (as in `multi_slot_poa_test`) migration
    // catches up after a couple of blocks, and the at-tip code path that
    // exercises the `block_tree` fallback never fires.
    let node_config = NodeConfig::testing().with_consensus(|consensus| {
        consensus.chunk_size = chunk_size as u64;
        consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(3);
        consensus.epoch.num_blocks_in_epoch = 2;
        consensus.num_chunks_in_partition = 6;
        consensus.num_chunks_in_recall_range = 2;
        consensus.entropy_packing_iterations = 1_000;
        consensus.block_migration_depth = 6;
        consensus.match_fission_geometry();
    });

    let genesis_node = IrysNodeTest::new_genesis(node_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.stop_mining();
    let genesis_signer = genesis_node.node_ctx.config.irys_signer();

    // One tx, three chunks — fits in submit slot 0 (num_chunks_in_partition = 6).
    let tx_chunks = vec![[0_u8; 32], [1_u8; 32], [2_u8; 32]];
    let mut data: Vec<u8> = Vec::new();
    for chunk in &tx_chunks {
        data.extend_from_slice(chunk);
    }

    let tx: DataTransaction = genesis_node
        .create_signed_data_tx(&genesis_signer, data)
        .await
        .expect("to create a signed data tx");

    // Post and mine exactly one block — this is `data_block`, the block whose
    // data-PoA we will validate as the "parent" of a hypothetical child block.
    genesis_node.post_data_tx_raw(&tx.header).await;
    let data_block = genesis_node.mine_block().await?;
    info!(
        "data_block: height={} submit_ledger={:?}",
        data_block.height,
        data_block.data_ledgers[DataLedger::Submit]
    );

    // Confirm the submit ledger contains our tx, and grab its tx-root path.
    let sorted_headers = vec![tx.header.clone()];
    let (tx_root, tx_path) = DataTransactionLedger::merklize_tx_root(
        DataLedger::Submit.get_id(),
        &sorted_headers,
        chunk_size as u64,
    )?;
    assert_eq!(
        tx_root,
        data_block.data_ledgers[DataLedger::Submit].tx_root,
        "submit ledger tx_root must match our single tx"
    );

    // Crucial: do NOT call `wait_until_block_index_height(data_block.height, ...)`
    // here — that would mask the bug by waiting for migration to catch up. With
    // `block_migration_depth = 6` and only one block past genesis (so the tip
    // is height 1), migration needs the tip to reach `1 + 6 = 7` before
    // data_block can be indexed; we deliberately stay well short of that.
    let block_index_guard = genesis_node.node_ctx.block_index_guard.clone();
    assert!(
        block_index_guard
            .read()
            .get_item(data_block.height)
            .is_none(),
        "data_block at height {} must NOT be in the block_index yet \
         (block_migration_depth = 6, tip has not advanced enough to trigger migration); \
         if this assertion fails, the harness migrated faster than expected — \
         re-tune the test rather than weakening the assertion",
        data_block.height
    );

    // Epoch snapshot for data_block (non-epoch block inherits the genesis epoch
    // snapshot since num_blocks_in_epoch = 2 and data_block is at height 1).
    let block_tree = genesis_node.node_ctx.block_tree_guard.clone();
    let epoch_snapshot = block_tree
        .read()
        .get_epoch_snapshot(&data_block.block_hash)
        .expect("to look up the epoch snapshot for data_block");

    // Locate the submit-ledger slot-0 partition assignment for this miner so we
    // can build a PoA against partition_chunk_offset = 0 (the first chunk of
    // the first tx in the submit ledger).
    let partition_assignments = epoch_snapshot.get_partition_assignments(genesis_signer.address());
    let pa = partition_assignments
        .iter()
        .find(|pa| pa.slot_index == Some(0) && pa.ledger_id == Some(DataLedger::Submit.into()))
        .expect("to find submit slot 0 partition assignment");
    let partition_hash = pa.partition_hash;

    // Build the entropy chunk for partition_chunk_offset = 0.
    let num_chunks_in_partition = node_config.consensus_config().num_chunks_in_partition;
    let entropy_packing_iterations = node_config.consensus_config().entropy_packing_iterations;
    let chain_id = node_config.consensus_config().chain_id;
    let partition_chunk_offset: u32 = 0;
    let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
    compute_entropy_chunk(
        genesis_signer.address(),
        partition_chunk_offset as u64,
        partition_hash.into(),
        entropy_packing_iterations,
        chunk_size,
        &mut entropy_chunk,
        chain_id,
    );
    let _ = num_chunks_in_partition; // kept for symmetry with multi_slot_poa_test

    // Pack the first chunk of the first tx (XOR with entropy).
    let mut poa_chunk = tx
        .data
        .as_ref()
        .map(|d| d.0[..chunk_size].to_vec())
        .expect("tx must carry data");
    xor_vec_u8_arrays_in_place(&mut poa_chunk, &entropy_chunk);

    // Construct a data-PoA — all of {tx_path, data_path, ledger_id} must be
    // Some(_) to trigger the data-path branch in `poa_is_valid`.
    let data_poa = PoaData {
        tx_path: Some(Base64(tx_path[0].proof.clone())),
        data_path: Some(tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap()),
        chunk: Some(Base64(poa_chunk)),
        ledger_id: Some(DataLedger::Submit.into()),
        partition_chunk_offset,
        partition_hash,
    };

    // Re-check immediately before the call — this nails down "parent not in
    // index" at the moment of evaluation, ruling out a race where migration
    // ran between the prior assertion and the `poa_is_valid` call.
    assert!(
        block_index_guard
            .read()
            .get_item(data_block.height)
            .is_none(),
        "data_block must still be un-migrated at the moment of poa_is_valid"
    );

    // Call `poa_is_valid` with `parent_height = data_block.height` — i.e. as
    // if we were pre-validating a hypothetical child block built on top of
    // `data_block`. With the fix in place, `poa_is_valid` falls back to
    // `block_tree` (because `block_index.get_item(data_block.height)` is
    // None — asserted twice above) and resolves the bounds from there.
    let result = poa_is_valid(
        &data_poa,
        &block_index_guard,
        &block_tree,
        &genesis_node.node_ctx.db,
        data_block.block_hash,
        data_block.height,
        &epoch_snapshot,
        &node_config.consensus_config(),
        &genesis_signer.address(),
        0,
    );

    result.expect(
        "data-PoA at the tip should validate via block_tree fallback \
         (parent un-migrated; bounds resolved from block_tree)",
    );
    info!(
        "validated data-PoA at tip via block_tree fallback at parent_height={}",
        data_block.height
    );

    // Orderly shutdown
    genesis_node.stop().await;

    Ok(())
}

/// Regression test for MC-022: `skip_vdf = true` (trusted-sync fast track) must
/// still validate PoA in `ValidationService` rather than accepting forged PoAs
/// into the canonical chain.
///
/// Covers:
/// 1. V2 capacity block with forged `chunk_hash` passes `prevalidate_block` but
///    is rejected in full validation (`PoAChunkHashMismatch`) under `skip_vdf = true`.
/// 2. V2 capacity block with forged `solution_hash` passes `prevalidate_block`
///    but is rejected in full validation (`SolutionHashLinkInvalid`) under `skip_vdf = true`.
/// 3. Data PoA with forged chunk/paths under `skip_vdf = true` is rejected by `poa_is_valid`.
/// 4. Genuine valid block under `skip_vdf = true` is still accepted.
#[test_log::test(tokio::test)]
async fn skip_vdf_still_validates_poa() -> eyre::Result<()> {
    use crate::utils::{BlockValidationOutcome, read_block_from_state, solution_context};
    use crate::validation::send_block_and_read_state;
    use irys_actors::{
        BlockProdStrategy as _, ProductionStrategy,
        block_discovery::{BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl},
        block_validation::{PreValidationError, ValidationError},
    };
    use irys_types::{H256, IrysBlockHeader, SealedBlock};
    use std::sync::Arc;

    let mut config = NodeConfig::testing_with_epochs(4);
    config.consensus.get_mut().chunk_size = 32;
    let signer = config.signer();
    let chain_id = config.consensus_config().chain_id;

    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("GENESIS", 20)
        .await;
    node.mine_block().await?;

    let solution = solution_context(&node.node_ctx).await?;
    let prod = ProductionStrategy {
        inner: node.node_ctx.block_producer_inner.clone(),
    };
    let (valid_block, _stats, eth_payload) = prod
        .fully_produce_new_block_without_gossip(&solution)
        .await?
        .ok_or_else(|| eyre::eyre!("expected a valid produced block"))?;

    assert!(
        matches!(valid_block.header().as_ref(), IrysBlockHeader::V2(_))
            && valid_block.header().poa.chunk.is_none()
            && valid_block.header().poa.tx_path.is_none()
            && valid_block.header().poa.data_path.is_none(),
        "test requires a V2 capacity block without an inline chunk"
    );

    node.node_ctx
        .block_pool
        .add_execution_payload_to_cache(eth_payload.block().clone())
        .await
        .expect("execution payload matches header");

    let discovery =
        BlockDiscoveryFacadeImpl::new(node.node_ctx.service_senders.block_discovery.clone());
    let tip_before = node.get_max_difficulty_block().block_hash;

    let reseal = |header: IrysBlockHeader| -> eyre::Result<Arc<SealedBlock>> {
        let mut body = valid_block.to_block_body();
        body.block_hash = header.block_hash;
        Ok(Arc::new(SealedBlock::new(header, body, chain_id)?))
    };

    // 1. V2 capacity block with forged chunk_hash under skip_vdf = true.
    {
        let mut header = (**valid_block.header()).clone();
        header.chunk_hash = H256::repeat_byte(0xAA);
        signer.sign_block_header(&mut header)?;
        let forged = reseal(header)?;

        let event_rx = node
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        discovery
            .handle_block(Arc::clone(&forged), true)
            .await
            .expect("V2 capacity block defers chunk_hash check past prevalidation");
        let outcome =
            read_block_from_state(&node.node_ctx, &forged.header().block_hash, event_rx).await;
        assert!(
            matches!(
                outcome,
                BlockValidationOutcome::Discarded(ValidationError::PreValidation(
                    PreValidationError::PoAChunkHashMismatch { .. }
                ))
            ),
            "forged V2 capacity chunk_hash must be rejected under skip_vdf=true, got {outcome:?}"
        );
        assert_eq!(node.get_max_difficulty_block().block_hash, tip_before);
    }

    // 2. V2 capacity block with forged solution_hash (passing difficulty) under skip_vdf = true.
    {
        let mut header = (**valid_block.header()).clone();
        header.solution_hash = H256::repeat_byte(0xFF);
        signer.sign_block_header(&mut header)?;
        let forged = reseal(header)?;

        let event_rx = node
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        discovery
            .handle_block(Arc::clone(&forged), true)
            .await
            .expect("V2 capacity block defers solution_hash link check past prevalidation");
        let outcome =
            read_block_from_state(&node.node_ctx, &forged.header().block_hash, event_rx).await;
        assert!(
            matches!(
                outcome,
                BlockValidationOutcome::Discarded(ValidationError::PreValidation(
                    PreValidationError::SolutionHashLinkInvalid { .. }
                ))
            ),
            "forged V2 capacity solution_hash must be rejected under skip_vdf=true, got {outcome:?}"
        );
        assert_eq!(node.get_max_difficulty_block().block_hash, tip_before);
    }

    // 3. Data PoA with forged chunk and bogus paths under skip_vdf = true.
    {
        let miner = signer.address();
        let (data_partition, assigned_ledger) = {
            let tree = node.node_ctx.block_tree_guard.read();
            let snapshot = tree
                .get_epoch_snapshot(&valid_block.header().previous_block_hash)
                .expect("parent epoch snapshot");
            let assignment = snapshot
                .partition_assignments
                .data_partitions
                .values()
                .find(|a| a.miner_address == miner)
                .expect("genesis owns a data partition");
            (
                assignment.partition_hash,
                assignment.ledger_id.expect("data partition has a ledger"),
            )
        };
        let chunk_len = usize::try_from(node.node_ctx.config.consensus.chunk_size)?;
        let forged_chunk = vec![0x5A; chunk_len];
        let mut header = (**valid_block.header()).clone();
        header.poa.partition_hash = data_partition;
        header.poa.ledger_id = Some(assigned_ledger);
        header.poa.tx_path = Some(Base64(vec![1]));
        header.poa.data_path = Some(Base64(vec![2]));
        header.poa.chunk = Some(Base64(forged_chunk.clone()));
        header.chunk_hash = H256::from(irys_types::hash_sha256(&forged_chunk));
        let delta = node
            .node_ctx
            .config
            .consensus
            .hardforks
            .delta_for_block(header.timestamp_secs());
        header.solution_hash = irys_types::compute_solution_hash(
            &forged_chunk,
            header.poa.partition_chunk_offset,
            &header.vdf_limiter_info.output,
            delta,
        );
        signer.sign_block_header(&mut header)?;
        let forged_data = reseal(header)?;

        let outcome = send_block_and_read_state(&node.node_ctx, forged_data, true).await?;
        assert!(
            matches!(
                outcome,
                BlockValidationOutcome::Discarded(ValidationError::PreValidation(
                    PreValidationError::PoAChunkOffsetOutOfBlockBounds
                        | PreValidationError::MerkleProofInvalid(_)
                ))
            ),
            "forged data PoA must be rejected under skip_vdf=true, got {outcome:?}"
        );
        assert_eq!(node.get_max_difficulty_block().block_hash, tip_before);
    }

    // 4. Genuine valid block under skip_vdf = true is still accepted.
    {
        let event_rx = node
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        discovery
            .handle_block(Arc::clone(&valid_block), true)
            .await?;
        let outcome =
            read_block_from_state(&node.node_ctx, &valid_block.header().block_hash, event_rx).await;
        assert!(
            matches!(outcome, BlockValidationOutcome::StoredOnNode(_)),
            "valid block must still be accepted under skip_vdf=true, got {outcome:?}"
        );
        assert_eq!(
            node.get_max_difficulty_block().block_hash,
            valid_block.header().block_hash
        );
    }

    node.stop().await;
    Ok(())
}
