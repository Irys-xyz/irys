//! Scaled partition-resize transition on actual node services. No data transaction spans slots.
use crate::utils::{IrysNodeTest, TimeMode};
use actix_web::body::MessageBody;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::test::{TestRequest, call_service, read_body_json};
use irys_domain::{ChunkType, EpochSnapshot, StorageModule};
use irys_types::partition_packing::PartitionPacking;
use irys_types::{
    ConsensusConfig, H256, NodeConfig, PartitionChunkOffset, U256, UnixTimestamp,
    VersionDiscriminant as _, hardfork_config::Fission,
};
use rstest::rstest;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Puts genesis 10 s in the past and returns an activation timestamp just after
/// it, so E is the first positive-height epoch block (the path an existing
/// chain takes) and not genesis.
pub(crate) fn activation_after_genesis(c: &mut ConsensusConfig) -> UnixTimestamp {
    let genesis_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after UNIX epoch")
        .as_secs()
        - 10;
    c.genesis.timestamp_millis = u128::from(genesis_secs) * 1000;
    UnixTimestamp::from_secs(genesis_secs + 1)
}

/// Fission from genesis, with the fixed `activation_difficulty` set when
/// `fixed_activation_difficulty`. The fixed case sets one packed partition so
/// the test can compute the derived and legacy genesis difficulties. The fixed
/// value is one below the derived one: it mines as fast, and it differs from
/// both, so the case cannot test the derived path by accident.
fn fission_from_genesis(
    consensus: &mut ConsensusConfig,
    fixed_activation_difficulty: bool,
) -> Option<U256> {
    let mut fission = Fission {
        activation_timestamp: UnixTimestamp::from_secs(0),
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 32,
        minimum_partition_ids: 0,
        // Above the legacy count, so genesis assignments must pack and mine at Fission's.
        entropy_packing_iterations: consensus
            .entropy_packing_iterations
            .checked_mul(2)
            .expect("twice the testing iterations fits in u32"),
        activation_difficulty: None,
    };
    if fixed_activation_difficulty {
        consensus.genesis.initial_packed_partitions = Some(1.0);
        let derived =
            irys_types::calculate_initial_difficulty(consensus, fission.recall_chunks, 1.0)
                .expect("Fission genesis difficulty is valid");
        let legacy = irys_types::calculate_initial_difficulty(
            consensus,
            consensus.num_chunks_in_recall_range,
            1.0,
        )
        .expect("legacy genesis difficulty is valid");
        let fixed = derived - U256::from(1);
        assert_ne!(fixed, legacy);
        fission.activation_difficulty = Some(fixed);
    }
    consensus.hardforks.fission = Some(fission);
    fission.activation_difficulty
}

#[test_log::test(tokio::test)]
async fn heavy_partition_resize_activation_and_restart() -> eyre::Result<()> {
    let mut config = NodeConfig::testing_with_epochs(4);
    let c = config.consensus.get_mut();
    c.num_chunks_in_partition = 20;
    c.num_chunks_in_recall_range = 10;
    c.difficulty_adjustment.difficulty_adjustment_interval = 6;
    c.block_migration_depth = 2;
    c.block_tree_depth = 6;
    c.epoch.submit_ledger_epoch_length = 100;
    let resize = Fission {
        activation_timestamp: activation_after_genesis(c),
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 32,
        minimum_partition_ids: 0,
        entropy_packing_iterations: c.entropy_packing_iterations,
        activation_difficulty: None,
    };
    c.hardforks.fission = Some(resize);
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("RESIZE", 30)
        .await;
    node.mine_blocks(3).await?;
    let parent = node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    let inventory = parent.all_active_partitions.clone();
    assert!(parent.partition_resize.is_none());
    assert_eq!(parent.partition_chunks(), 20);
    let previous = node.get_block_by_height(3).await?;
    assert_eq!(previous.version(), 1);
    let activation = node.mine_block().await?;
    assert_eq!(activation.version(), 1);
    let epoch = node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    let state = epoch
        .partition_resize
        .expect("partition resize activates at height 4");
    assert_eq!(state.activation_height, 4);
    assert_eq!(state.activation_hash, activation.block_hash);
    // E is credited per partition-step: the weight its legacy sibling would get.
    let legacy_weight = irys_types::U256::MAX / (irys_types::U256::MAX - previous.diff);
    assert_eq!(
        activation.cumulative_diff - previous.cumulative_diff,
        legacy_weight
    );
    assert_eq!(
        state.sampling_origin,
        activation.vdf_limiter_info.global_step_number + 1
    );
    assert_eq!(
        &epoch.all_active_partitions[..inventory.len()],
        inventory.as_slice()
    );
    assert!(epoch.all_active_partitions.len() as u64 * 8 >= inventory.len() as u64 * 20);
    for (miner, pledges) in &parent.commitment_state.pledge_commitments {
        let retained = &epoch.commitment_state.pledge_commitments[miner];
        assert_eq!(retained.len(), pledges.len());
        for (before, after) in pledges.iter().zip(retained) {
            assert_eq!(
                (before.id, before.signer, before.partition_hash),
                (after.id, after.signer, after.partition_hash)
            );
        }
    }
    let (normal, _) = irys_types::calculate_difficulty(
        4,
        previous.last_diff_timestamp,
        activation.timestamp,
        previous.diff,
        &parent.config.consensus.difficulty_adjustment,
    );
    assert_eq!(
        activation.diff,
        resize.scaled_activation_difficulty(normal, 10)
    );
    assert_eq!(activation.last_diff_timestamp, activation.timestamp);
    let geometry = epoch.geometry();
    assert_eq!(geometry.partition_chunks, 8);
    assert_eq!(geometry.recall_chunks, 2);
    assert_eq!(state.params.target_ingress_bytes_per_second, 32);
    // The activation block's proof is still checked against the parent geometry.
    irys_actors::block_validation::recall_recall_range_is_valid(
        &activation,
        parent.geometry(),
        &node.node_ctx.block_tree_guard,
        &node.node_ctx.db,
    )
    .await?;
    let child = node.mine_block().await?;
    assert_eq!(child.version(), 2);
    assert!(u64::from(child.poa.partition_chunk_offset) < 8);
    assert_eq!(child.diff, activation.diff);
    assert_eq!(
        child.cumulative_diff - activation.cumulative_diff,
        legacy_weight
    );
    let initial_floor = state.preserved_id_floor;
    node.mine_blocks(7).await?; // E is finalized and later epoch tasks have run.
    let at_six = node.get_block_by_height_from_index(6, false)?;
    assert_eq!(at_six.diff, activation.diff);
    assert_eq!(at_six.last_diff_timestamp, activation.timestamp);
    let at_nine = node.get_block_by_height(9).await?;
    let at_ten = node.get_block_by_height(10).await?;
    let (expected, stats) = irys_types::calculate_difficulty(
        6,
        activation.timestamp,
        at_ten.timestamp,
        at_nine.diff,
        &parent.config.consensus.difficulty_adjustment,
    );
    assert!(stats.is_some());
    assert_eq!(at_ten.diff, expected);
    assert_eq!(at_ten.last_diff_timestamp, at_ten.timestamp);
    // Wait on actual disk truncation, not the earlier logical interval view.
    let module_infos = irys_domain::drive_verdict::startup_storage_module_infos(
        &epoch,
        &node.submodule_paths(),
        node.node_ctx.genesis_hash,
    );
    assert!(
        module_infos.iter().any(|m| !m.submodules.is_empty()),
        "no storage submodule to check truncation on"
    );
    let max_len = geometry.partition_chunks * parent.config.consensus.chunk_size;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let complete = module_infos.iter().all(|m| {
                m.submodules.iter().all(|(_, path)| {
                    let path = node.cfg.base_directory.join(path);
                    path.join("partition_resize.json").exists()
                        && std::fs::metadata(path.join("chunks.dat"))
                            .is_ok_and(|m| m.len() <= max_len)
                })
            });
            if complete {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert_eq!(
        node.node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize
            .unwrap()
            .preserved_id_floor,
        initial_floor
    );
    let restarted = node.stop().await.start().await;
    assert_eq!(
        restarted
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize
            .unwrap()
            .preserved_id_floor,
        initial_floor
    );
    let after_restart = restarted.mine_block().await?;
    assert_eq!(after_restart.version(), 2);
    assert!(u64::from(after_restart.poa.partition_chunk_offset) < 8);
    let stored_pre_fission = restarted.get_block_by_height_from_index(3, true)?;
    assert_eq!(stored_pre_fission.version(), 1);
    assert!(stored_pre_fission.poa.chunk.is_some());
    assert!(stored_pre_fission.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id));
    // A historical entropy proof above the new bound remains reproducible
    // after its original disk suffix is gone. The same offset is invalid for children.
    let mut historical_poa = previous.poa.clone();
    historical_poa.partition_chunk_offset = 19;
    historical_poa.tx_path = None;
    historical_poa.data_path = None;
    let mut entropy = Vec::new();
    irys_packing::capacity_single::compute_entropy_chunk(
        previous.miner_address,
        19,
        historical_poa.partition_hash.into(),
        parent.config.consensus.entropy_packing_iterations,
        parent.config.consensus.chunk_size as usize,
        &mut entropy,
        parent.config.consensus.chain_id,
    );
    historical_poa.chunk = Some(irys_types::Base64::from(entropy));
    let validate = |snapshot: &irys_domain::EpochSnapshot| {
        irys_actors::block_validation::poa_is_valid(
            &historical_poa,
            &restarted.node_ctx.block_index_guard,
            &restarted.node_ctx.block_tree_guard,
            &restarted.node_ctx.db,
            previous.previous_block_hash,
            previous.height - 1,
            snapshot,
            &parent.config.consensus,
            &previous.miner_address,
            previous.height,
        )
    };
    validate(&parent)?;
    assert!(matches!(
        validate(&epoch),
        Err(irys_actors::block_validation::PreValidationError::PoAChunkOffsetOutOfBlockBounds)
    ));

    // Cold sync reconstructs the activation baseline and validates old PoA
    // chunks from block storage, without the original partition tails.
    let peer = IrysNodeTest::new(restarted.testing_peer())
        .start_with_name("RESIZE_REPLAY")
        .await;
    peer.wait_until_height(after_restart.height, 30).await?;
    assert_eq!(
        peer.node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize,
        restarted
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize
    );
    peer.stop().await;

    // One two-chunk transaction at offset zero fits both ledgers' first slots.
    let signer = restarted.cfg.signer();
    let tx = restarted.post_publish_data_tx(&signer, vec![7; 64]).await?;
    restarted.mine_blocks(3).await?;
    restarted.upload_chunks(&tx).await?;
    restarted
        .wait_for_ingress_proofs_no_mining(vec![tx.header.id], 30)
        .await?;
    restarted.mine_blocks(3).await?;
    restarted.wait_for_promotion(&tx.header.id, 15).await?;
    let tip = restarted.get_max_difficulty_block();
    assert_eq!(tip.ledger_total_chunks(irys_types::DataLedger::Submit), 2);
    assert_eq!(tip.ledger_total_chunks(irys_types::DataLedger::Publish), 2);
    restarted.stop().await;
    Ok(())
}

/// Assignments created before Fission activation keep the legacy iteration count.
/// One partition assigned before activation still holds entropy at that count,
/// not at the Fission count. A pledge after activation packs and mines at the
/// Fission count, and the genesis node accepts that block.
#[test_log::test(tokio::test)]
async fn heavy_partition_resize_packs_new_assignments_harder() -> eyre::Result<()> {
    let mut config = NodeConfig::testing_with_epochs(4);
    let peer_signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&peer_signer]);
    let c = config.consensus.get_mut();
    let legacy_iterations = c.entropy_packing_iterations;
    let chunk_size = c.chunk_size as usize;
    let chain_id = c.chain_id;
    let fission_iterations = legacy_iterations
        .checked_mul(2)
        .expect("twice the testing iterations fits in u32");
    c.num_chunks_in_partition = 20;
    c.num_chunks_in_recall_range = 10;
    c.difficulty_adjustment.difficulty_adjustment_interval = 6;
    c.block_migration_depth = 2;
    c.block_tree_depth = 6;
    c.epoch.submit_ledger_epoch_length = 100;
    c.hardforks.fission = Some(Fission {
        activation_timestamp: activation_after_genesis(c),
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 32,
        minimum_partition_ids: 0,
        entropy_packing_iterations: fission_iterations,
        activation_difficulty: None,
    });

    let genesis = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("RESIZE_PACK", 30)
        .await;
    let before = genesis.get_canonical_epoch_snapshot();
    let legacy = PartitionPacking::legacy(&before.config.consensus);
    let fission = PartitionPacking::Sha256Matrix {
        iterations: fission_iterations,
    };
    assert_eq!(
        legacy,
        PartitionPacking::Sha256Matrix {
            iterations: legacy_iterations,
        }
    );
    // The two counts must differ, or a legacy pack would satisfy the Fission assertions.
    assert_ne!(legacy, fission);
    assert!(before.partition_resize.is_none());
    let pre_e = assigned_packings(&before);
    assert!(
        !pre_e.is_empty(),
        "genesis has no partition assignments to keep"
    );
    assert!(
        pre_e.iter().all(|(_, packing)| *packing == legacy),
        "pre-activation assignments are not legacy: {pre_e:?}"
    );

    // Height 4 is E. The tip must move past it before any new pledge.
    genesis.mine_blocks(5).await?;
    let tip_height = genesis.get_canonical_chain_height().await;
    assert!(tip_height > 4, "tip {tip_height} is not past activation");
    let activation = genesis.get_block_by_height(4).await?;
    let activated = genesis.get_canonical_epoch_snapshot();
    let state = activated
        .partition_resize
        .expect("partition resize activates at height 4");
    assert_eq!(state.activation_height, 4);
    assert_eq!(state.activation_hash, activation.block_hash);
    assert_eq!(
        state.params.entropy_packing_iterations, fission_iterations,
        "activation must carry the Fission iteration count"
    );
    assert_assignments_keep(&activated, &pre_e, legacy);
    // Offset 0 is fixed. A mined PoA offset depends on the recall draw.
    // The stored bytes show which count packed this pre-activation partition.
    assert_pre_activation_capacity_entropy(
        &genesis, &activated, &pre_e, legacy, fission, chunk_size, chain_id,
    );
    let partition_chunks = activated.partition_chunks();

    let peer_address = peer_signer.address();
    let peer = IrysNodeTest::new(genesis.testing_peer_with_signer(&peer_signer))
        .start_with_name("RESIZE_PEER")
        .await;
    IrysNodeTest::announce_between(&genesis, &peer).await?;
    peer.wait_until_height(tip_height, 30).await?;

    let epoch_height = genesis.stake_and_pledge_peers(&[&peer], 30).await?;
    assert!(
        epoch_height > 4,
        "assigning epoch {epoch_height} is not after activation"
    );
    let peer_assignments = genesis.get_partition_assignments(peer_address);
    assert_eq!(
        peer_assignments.len(),
        1,
        "one pledge assigns one partition, got {peer_assignments:?}"
    );
    let peer_assignment = peer_assignments[0];
    assert_eq!(peer_assignment.packing, fission);
    assert!(
        !pre_e
            .iter()
            .any(|(hash, _)| *hash == peer_assignment.partition_hash),
        "post-activation pledge reused pre-activation partition {}",
        peer_assignment.partition_hash
    );
    assert_eq!(
        peer.get_partition_assignments(peer_address),
        peer_assignments,
        "peer view of its assignment differs from genesis"
    );
    assert_assignments_keep(&genesis.get_canonical_epoch_snapshot(), &pre_e, legacy);

    let peer_hash = peer_assignment.partition_hash;
    if tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if peer_partition_is_packed(&peer, peer_hash, fission, partition_chunks) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_err()
    {
        eyre::bail!(
            "peer did not pack {peer_hash} at {fission:?}; storage modules {:?}",
            peer_storage_assignments(&peer)
        );
    }
    peer.wait_for_packing(30).await;
    assert!(
        peer_partition_is_packed(&peer, peer_hash, fission, partition_chunks),
        "packing went idle before the Fission partition was fully packed"
    );

    let mined = peer.mine_block().await?;
    assert_eq!(mined.miner_address, peer_address);
    assert_eq!(mined.poa.partition_hash, peer_hash);
    assert!(u64::from(mined.poa.partition_chunk_offset) < partition_chunks);
    // A version 2 capacity header carries no chunk. `chunk_hash` and
    // `solution_hash` still bind the entropy at the Fission iteration count.
    assert_eq!(mined.version(), 2);
    assert!(
        !mined.poa.is_data_poa(),
        "peer block is a data PoA, so the hashes are not capacity entropy"
    );
    assert!(
        mined.poa.chunk.is_none(),
        "version 2 capacity PoA carries a chunk"
    );
    let offset = u64::from(mined.poa.partition_chunk_offset);
    let mut fission_entropy = Vec::new();
    irys_packing::compute_entropy(
        PartitionPacking::Sha256Matrix {
            iterations: fission_iterations,
        },
        peer_address,
        offset,
        mined.poa.partition_hash,
        chunk_size,
        &mut fission_entropy,
        chain_id,
    );
    assert_eq!(
        mined.chunk_hash,
        H256(irys_types::hash_sha256(&fission_entropy)),
        "chunk_hash is not entropy at the Fission iteration count"
    );
    let delta = genesis
        .node_ctx
        .config
        .consensus
        .hardforks
        .delta_for_block(mined.timestamp_secs());
    assert_eq!(
        mined.solution_hash,
        irys_types::compute_solution_hash(
            &fission_entropy,
            mined.poa.partition_chunk_offset,
            &mined.vdf_limiter_info.output,
            delta,
        ),
        "solution_hash is not the Fission entropy link"
    );
    let mut legacy_entropy = Vec::new();
    irys_packing::compute_entropy(
        PartitionPacking::Sha256Matrix {
            iterations: legacy_iterations,
        },
        peer_address,
        offset,
        mined.poa.partition_hash,
        chunk_size,
        &mut legacy_entropy,
        chain_id,
    );
    assert_ne!(
        mined.chunk_hash,
        H256(irys_types::hash_sha256(&legacy_entropy)),
        "chunk_hash matches entropy at the legacy iteration count"
    );

    let canonical_hash = genesis.wait_until_height(mined.height, 30).await?;
    assert_eq!(
        canonical_hash, mined.block_hash,
        "genesis canonical chain did not adopt the peer block"
    );
    let tip = genesis.get_max_difficulty_block();
    assert_eq!(tip.block_hash, mined.block_hash);
    assert_eq!(tip.height, mined.height);

    let app = peer.start_public_api().await;
    let body = get_json(&app, &format!("/v1/ledger/{peer_address}/assignments")).await;
    let rows = body["assignments"].as_array().expect("assignments array");
    let hash_json = serde_json::to_value(peer_hash).expect("partition hash json");
    let row = rows
        .iter()
        .find(|row| row["partition_hash"] == hash_json)
        .unwrap_or_else(|| panic!("ledger response missing partition {peer_hash}: {body}"));
    assert_eq!(
        row["packing"],
        serde_json::json!({
            "format": "sha256Matrix",
            "iterations": fission_iterations,
        })
    );

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn heavy_partition_resize_reorg_selects_branch_activation() -> eyre::Result<()> {
    use crate::utils::wait_for_block_event;
    use irys_actors::block_tree_service::ValidationResult;
    let mut config = NodeConfig::testing_with_epochs(2);
    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);
    let c = config.consensus.get_mut();
    c.num_chunks_in_partition = 20;
    c.num_chunks_in_recall_range = 10;
    c.difficulty_adjustment.difficulty_adjustment_interval = 8;
    c.block_migration_depth = 10;
    c.block_tree_depth = 20;
    c.epoch.submit_ledger_epoch_length = 100;
    // A few above legacy. The same count would hide a restamp of pre-E assignments.
    let fission_iterations = c
        .entropy_packing_iterations
        .checked_add(4)
        .expect("legacy iterations plus 4 fits in u32");
    c.hardforks.fission = Some(Fission {
        activation_timestamp: UnixTimestamp::from_secs(0),
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 32,
        minimum_partition_ids: 0,
        entropy_packing_iterations: fission_iterations,
        activation_difficulty: None,
    });
    let resize = c.hardforks.fission.take().unwrap();
    let genesis = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("RESIZE_FORK", 30)
        .await;
    let peer = genesis.testing_peer_with_assignments(&signer).await?;
    let height = genesis.get_max_difficulty_block().height;
    genesis.mine_blocks((18 - height) as usize).await?;
    peer.wait_until_height(18, 30).await?;
    let persisted_height = genesis.node_ctx.block_index_guard.read().latest_height();
    let activation_timestamp = UnixTimestamp::from_secs(
        genesis
            .get_block_by_height(persisted_height)
            .await?
            .timestamp_secs()
            .as_secs()
            + 1,
    );
    let mut stopped_peer = peer.stop().await;
    let mut stopped_genesis = genesis.stop().await;
    for config in [&mut stopped_genesis.cfg, &mut stopped_peer.cfg] {
        config.consensus.get_mut().hardforks.fission = Some(Fission {
            activation_timestamp,
            ..resize
        });
    }
    let genesis = stopped_genesis.start().await;
    let peer = stopped_peer.start().await;
    assert_eq!(genesis.get_max_difficulty_block().height, persisted_height);
    assert!(persisted_height.is_multiple_of(2));
    let common = genesis.mine_block().await?;
    assert!(common.timestamp_secs() >= activation_timestamp);
    let split_height = common.height;
    peer.wait_until_height(split_height, 30).await?;
    assert!(
        genesis
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize
            .is_none()
    );
    let pre_e = assigned_packings(
        &genesis
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot(),
    );
    genesis.gossip_disable();
    peer.gossip_disable();
    genesis.mine_blocks(2).await?;
    let old = genesis
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot()
        .partition_resize
        .unwrap();
    peer.mine_blocks(3).await?;
    // Normal adjustment can give the branches different weights. Extend only
    // as far as needed to make the alternative strictly heavier.
    for _ in 0..8 {
        if peer.get_max_difficulty_block().cumulative_diff
            > genesis.get_max_difficulty_block().cumulative_diff
        {
            break;
        }
        peer.mine_blocks(1).await?;
    }
    assert!(
        peer.get_max_difficulty_block().cumulative_diff
            > genesis.get_max_difficulty_block().cumulative_diff
    );
    let replacement = peer
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot()
        .partition_resize
        .unwrap();
    assert_ne!(old.activation_hash, replacement.activation_hash);
    let reorg = genesis.wait_for_reorg(60);
    for height in (split_height + 1)..=peer.get_max_difficulty_block().height {
        let header = peer.get_block_by_height(height).await?;
        let sealed = peer
            .node_ctx
            .block_tree_guard
            .read()
            .get_sealed_block(&header.block_hash)
            .unwrap();
        let payload = peer
            .node_ctx
            .block_pool
            .execution_payload_provider
            .get_sealed_block_from_cache(&header.evm_block_hash.0.into())
            .await
            .unwrap();
        genesis
            .node_ctx
            .block_pool
            .execution_payload_provider
            .add_payload_to_cache(payload)
            .await
            .expect("payload body matches its header");
        let mut events = genesis
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        peer.send_block_to_peer(&genesis, sealed).await?;
        wait_for_block_event(&mut events, 60, |event| {
            event.block_hash == header.block_hash
                && matches!(event.validation_result, ValidationResult::Valid)
        })
        .await?;
    }
    reorg.await?;
    assert_eq!(
        genesis
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize,
        Some(replacement)
    );
    let settled = genesis
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    let legacy = PartitionPacking::legacy(&settled.config.consensus);
    let fission = PartitionPacking::Sha256Matrix {
        iterations: fission_iterations,
    };
    assert_ne!(legacy, fission);
    assert!(
        !pre_e.is_empty(),
        "pre-activation snapshot has no assignments"
    );
    assert_assignments_keep(&settled, &pre_e, legacy);
    assert_eq!(settled.active_partition_packing(), fission);
    let child = genesis.mine_block().await?;
    assert!(u64::from(child.poa.partition_chunk_offset) < 8);
    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

/// While activation is pending, data transactions wait in the mempool: the
/// producer leaves them out (validators reject a block carrying them), so E
/// always has empty ledgers and its first child includes the backlog.
#[test_log::test(tokio::test)]
async fn partition_resize_pending_blocks_keep_ledgers_empty() -> eyre::Result<()> {
    let mut config = NodeConfig::testing_with_epochs(4);
    let c = config.consensus.get_mut();
    c.num_chunks_in_partition = 20;
    c.num_chunks_in_recall_range = 10;
    c.epoch.submit_ledger_epoch_length = 100;
    c.hardforks.fission = Some(Fission {
        activation_timestamp: activation_after_genesis(c),
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 32,
        minimum_partition_ids: 0,
        entropy_packing_iterations: c.entropy_packing_iterations,
        activation_difficulty: None,
    });
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("RESIZE_PENDING", 30)
        .await;
    let signer = node.cfg.signer();
    let tx = node.post_publish_data_tx(&signer, vec![7; 64]).await?;
    node.mine_blocks(3).await?;
    for height in 1..=3 {
        let block = node.get_block_by_height(height).await?;
        assert_eq!(
            block.ledger_total_chunks(irys_types::DataLedger::Submit),
            0,
            "height {height} is mined while activation is pending"
        );
    }
    let activation = node.mine_block().await?;
    assert_eq!(activation.height, 4);
    assert!(
        node.node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_resize
            .is_some()
    );
    assert_eq!(
        activation.ledger_total_chunks(irys_types::DataLedger::Submit),
        0
    );
    let child = node.mine_block().await?;
    assert_eq!(child.ledger_total_chunks(irys_types::DataLedger::Submit), 2);
    assert!(
        child.data_ledgers[irys_types::DataLedger::Submit]
            .tx_ids
            .0
            .contains(&tx.header.id)
    );
    node.stop().await;
    Ok(())
}

fn assigned_packings(snapshot: &EpochSnapshot) -> Vec<(H256, PartitionPacking)> {
    snapshot
        .partition_assignments
        .data_partitions
        .values()
        .chain(snapshot.partition_assignments.capacity_partitions.values())
        .map(|assignment| (assignment.partition_hash, assignment.packing))
        .collect()
}

/// Asserts two epoch snapshots hold the same partition pool, assignments and
/// ledger slots.
fn assert_same_partition_state(left: &EpochSnapshot, right: &EpochSnapshot) {
    assert_eq!(left.all_active_partitions, right.all_active_partitions);
    assert_eq!(
        left.partition_assignments.data_partitions,
        right.partition_assignments.data_partitions
    );
    assert_eq!(
        left.partition_assignments.capacity_partitions,
        right.partition_assignments.capacity_partitions
    );
    for ledger in left.ledgers.active_ledgers() {
        let slot_partitions = |snapshot: &EpochSnapshot| -> Vec<Vec<H256>> {
            snapshot
                .ledgers
                .get_slots(ledger)
                .iter()
                .map(|slot| slot.partitions.clone())
                .collect()
        };
        assert_eq!(slot_partitions(left), slot_partitions(right), "{ledger:?}");
    }
}

/// Entropy at offset 0 of one partition assigned before activation.
///
/// Slot fill in this config takes every genesis partition into a data ledger,
/// so a partition with no ledger may not remain. A capacity partition is
/// preferred. Otherwise the lowest pre-activation hash is used. No data has
/// been posted, so offset 0 is still entropy. The hash order keeps the choice
/// stable.
fn assert_pre_activation_capacity_entropy(
    node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    snapshot: &EpochSnapshot,
    pre_activation: &[(H256, PartitionPacking)],
    legacy: PartitionPacking,
    fission: PartitionPacking,
    chunk_size: usize,
    chain_id: u64,
) {
    let modules = node.node_ctx.storage_modules_guard.read();
    let mut held: Vec<_> = modules
        .iter()
        .filter_map(|module| {
            let assignment = module.partition_assignment()?;
            if assignment.packing != legacy {
                return None;
            }
            if !pre_activation
                .iter()
                .any(|(hash, packing)| *hash == assignment.partition_hash && *packing == legacy)
            {
                return None;
            }
            Some((assignment, module))
        })
        .collect();
    assert!(
        !held.is_empty(),
        "genesis stores no pre-activation partition"
    );
    // Capacity (no ledger) first, then the lowest hash.
    held.sort_by_key(|(assignment, _)| (assignment.ledger_id.is_some(), assignment.partition_hash));
    let (assignment, module) = &held[0];
    let hash = assignment.partition_hash;
    let stored = snapshot
        .partition_assignments
        .capacity_partitions
        .get(&hash)
        .or_else(|| snapshot.partition_assignments.data_partitions.get(&hash))
        .unwrap_or_else(|| panic!("pre-activation partition {hash} left the snapshot"));
    assert_eq!(
        stored.packing, legacy,
        "pre-activation partition {hash} no longer has the legacy stamp"
    );

    let offset = PartitionChunkOffset::from(0_u32);
    let read = module
        .read_chunks(irys_types::partition_chunk_offset_ie!(0, 1))
        .unwrap_or_else(|err| panic!("read pre-activation capacity chunk {hash}: {err}"));
    let (bytes, chunk_type) = read
        .get(&offset)
        .unwrap_or_else(|| panic!("pre-activation partition {hash} has no chunk at offset 0"));
    assert_eq!(
        *chunk_type,
        ChunkType::Entropy,
        "pre-activation capacity chunk is not entropy"
    );

    let mut legacy_entropy = Vec::new();
    irys_packing::compute_entropy(
        legacy,
        assignment.miner_address,
        0,
        hash,
        chunk_size,
        &mut legacy_entropy,
        chain_id,
    );
    assert_eq!(
        bytes, &legacy_entropy,
        "pre-activation partition {hash} is not entropy at the legacy count"
    );
    let mut fission_entropy = Vec::new();
    irys_packing::compute_entropy(
        fission,
        assignment.miner_address,
        0,
        hash,
        chunk_size,
        &mut fission_entropy,
        chain_id,
    );
    assert_ne!(
        bytes, &fission_entropy,
        "pre-activation partition {hash} matches entropy at the Fission count"
    );
}

fn assert_assignments_keep(
    snapshot: &EpochSnapshot,
    pre_activation: &[(H256, PartitionPacking)],
    legacy: PartitionPacking,
) {
    for (hash, packing) in pre_activation {
        assert_eq!(*packing, legacy);
        let current = snapshot
            .partition_assignments
            .data_partitions
            .get(hash)
            .or_else(|| snapshot.partition_assignments.capacity_partitions.get(hash))
            .unwrap_or_else(|| panic!("pre-activation partition {hash} is no longer assigned"));
        assert_eq!(
            current.packing, legacy,
            "pre-activation partition {hash} changed packing"
        );
    }
}

fn peer_partition_is_packed(
    peer: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    partition_hash: H256,
    packing: PartitionPacking,
    chunks: u64,
) -> bool {
    let modules = peer.node_ctx.storage_modules_guard.read();
    modules.iter().any(|module| {
        module.partition_assignment().is_some_and(|assignment| {
            assignment.partition_hash == partition_hash && assignment.packing == packing
        }) && entropy_covers_partition(module, chunks)
    })
}

fn peer_storage_assignments(
    peer: &IrysNodeTest<irys_chain::IrysNodeCtx>,
) -> Vec<Option<irys_types::partition::PartitionAssignment>> {
    peer.node_ctx
        .storage_modules_guard
        .read()
        .iter()
        .map(|module| module.partition_assignment())
        .collect()
}

/// Every chunk of the post-activation partition is entropy.
/// A prefix-only pack can miss the offset the miner later recalls.
fn entropy_covers_partition(module: &StorageModule, chunks: u64) -> bool {
    if chunks == 0 {
        return false;
    }
    let mut covered = vec![false; chunks as usize];
    for interval in module.get_intervals(ChunkType::Entropy) {
        let start: u32 = interval.start().into();
        let end: u32 = interval.end().into();
        for offset in start..=end {
            let offset = offset as usize;
            if offset < covered.len() {
                covered[offset] = true;
            }
        }
    }
    covered.iter().all(|packed| *packed)
}

async fn get_json<T, B>(app: &T, uri: &str) -> serde_json::Value
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let req = TestRequest::get().uri(uri).to_request();
    let resp = call_service(app, req).await;
    let status = resp.status();
    assert_eq!(status, StatusCode::OK, "GET {uri} should succeed");
    read_body_json(resp).await
}

/// A new chain on the resized rules from block 0: genesis is E, its activation
/// is final at once (drives get the resize journal at startup), every genesis
/// assignment takes the Fission packing count, its children
/// mine the resized geometry with the genesis difficulty unscaled, data ledgers
/// accept data from block 1, and a restart keeps the activation, pool and assignments.
#[rstest]
#[case::derived(false)]
#[case::fixed(true)]
#[test_log::test(tokio::test)]
async fn heavy_partition_resize_from_genesis_and_restart(
    #[case] fixed_activation_difficulty: bool,
) -> eyre::Result<()> {
    let mut config = NodeConfig::testing_with_epochs(4);
    let c = config.consensus.get_mut();
    c.num_chunks_in_partition = 20;
    c.num_chunks_in_recall_range = 10;
    c.block_migration_depth = 2;
    c.block_tree_depth = 6;
    c.epoch.submit_ledger_epoch_length = 100;
    let activation_difficulty = fission_from_genesis(c, fixed_activation_difficulty);
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("RESIZE_GENESIS", 30)
        .await;
    let genesis = node.get_block_by_height(0).await?;
    if let Some(fixed) = activation_difficulty {
        assert_eq!(genesis.diff, fixed);
    }
    let epoch = node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    let state = epoch.partition_resize.expect("genesis is E");
    assert_eq!(state.activation_height, 0);
    assert_eq!(state.activation_hash, genesis.block_hash);
    assert_eq!(epoch.partition_chunks(), 8);
    let fission = PartitionPacking::Sha256Matrix {
        iterations: state.params.entropy_packing_iterations,
    };
    assert_ne!(fission, PartitionPacking::legacy(&epoch.config.consensus));
    let packings = assigned_packings(&epoch);
    assert!(!packings.is_empty());
    assert!(
        packings.iter().all(|(_, packing)| *packing == fission),
        "genesis assignments are not at the Fission count: {packings:?}"
    );

    // Final at once: every drive has the journal and the resized length
    // before any block is mined.
    let module_infos = irys_domain::drive_verdict::startup_storage_module_infos(
        &epoch,
        &node.submodule_paths(),
        node.node_ctx.genesis_hash,
    );
    assert!(
        module_infos.iter().any(|m| !m.submodules.is_empty()),
        "no storage submodule to check truncation on"
    );
    let max_len = 8 * epoch.config.consensus.chunk_size;
    for module in &module_infos {
        for (_, path) in &module.submodules {
            let path = node.cfg.base_directory.join(path);
            assert!(path.join("partition_resize.json").exists());
            assert!(std::fs::metadata(path.join("chunks.dat"))?.len() <= max_len);
        }
    }

    let signer = node.cfg.signer();
    let tx = node.post_publish_data_tx(&signer, vec![7; 64]).await?;
    let child = node.mine_block().await?;
    assert!(u64::from(child.poa.partition_chunk_offset) < 8);
    assert_eq!(
        child.diff, genesis.diff,
        "genesis difficulty is not rescaled"
    );
    if let Some(fixed) = activation_difficulty {
        assert_eq!(child.diff, fixed);
    }
    assert_eq!(child.ledger_total_chunks(irys_types::DataLedger::Submit), 2);
    assert!(
        child.data_ledgers[irys_types::DataLedger::Submit]
            .tx_ids
            .0
            .contains(&tx.header.id)
    );

    let restarted = node.stop().await.start().await;
    let restarted_epoch = restarted
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert_eq!(restarted_epoch.partition_resize, Some(state));
    assert_same_partition_state(&epoch, &restarted_epoch);
    let after_restart = restarted.mine_block().await?;
    assert!(u64::from(after_restart.poa.partition_chunk_offset) < 8);
    restarted.stop().await;
    Ok(())
}

/// A peer joining a chain whose genesis is E: it rebuilds the same genesis
/// activation, gets the resize journal on its drives at startup, validates the
/// genesis node's resized blocks, mines a block the genesis node accepts, and
/// ends with the same pool and assignments as the genesis node.
#[rstest]
#[case::derived(false)]
#[case::fixed(true)]
#[test_log::test(tokio::test)]
async fn heavy_partition_resize_from_genesis_peer_syncs_and_mines(
    #[case] fixed_activation_difficulty: bool,
) -> eyre::Result<()> {
    let mut config = NodeConfig::testing_with_epochs(4);
    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);
    let c = config.consensus.get_mut();
    c.num_chunks_in_partition = 20;
    c.num_chunks_in_recall_range = 10;
    c.epoch.submit_ledger_epoch_length = 100;
    let activation_difficulty = fission_from_genesis(c, fixed_activation_difficulty);
    let genesis = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("RESIZE_GENESIS_NET", 30)
        .await;
    let genesis_block = genesis.get_block_by_height(0).await?;
    if let Some(fixed) = activation_difficulty {
        assert_eq!(genesis_block.diff, fixed);
    }
    let genesis_resize = genesis
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot()
        .partition_resize
        .expect("genesis is E");
    assert_eq!(genesis_resize.activation_height, 0);

    // Brings the peer through block sync, its pledge and an epoch block.
    let peer = genesis.testing_peer_with_assignments(&signer).await?;
    if let Some(fixed) = activation_difficulty {
        assert_eq!(peer.get_block_by_height(0).await?.diff, fixed);
        assert_eq!(genesis.get_block_by_height(1).await?.diff, fixed);
    }
    let epoch = peer
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert_eq!(epoch.partition_resize, Some(genesis_resize));
    assert_eq!(epoch.partition_chunks(), 8);

    let module_infos = irys_domain::drive_verdict::startup_storage_module_infos(
        &epoch,
        &peer.submodule_paths(),
        peer.node_ctx.genesis_hash,
    );
    assert!(
        module_infos.iter().any(|m| !m.submodules.is_empty()),
        "no storage submodule to check truncation on"
    );
    let max_len = 8 * epoch.config.consensus.chunk_size;
    for module in &module_infos {
        for (_, path) in &module.submodules {
            let path = peer.cfg.base_directory.join(path);
            assert!(path.join("partition_resize.json").exists());
            assert!(std::fs::metadata(path.join("chunks.dat"))?.len() <= max_len);
        }
    }

    let peer_block = peer.mine_block().await?;
    assert_eq!(peer_block.miner_address, signer.address());
    assert!(u64::from(peer_block.poa.partition_chunk_offset) < 8);
    genesis
        .wait_for_block_at_height(peer_block.height, 30)
        .await?;
    assert_eq!(
        genesis
            .get_block_by_height(peer_block.height)
            .await?
            .block_hash,
        peer_block.block_hash
    );

    let genesis_block = genesis.mine_block().await?;
    peer.wait_for_block_at_height(genesis_block.height, 30)
        .await?;
    assert_eq!(
        peer.get_block_by_height(genesis_block.height)
            .await?
            .block_hash,
        genesis_block.block_hash
    );
    // Same tip, so the same epoch block: the peer replayed it to the same state.
    let genesis_epoch = genesis
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    let peer_epoch = peer
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert_eq!(
        peer_epoch.epoch_block.block_hash,
        genesis_epoch.epoch_block.block_hash
    );
    assert_same_partition_state(&genesis_epoch, &peer_epoch);
    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

/// An epoch block mined before `activation_timestamp` does not activate.
/// Its child stays version 1. A sibling mined at or after that timestamp
/// activates, and that sibling's child is version 2. Both epoch blocks are
/// version 1.
///
/// Each sibling is canonical on its own node. Production builds only on the
/// canonical tip, and the later sibling cannot outweigh the earlier branch.
#[test_log::test(tokio::test)]
async fn epoch_sibling_before_activation_keeps_version_1_children() -> eyre::Result<()> {
    let mut config = NodeConfig::testing_with_epochs(2);
    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);
    let activation = {
        let consensus = config.consensus.get_mut();
        consensus.entropy_packing_iterations = 1;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after UNIX epoch")
            .as_secs();
        consensus.genesis.timestamp_millis = u128::from(now.saturating_sub(60)) * 1000;
        let activation = UnixTimestamp::from_secs(now.saturating_add(24 * 60 * 60));
        let fission = consensus
            .hardforks
            .fission
            .as_mut()
            .expect("testing schedules fission");
        fission.activation_timestamp = activation;
        fission.entropy_packing_iterations = 1;
        activation
    };
    let genesis = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("SIBLING", 60)
        .await;
    // The assignment epoch is before activation. Share one more block, then
    // split so the next block on each node is an epoch sibling.
    let peer = genesis.testing_peer_with_assignments(&signer).await?;
    let shared = genesis.mine_block().await?;
    peer.wait_until_height(shared.height, 60).await?;
    assert_eq!(shared.height % 2, 1, "the next block is an epoch");
    genesis.gossip_disable();
    peer.gossip_disable();

    let early = genesis.mine_block().await?;
    assert_eq!(early.height, shared.height + 1);
    assert_eq!(early.previous_block_hash, shared.block_hash);
    assert_eq!(early.version(), 1);
    assert!(early.timestamp_secs() < activation);
    assert!(
        genesis
            .node_ctx
            .block_tree_guard
            .read()
            .get_epoch_snapshot(&early.block_hash)
            .expect("early epoch snapshot")
            .partition_resize
            .is_none()
    );
    let early_child = genesis.mine_block().await?;
    assert_eq!(early_child.previous_block_hash, early.block_hash);
    assert_eq!(early_child.version(), 1);

    genesis.advance_time(Duration::from_secs(24 * 60 * 60 + 120));
    let late = peer.mine_block().await?;
    assert_eq!(late.height, shared.height + 1);
    assert_eq!(late.previous_block_hash, shared.block_hash);
    assert_eq!(late.version(), 1);
    assert!(late.timestamp_secs() >= activation);
    assert!(
        peer.node_ctx
            .block_tree_guard
            .read()
            .get_epoch_snapshot(&late.block_hash)
            .expect("late epoch snapshot")
            .partition_resize
            .is_some()
    );
    let late_child = peer.mine_block().await?;
    assert_eq!(late_child.previous_block_hash, late.block_hash);
    assert_eq!(late_child.version(), 2);

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}
