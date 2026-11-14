use crate::utils::IrysNodeTest;
use irys_actors::{
    block_validation::submit_slot_assignees,
    ingress_proof_copies::{
        SlotRange, required_copy_counts, split_into_copies, touched_slot_ranges,
    },
};
use irys_api_client::ApiClientExt as _;
use irys_chain::IrysNodeCtx;
use irys_config::StorageSubmodulesConfig;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_domain::EpochSnapshot;
use irys_types::{
    DataLedger, DataTransaction, IrysAddress, IrysBlockHeader, LedgerChunkOffset, NodeConfig,
    ReplicaCount,
};
use std::{collections::BTreeSet, sync::Arc};
use tokio::time::{Duration, Instant, sleep};

const SECONDS_TO_WAIT: usize = 40;
const CHUNK_SIZE: usize = 32;
const REQUIRED_COPIES: usize = 2;

struct AssignedCopyNetwork {
    config: NodeConfig,
    genesis_node: IrysNodeTest<IrysNodeCtx>,
    first_peer_node: IrysNodeTest<IrysNodeCtx>,
    second_peer_node: IrysNodeTest<IrysNodeCtx>,
}

impl AssignedCopyNetwork {
    async fn start(required_assigned_copies: u8) -> eyre::Result<Self> {
        let mut config = NodeConfig::testing()
            .with_consensus(|consensus| {
                consensus.chunk_size = CHUNK_SIZE as u64;
                consensus.num_chunks_in_partition = 10;
                consensus.num_partitions_per_slot = ReplicaCount::new(2);
                consensus.hardforks.frontier.number_of_ingress_proofs_total = REQUIRED_COPIES as u8;
                consensus
                    .hardforks
                    .frontier
                    .number_of_ingress_proofs_from_assignees = required_assigned_copies;
                // Keep the re-anchor margin below this test's compressed
                // Submit-slot lifetime. Production has the same ordering at
                // its larger scales, so equal-height range races converge
                // before the placement expires.
                consensus.mempool.ingress_proof_anchor_expiry_depth = 6;
                consensus.block_migration_depth = 1;
                consensus.epoch.num_blocks_in_epoch = 3;
            })
            .with_genesis_peer_discovery_timeout(1000);

        let first_peer_signer = config.new_random_signer();
        let second_peer_signer = config.new_random_signer();
        config.fund_genesis_accounts([&first_peer_signer, &second_peer_signer]);

        let genesis_node = IrysNodeTest::new_genesis(config.clone())
            .start_and_wait_for_packing("ASSIGNED_GENESIS", SECONDS_TO_WAIT)
            .await;
        let first_peer_builder =
            IrysNodeTest::new(genesis_node.testing_peer_with_signer(&first_peer_signer));
        StorageSubmodulesConfig::load_for_test(
            first_peer_builder.temp_dir.path().to_path_buf(),
            8,
        )?;
        let first_peer_node = first_peer_builder.start_with_name("ASSIGNED_PEER_1").await;
        let second_peer_builder =
            IrysNodeTest::new(genesis_node.testing_peer_with_signer(&second_peer_signer));
        StorageSubmodulesConfig::load_for_test(
            second_peer_builder.temp_dir.path().to_path_buf(),
            8,
        )?;
        let second_peer_node = second_peer_builder.start_with_name("ASSIGNED_PEER_2").await;

        genesis_node.mine_block().await?;
        let mut commitment_ids = Vec::new();
        for (node, signer) in [
            (&first_peer_node, &first_peer_signer),
            (&second_peer_node, &second_peer_signer),
        ] {
            commitment_ids.push(node.post_stake_commitment_with_signer(signer).await?.id());
            for _ in 0..8 {
                commitment_ids.push(node.post_pledge_commitment_with_signer(signer).await.id());
            }
        }
        genesis_node
            .wait_for_mempool_commitment_txs(commitment_ids, SECONDS_TO_WAIT)
            .await?;

        let commitment_height = genesis_node.get_canonical_chain_height().await + 1;
        genesis_node.mine_block().await?;
        first_peer_node
            .wait_until_height(commitment_height, SECONDS_TO_WAIT)
            .await?;
        second_peer_node
            .wait_until_height(commitment_height, SECONDS_TO_WAIT)
            .await?;

        genesis_node.mine_until_next_epoch().await?;
        genesis_node.mine_until_next_epoch().await?;
        let assignment_height = genesis_node.get_canonical_chain_height().await;
        first_peer_node
            .wait_until_height(assignment_height, SECONDS_TO_WAIT)
            .await?;
        second_peer_node
            .wait_until_height(assignment_height, SECONDS_TO_WAIT)
            .await?;
        first_peer_node.wait_for_packing(SECONDS_TO_WAIT).await;
        second_peer_node.wait_for_packing(SECONDS_TO_WAIT).await;

        Ok(Self {
            config,
            genesis_node,
            first_peer_node,
            second_peer_node,
        })
    }

    async fn wait_for_peers_at(&self, height: u64) -> eyre::Result<()> {
        self.first_peer_node
            .wait_until_height(height, SECONDS_TO_WAIT)
            .await?;
        self.second_peer_node
            .wait_until_height(height, SECONDS_TO_WAIT)
            .await?;
        Ok(())
    }

    async fn stop(self) {
        self.first_peer_node.stop().await;
        self.second_peer_node.stop().await;
        self.genesis_node.stop().await;
    }
}

fn data_for_chunks(chunk_count: u32, marker: u8) -> Vec<u8> {
    (0..usize::try_from(chunk_count).expect("test chunk count fits usize") * CHUNK_SIZE)
        .map(|offset| marker.wrapping_add((offset % 251) as u8))
        .collect()
}

fn filler_chunks_for_remainder(
    current_submit_total: u64,
    partition_chunks: u64,
    desired_remainder: u64,
) -> u32 {
    let mut filler_chunks = (desired_remainder + partition_chunks
        - current_submit_total % partition_chunks)
        % partition_chunks;
    if filler_chunks == 0 {
        filler_chunks = partition_chunks;
    }
    u32::try_from(filler_chunks).expect("test filler count fits u32")
}

async fn submit_target_across_slot_boundary(
    network: &AssignedCopyNetwork,
    target_chunk_count: u32,
    upload_after_migration: bool,
) -> eyre::Result<(DataTransaction, u64, Arc<EpochSnapshot>)> {
    let epoch_length = network.config.consensus_config().epoch.num_blocks_in_epoch;
    let current_height = network.genesis_node.get_canonical_chain_height().await;
    let alignment_blocks = (epoch_length - (current_height + 2) % epoch_length) % epoch_length;
    if alignment_blocks > 0 {
        network
            .genesis_node
            .mine_blocks(usize::try_from(alignment_blocks)?)
            .await?;
        network
            .wait_for_peers_at(current_height + alignment_blocks)
            .await?;
    }
    let parent = network.genesis_node.get_max_difficulty_block();
    let current_submit_total = parent.ledger_total_chunks(DataLedger::Submit);
    let epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    let partition_chunks = epoch_snapshot.partition_chunks();
    let desired_remainder = partition_chunks / 2;
    let filler_chunk_count =
        filler_chunks_for_remainder(current_submit_total, partition_chunks, desired_remainder);
    let signer = network.config.signer();
    let filler = network
        .genesis_node
        .post_publish_data_tx(&signer, data_for_chunks(filler_chunk_count, 0x31))
        .await?;
    let filler_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(filler_block.height).await?;
    assert!(
        filler_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&filler.header.id),
        "the filler must be included before the target"
    );

    let submit_start_offset = filler_block.ledger_total_chunks(DataLedger::Submit);
    assert_eq!(
        submit_start_offset % partition_chunks,
        desired_remainder,
        "the filler must place the target halfway through a Submit slot"
    );
    let target = network
        .genesis_node
        .post_publish_data_tx(&signer, data_for_chunks(target_chunk_count, 0x73))
        .await?;
    network
        .first_peer_node
        .wait_for_mempool(target.header.id, SECONDS_TO_WAIT)
        .await?;
    network
        .second_peer_node
        .wait_for_mempool(target.header.id, SECONDS_TO_WAIT)
        .await?;

    let submit_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(submit_block.height).await?;
    assert!(
        submit_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&target.header.id),
        "the target must enter Submit before proof generation"
    );
    assert_eq!(
        submit_block.height % epoch_length,
        0,
        "the target's Submit block must activate its touched slots"
    );
    let slot_ranges =
        touched_slot_ranges(submit_start_offset, target_chunk_count, partition_chunks);
    assert!(
        slot_ranges.len() > 1,
        "target [{submit_start_offset}, {}) must straddle a {partition_chunks}-chunk slot boundary",
        submit_start_offset + u64::from(target_chunk_count)
    );

    network.genesis_node.wait_for_packing(SECONDS_TO_WAIT).await;
    network
        .first_peer_node
        .wait_for_packing(SECONDS_TO_WAIT)
        .await;
    network
        .second_peer_node
        .wait_for_packing(SECONDS_TO_WAIT)
        .await;
    let mut assigned_epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    if slot_ranges.iter().any(|range| {
        submit_slot_assignees(&assigned_epoch_snapshot, range.slot_index).len() < REQUIRED_COPIES
    }) {
        // A slot created by this epoch block can temporarily have fewer data
        // partitions than its replica target when capacity must be added in
        // the following snapshot. Advance once before proof generation so the
        // fixture always exercises the configured two assigned copies.
        network.genesis_node.mine_until_next_epoch().await?;
        let backfill_height = network.genesis_node.get_canonical_chain_height().await;
        network.wait_for_peers_at(backfill_height).await?;
        network.genesis_node.wait_for_packing(SECONDS_TO_WAIT).await;
        network
            .first_peer_node
            .wait_for_packing(SECONDS_TO_WAIT)
            .await;
        network
            .second_peer_node
            .wait_for_packing(SECONDS_TO_WAIT)
            .await;
        assigned_epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    }
    for slot_range in &slot_ranges {
        assert_eq!(
            submit_slot_assignees(&assigned_epoch_snapshot, slot_range.slot_index).len(),
            REQUIRED_COPIES,
            "every touched Submit slot must reach the configured replica count before proof generation"
        );
    }
    if !upload_after_migration {
        network.genesis_node.upload_chunks(&target).await?;
    }
    let migration_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(migration_block.height).await?;
    assert!(
        !migration_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&target.header.id),
        "whole-range proofs generated before migration must not satisfy assigned copies"
    );
    if upload_after_migration {
        network.genesis_node.upload_chunks(&target).await?;
    }
    wait_for_assigned_storage(
        &[
            &network.genesis_node,
            &network.first_peer_node,
            &network.second_peer_node,
        ],
        submit_start_offset,
        &slot_ranges,
        &assigned_epoch_snapshot,
    )
    .await?;
    // The index migration wakes both the body worker and the cache restore
    // sweep. The sweep may run first, so advance once after durable storage
    // is observable to give the next migrated block a chance to restore the
    // assigned ranges.
    let restore_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(restore_block.height).await?;
    assert!(
        !restore_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&target.header.id),
        "the target must not promote before assigned range proofs are restored"
    );

    Ok((target, submit_start_offset, assigned_epoch_snapshot))
}

async fn wait_for_assigned_storage(
    available_nodes: &[&IrysNodeTest<IrysNodeCtx>],
    submit_start_offset: u64,
    slot_ranges: &[SlotRange],
    epoch_snapshot: &EpochSnapshot,
) -> eyre::Result<()> {
    for slot_range in slot_ranges {
        let assigned_nodes = submit_slot_assignees(epoch_snapshot, slot_range.slot_index)
            .into_iter()
            .filter_map(|assignee| {
                available_nodes
                    .iter()
                    .copied()
                    .find(|node| node.node_ctx.config.irys_signer().address() == assignee)
            })
            .collect::<Vec<_>>();
        assert!(
            !assigned_nodes.is_empty(),
            "each slot must have an assignee following the tested branch"
        );
        for node in assigned_nodes {
            for tx_offset in slot_range.chunk_start..slot_range.chunk_end {
                node.wait_for_chunk_in_storage(
                    DataLedger::Submit,
                    LedgerChunkOffset::from(submit_start_offset + u64::from(tx_offset)),
                    SECONDS_TO_WAIT,
                )
                .await?;
            }
        }
    }
    Ok(())
}

async fn wait_for_required_copies(
    node: &IrysNodeTest<IrysNodeCtx>,
    target: &DataTransaction,
) -> eyre::Result<()> {
    if let Err(error) = node
        .wait_for_multiple_ingress_proofs_no_mining(
            vec![target.header.id],
            REQUIRED_COPIES,
            SECONDS_TO_WAIT,
        )
        .await
    {
        let data_commitment = target
            .header
            .data_commitment(&node.node_ctx.config.data_tree_geometry());
        let proofs = node.node_ctx.db.view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_commitment(tx, data_commitment)
        })?;
        eyre::bail!(
            "{error}; cached proofs: {:?}",
            proofs
                .into_iter()
                .map(|(_, compact)| (
                    compact.address,
                    compact.proof.chunk_start,
                    compact.proof.chunk_end
                ))
                .collect::<Vec<_>>()
        );
    }
    let deadline = Instant::now() + Duration::from_secs(SECONDS_TO_WAIT as u64);
    loop {
        let status = node
            .get_api_client()
            .get_ingress_status(node.get_peer_addr(), target.header.id)
            .await?
            .expect("submitted transaction has ingress status");
        let coverage = status
            .coverage
            .expect("a canonical Submit transaction reports coverage");
        if coverage.lowest_chunk_coverage >= coverage.required {
            return Ok(());
        }
        if Instant::now() >= deadline {
            eyre::bail!("ingress-status did not report enough coverage: {coverage:?}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

fn assert_promoted_tx_proofs(
    network: &AssignedCopyNetwork,
    promotion_block: &IrysBlockHeader,
    target: &DataTransaction,
    submit_start_offset: u64,
    required_assigned_copies: usize,
    expect_fragmented_unassigned_copy: bool,
) -> eyre::Result<()> {
    let publish_ledger = &promotion_block.data_ledgers[DataLedger::Publish];
    assert_eq!(
        publish_ledger.tx_ids.as_slice(),
        [target.header.id],
        "the promotion block must publish the target"
    );
    assert_eq!(
        publish_ledger.required_proof_count,
        Some(REQUIRED_COPIES as u8)
    );
    let proofs = &publish_ledger
        .proofs
        .as_ref()
        .expect("the Publish ledger carries ingress proofs")
        .0;
    let partition_chunks = network
        .genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&promotion_block.previous_block_hash)
        .expect("promotion parent has an epoch snapshot")
        .partition_chunks();
    let decoded = split_into_copies(
        proofs,
        &[(
            target.header.id,
            target.header.data_tree_root,
            target.header.data_size,
        )],
        REQUIRED_COPIES,
        |_| {
            usize::from(
                network
                    .config
                    .consensus_config()
                    .hardforks
                    .frontier
                    .max_ingress_proofs_per_commitment,
            )
        },
        network.config.consensus_config().chunk_size,
    )?;
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].copies.len(), REQUIRED_COPIES);

    let chunk_count = network
        .config
        .consensus_config()
        .data_tree_geometry()?
        .chunk_count(target.header.data_size)?;
    let slot_ranges = touched_slot_ranges(submit_start_offset, chunk_count, partition_chunks);
    assert!(
        slot_ranges.len() > 1,
        "the promoted transaction must still straddle Submit slots"
    );
    let parent_epoch_snapshot = network
        .genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&promotion_block.previous_block_hash)
        .expect("promotion parent has an epoch snapshot");
    for copy in decoded[0].copies.iter().take(required_assigned_copies) {
        assert_eq!(copy.proof_indices.len(), slot_ranges.len());
        for (&proof_index, slot_range) in copy.proof_indices.iter().zip(&slot_ranges) {
            let proof = &decoded[0].proofs[proof_index];
            assert_eq!(
                (proof.chunk_start, proof.chunk_end),
                (slot_range.chunk_start, slot_range.chunk_end),
                "each assigned proof must equal its touched slot range"
            );
            let signer = proof.recover_signer()?;
            assert!(
                submit_slot_assignees(&parent_epoch_snapshot, slot_range.slot_index)
                    .contains(&signer),
                "assigned proof signer {signer} must own Submit slot {}",
                slot_range.slot_index
            );
        }
    }

    if expect_fragmented_unassigned_copy {
        let unassigned_copy = &decoded[0].copies[required_assigned_copies];
        assert!(
            unassigned_copy.proof_indices.len() > 1,
            "the unassigned copy must be assembled from partial proofs"
        );
        let unassigned_proofs = unassigned_copy
            .proof_indices
            .iter()
            .map(|&proof_index| &decoded[0].proofs[proof_index])
            .collect::<Vec<_>>();
        assert_eq!(
            unassigned_proofs
                .first()
                .expect("copy is nonempty")
                .chunk_start,
            0
        );
        assert_eq!(
            unassigned_proofs
                .last()
                .expect("copy is nonempty")
                .chunk_end,
            chunk_count
        );
    }

    Ok(())
}

async fn wait_for_cached_assigned_slot_proofs(
    network: &AssignedCopyNetwork,
    nodes: &[&IrysNodeTest<IrysNodeCtx>],
    target: &DataTransaction,
    submit_start_offset: u64,
    epoch_snapshot: &EpochSnapshot,
    minimum_signers_per_slot: usize,
    minimum_completed_slots: usize,
) -> eyre::Result<Vec<(u32, u32)>> {
    let chunk_count = network
        .config
        .consensus_config()
        .data_tree_geometry()?
        .chunk_count(target.header.data_size)?;
    let slot_ranges = touched_slot_ranges(
        submit_start_offset,
        chunk_count,
        epoch_snapshot.partition_chunks(),
    );
    let data_commitment = target
        .header
        .data_commitment(&network.config.consensus_config().data_tree_geometry()?);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut cached = Vec::new();
        for node in nodes {
            cached.extend(node.node_ctx.db.view_cache_eyre(|read_tx| {
                irys_database::ingress_proofs_by_commitment(read_tx, data_commitment)
            })?);
        }
        let cached = cached
            .into_iter()
            .filter_map(|entry| {
                match irys_actors::anchor_validation::get_anchor_height(
                    &network.genesis_node.node_ctx.block_tree_guard,
                    &network.genesis_node.node_ctx.db,
                    entry.1.proof.anchor,
                    true,
                ) {
                    Ok(Some(_)) => Some(Ok(entry)),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .collect::<eyre::Result<Vec<_>>>()?;
        let missing = slot_ranges
            .iter()
            .filter_map(|slot_range| {
                let assignees = submit_slot_assignees(epoch_snapshot, slot_range.slot_index);
                let signers = cached
                    .iter()
                    .filter_map(|(_, cached)| {
                        ((cached.proof.chunk_start, cached.proof.chunk_end)
                            == (slot_range.chunk_start, slot_range.chunk_end))
                            .then_some(cached.address)
                    })
                    .filter(|signer| assignees.contains(signer))
                    .collect::<BTreeSet<IrysAddress>>();
                (signers.len() < minimum_signers_per_slot)
                    .then_some((slot_range.slot_index, signers))
            })
            .collect::<Vec<_>>();
        if slot_ranges.len() - missing.len() >= minimum_completed_slots {
            break;
        }
        if Instant::now() >= deadline {
            let mut node_proofs = Vec::new();
            for node in [
                &network.genesis_node,
                &network.first_peer_node,
                &network.second_peer_node,
            ] {
                let address = node.node_ctx.config.irys_signer().address();
                let proofs = node.node_ctx.db.view_cache_eyre(|read_tx| {
                    irys_database::ingress_proofs_by_commitment(read_tx, data_commitment)
                })?;
                node_proofs.push((
                    address,
                    proofs
                        .into_iter()
                        .map(|(_, cached)| {
                            (
                                cached.address,
                                cached.proof.chunk_start,
                                cached.proof.chunk_end,
                                cached.proof.anchor,
                            )
                        })
                        .collect::<Vec<_>>(),
                ));
            }
            eyre::bail!(
                "timed out waiting for {minimum_completed_slots} slot(s) with {minimum_signers_per_slot} assigned proof signer(s); missing {missing:?}; node proofs {node_proofs:?}"
            );
        }
        sleep(Duration::from_millis(100)).await;
    }
    Ok(slot_ranges
        .iter()
        .map(|range| (range.chunk_start, range.chunk_end))
        .collect())
}

async fn promote_straddling_target(
    target_chunk_count: u32,
    expected_slot_count: usize,
    configured_assigned_copies: usize,
    expect_fragmented_unassigned_copy: bool,
    upload_after_migration: bool,
) -> eyre::Result<()> {
    let network = AssignedCopyNetwork::start(configured_assigned_copies as u8).await?;
    let (target, submit_start_offset, assigned_epoch_snapshot) =
        submit_target_across_slot_boundary(&network, target_chunk_count, upload_after_migration)
            .await?;
    let partition_chunks = network
        .genesis_node
        .get_canonical_epoch_snapshot()
        .partition_chunks();
    let slot_ranges =
        touched_slot_ranges(submit_start_offset, target_chunk_count, partition_chunks);
    assert_eq!(
        slot_ranges.len(),
        expected_slot_count,
        "the filler must give the intended number of touched slots"
    );
    let slot_assignees = slot_ranges
        .iter()
        .map(|range| submit_slot_assignees(&assigned_epoch_snapshot, range.slot_index))
        .collect::<Vec<_>>();
    let required_assigned_copies = required_copy_counts(
        REQUIRED_COPIES,
        configured_assigned_copies,
        &slot_assignees,
        usize::from(
            network
                .config
                .consensus_config()
                .hardforks
                .frontier
                .max_ingress_proofs_per_commitment,
        ),
    )
    .required_assigned_copies;
    assert_eq!(
        required_assigned_copies, configured_assigned_copies,
        "the strengthened fixture must not clamp away an assigned copy"
    );
    wait_for_required_copies(&network.genesis_node, &target).await?;

    let promotion_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(promotion_block.height).await?;
    network
        .genesis_node
        .wait_for_promotion(&target.header.id, SECONDS_TO_WAIT)
        .await?;
    assert_promoted_tx_proofs(
        &network,
        &promotion_block,
        &target,
        submit_start_offset,
        required_assigned_copies,
        expect_fragmented_unassigned_copy,
    )?;

    network.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn heavy_two_slot_tx_promotes_with_assigned_copies() -> eyre::Result<()> {
    promote_straddling_target(15, 2, 2, false, false).await
}

#[test_log::test(tokio::test)]
async fn heavy_three_slot_tx_promotes() -> eyre::Result<()> {
    promote_straddling_target(25, 3, 2, false, false).await
}

#[test_log::test(tokio::test)]
async fn heavy_unassigned_fragments_complete_a_copy() -> eyre::Result<()> {
    // Placement must be canonical before chunk ingestion so every miner that
    // owns a touched slot generates only that slot's partial range. Otherwise
    // a provisional whole-root proof can satisfy the unassigned copy by itself.
    promote_straddling_target(15, 2, 1, true, true).await
}

#[test_log::test(tokio::test)]
async fn slow_heavy_reorg_moving_the_submit_offset_re_signs_assigned_proofs() -> eyre::Result<()> {
    let network = AssignedCopyNetwork::start(2).await?;
    let epoch_length = network.config.consensus_config().epoch.num_blocks_in_epoch;
    let initial_height = network.genesis_node.get_canonical_chain_height().await;
    let alignment_blocks = (epoch_length - (initial_height + 2) % epoch_length) % epoch_length;
    if alignment_blocks > 0 {
        network
            .genesis_node
            .mine_blocks(usize::try_from(alignment_blocks)?)
            .await?;
        network
            .wait_for_peers_at(initial_height + alignment_blocks)
            .await?;
    }
    let common_parent = network.genesis_node.get_max_difficulty_block();
    let current_submit_total = common_parent.ledger_total_chunks(DataLedger::Submit);
    let epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    let partition_chunks = epoch_snapshot.partition_chunks();
    let old_filler_chunk_count =
        filler_chunks_for_remainder(current_submit_total, partition_chunks, partition_chunks / 2);
    let new_filler_chunk_count =
        filler_chunks_for_remainder(current_submit_total, partition_chunks, 2);
    assert_ne!(old_filler_chunk_count, new_filler_chunk_count);

    let signer = network.config.signer();
    let target = network
        .genesis_node
        .create_signed_data_tx(&signer, data_for_chunks(15, 0xa4))
        .await?;
    let old_filler = network
        .genesis_node
        .create_signed_data_tx(&signer, data_for_chunks(old_filler_chunk_count, 0x14))
        .await?;
    let new_filler = network
        .genesis_node
        .create_signed_data_tx(&signer, data_for_chunks(new_filler_chunk_count, 0x24))
        .await?;

    network.first_peer_node.gossip_disable();
    network
        .first_peer_node
        .ingest_data_tx(new_filler.header.clone())
        .await?;
    let (new_filler_block, _, _) = network.first_peer_node.mine_block_without_gossip().await?;
    let new_submit_start_offset = new_filler_block.ledger_total_chunks(DataLedger::Submit);
    assert_eq!(new_submit_start_offset % partition_chunks, 2);
    network
        .first_peer_node
        .ingest_data_tx(target.header.clone())
        .await?;
    let (new_submit_block, _, _) = network.first_peer_node.mine_block_without_gossip().await?;
    assert!(
        new_submit_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&target.header.id)
    );
    assert_eq!(new_submit_block.height % epoch_length, 0);
    let mut winning_blocks = vec![new_filler_block, Arc::clone(&new_submit_block)];
    network
        .first_peer_node
        .wait_for_packing(SECONDS_TO_WAIT)
        .await;
    network.first_peer_node.upload_chunks(&target).await?;

    network
        .genesis_node
        .ingest_data_tx(old_filler.header.clone())
        .await?;
    let old_filler_block = network.genesis_node.mine_block().await?;
    network
        .second_peer_node
        .wait_until_height(old_filler_block.height, SECONDS_TO_WAIT)
        .await?;
    let old_submit_start_offset = old_filler_block.ledger_total_chunks(DataLedger::Submit);
    assert_eq!(
        old_submit_start_offset % partition_chunks,
        partition_chunks / 2
    );
    network
        .genesis_node
        .ingest_data_tx(target.header.clone())
        .await?;
    network.genesis_node.upload_chunks(&target).await?;
    let old_submit_block = network.genesis_node.mine_block().await?;
    network
        .second_peer_node
        .wait_until_height(old_submit_block.height, SECONDS_TO_WAIT)
        .await?;
    assert_eq!(old_submit_block.height % epoch_length, 0);
    network.genesis_node.wait_for_packing(SECONDS_TO_WAIT).await;
    network
        .second_peer_node
        .wait_for_packing(SECONDS_TO_WAIT)
        .await;
    let old_epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    network.genesis_node.upload_chunks(&target).await?;
    let old_slot_ranges = touched_slot_ranges(old_submit_start_offset, 15, partition_chunks);
    let old_migration_block = network.genesis_node.mine_block().await?;
    network
        .second_peer_node
        .wait_until_height(old_migration_block.height, SECONDS_TO_WAIT)
        .await?;
    wait_for_assigned_storage(
        &[&network.genesis_node, &network.second_peer_node],
        old_submit_start_offset,
        &old_slot_ranges,
        &old_epoch_snapshot,
    )
    .await?;
    let old_restore_block = network.genesis_node.mine_block().await?;
    network
        .second_peer_node
        .wait_until_height(old_restore_block.height, SECONDS_TO_WAIT)
        .await?;
    let old_ranges = wait_for_cached_assigned_slot_proofs(
        &network,
        &[&network.genesis_node, &network.second_peer_node],
        &target,
        old_submit_start_offset,
        &old_epoch_snapshot,
        1,
        old_slot_ranges.len(),
    )
    .await?;

    let canonical_tip = network.genesis_node.get_max_difficulty_block();
    let canonical_cumulative_difficulty = canonical_tip.cumulative_diff;
    let mut winning_tip = Arc::clone(winning_blocks.last().expect("winning fork has blocks"));
    // Keep the fork blocks private while allowing range proofs to enter the
    // normal gossip path. Receivers park them until their anchor blocks arrive.
    network.first_peer_node.gossip_enable();
    while winning_tip.cumulative_diff <= canonical_cumulative_difficulty {
        let (block, _, _) = network.first_peer_node.mine_block_without_gossip().await?;
        winning_tip = Arc::clone(&block);
        winning_blocks.push(block);
        eyre::ensure!(
            winning_blocks.len() <= 8,
            "winning fork did not exceed the old branch within six extension blocks"
        );
    }

    let reorg_future = network.genesis_node.wait_for_reorg(SECONDS_TO_WAIT);
    for block in &winning_blocks {
        network.first_peer_node.gossip_block_to_peers(block)?;
        network
            .genesis_node
            .wait_for_block(&block.block_hash, SECONDS_TO_WAIT)
            .await?;
    }
    reorg_future.await?;
    network
        .second_peer_node
        .wait_until_height(winning_tip.height, SECONDS_TO_WAIT)
        .await?;
    let canonical_submit_block = network
        .genesis_node
        .wait_for_block_containing_tx(target.header.id, DataLedger::Submit, SECONDS_TO_WAIT)
        .await?;
    assert_eq!(
        canonical_submit_block.block_hash,
        new_submit_block.block_hash
    );

    let new_ranges = touched_slot_ranges(new_submit_start_offset, 15, partition_chunks)
        .iter()
        .map(|range| (range.chunk_start, range.chunk_end))
        .collect::<Vec<_>>();
    assert_ne!(
        old_ranges, new_ranges,
        "the reorg must move the signed ranges"
    );
    network.genesis_node.upload_chunks(&target).await?;
    let new_epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    let new_slot_ranges = touched_slot_ranges(new_submit_start_offset, 15, partition_chunks);
    let new_slot_assignees = new_slot_ranges
        .iter()
        .map(|range| submit_slot_assignees(&new_epoch_snapshot, range.slot_index))
        .collect::<Vec<_>>();
    let new_required_assigned_copies = required_copy_counts(
        REQUIRED_COPIES,
        2,
        &new_slot_assignees,
        usize::from(
            network
                .config
                .consensus_config()
                .hardforks
                .frontier
                .max_ingress_proofs_per_commitment,
        ),
    )
    .required_assigned_copies;
    assert_eq!(
        new_required_assigned_copies, 2,
        "the winning Submit placement must retain both configured assigned copies"
    );
    wait_for_assigned_storage(
        &[
            &network.genesis_node,
            &network.first_peer_node,
            &network.second_peer_node,
        ],
        new_submit_start_offset,
        &new_slot_ranges,
        &new_epoch_snapshot,
    )
    .await?;
    let mut promotion_block = None;
    for _ in 0..8 {
        let status = network
            .genesis_node
            .get_api_client()
            .get_ingress_status(network.genesis_node.get_peer_addr(), target.header.id)
            .await?
            .expect("the canonical Submit transaction has ingress status");
        let coverage = status
            .coverage
            .expect("the canonical Submit transaction reports coverage");
        let restore_block = network.genesis_node.mine_block().await?;
        network.wait_for_peers_at(restore_block.height).await?;
        let migrated_height = restore_block.height.saturating_sub(u64::from(
            network.config.consensus_config().block_migration_depth,
        ));
        for node in [
            &network.genesis_node,
            &network.first_peer_node,
            &network.second_peer_node,
        ] {
            node.wait_until_block_index_height(migrated_height, SECONDS_TO_WAIT)
                .await?;
        }
        if restore_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&target.header.id)
        {
            assert!(
                coverage.lowest_chunk_coverage >= coverage.required,
                "ingress-status before direct promotion must report enough coverage: {coverage:?}"
            );
            promotion_block = Some(restore_block);
            break;
        }
        // A stale proof from the losing branch can arrive after the first
        // canonical restore. Let gossip settle before the next migrated block
        // triggers another bounded restore sweep.
        sleep(Duration::from_millis(500)).await;
    }
    let promotion_block = if let Some(promotion_block) = promotion_block {
        promotion_block
    } else {
        wait_for_cached_assigned_slot_proofs(
            &network,
            &[
                &network.genesis_node,
                &network.first_peer_node,
                &network.second_peer_node,
            ],
            &target,
            new_submit_start_offset,
            &new_epoch_snapshot,
            new_required_assigned_copies,
            new_slot_ranges.len(),
        )
        .await?;
        let producers = [
            &network.genesis_node,
            &network.first_peer_node,
            &network.second_peer_node,
        ];
        let deadline = Instant::now() + Duration::from_secs(SECONDS_TO_WAIT as u64);
        let producer = 'ready: loop {
            for producer in producers {
                let status = producer
                    .get_api_client()
                    .get_ingress_status(producer.get_peer_addr(), target.header.id)
                    .await?
                    .expect("the canonical Submit transaction has ingress status");
                let coverage = status
                    .coverage
                    .expect("the canonical Submit transaction reports coverage");
                if coverage.lowest_chunk_coverage >= coverage.required {
                    break 'ready producer;
                }
            }
            eyre::ensure!(
                Instant::now() < deadline,
                "no producer reached the required ingress-proof coverage"
            );
            sleep(Duration::from_millis(100)).await;
        };
        let promotion_block = producer.mine_block().await?;
        for node in producers {
            node.wait_for_block(&promotion_block.block_hash, SECONDS_TO_WAIT)
                .await?;
        }
        promotion_block
    };
    network
        .genesis_node
        .wait_for_promotion(&target.header.id, SECONDS_TO_WAIT)
        .await?;
    assert_promoted_tx_proofs(
        &network,
        &promotion_block,
        &target,
        new_submit_start_offset,
        new_required_assigned_copies,
        false,
    )?;

    network.stop().await;
    Ok(())
}
