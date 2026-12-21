use crate::utils::IrysNodeTest;
use irys_actors::{
    block_validation::submit_slot_assignees,
    ingress_proof_coverage::{
        CoverageRuleError, SlotRange, check_group_order, credit_tx, required_coverage,
        split_into_groups, touched_slot_ranges,
    },
};
use irys_api_client::ApiClientExt as _;
use irys_chain::IrysNodeCtx;
use irys_config::StorageSubmodulesConfig;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_domain::EpochSnapshot;
use irys_types::{
    CommitmentTransaction, DataLedger, DataTransaction, H256, IrysBlockHeader, LedgerChunkOffset,
    NodeConfig, ReplicaCount, ingress::generate_ingress_proof, irys::IrysSigner,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::time::{Duration, Instant, sleep};

const SECONDS_TO_WAIT: usize = 40;
const CHUNK_SIZE: usize = 32;
const REQUIRED_PROOFS: usize = 2;
const PARTITIONS_PER_PEER: usize = 12;

struct AssigneeProofNetwork {
    config: NodeConfig,
    required_proofs: usize,
    required_assignee_proofs: usize,
    proof_only_signer: IrysSigner,
    genesis_node: IrysNodeTest<IrysNodeCtx>,
    first_peer_node: IrysNodeTest<IrysNodeCtx>,
    second_peer_node: IrysNodeTest<IrysNodeCtx>,
}

impl AssigneeProofNetwork {
    async fn start(
        required_proofs: u8,
        required_assignee_proofs: u8,
        replicas_per_slot: u8,
    ) -> eyre::Result<Self> {
        let mut config = NodeConfig::testing()
            .with_consensus(|consensus| {
                consensus.chunk_size = CHUNK_SIZE as u64;
                consensus.num_chunks_in_partition = 10;
                consensus.num_partitions_per_slot = ReplicaCount::new(u64::from(replicas_per_slot));
                consensus.hardforks.frontier.number_of_ingress_proofs_total = required_proofs;
                consensus
                    .hardforks
                    .frontier
                    .number_of_ingress_proofs_from_assignees = required_assignee_proofs;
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
        let proof_only_signer = config.new_random_signer();
        config.fund_genesis_accounts([&first_peer_signer, &second_peer_signer, &proof_only_signer]);

        let genesis_node = IrysNodeTest::new_genesis(config.clone())
            .start_and_wait_for_packing("ASSIGNED_GENESIS", SECONDS_TO_WAIT)
            .await;
        let first_peer_builder =
            IrysNodeTest::new(genesis_node.testing_peer_with_signer(&first_peer_signer));
        StorageSubmodulesConfig::load_for_test(
            first_peer_builder.temp_dir.path().to_path_buf(),
            PARTITIONS_PER_PEER,
        )?;
        let first_peer_node = first_peer_builder.start_with_name("ASSIGNED_PEER_1").await;
        let second_peer_builder =
            IrysNodeTest::new(genesis_node.testing_peer_with_signer(&second_peer_signer));
        StorageSubmodulesConfig::load_for_test(
            second_peer_builder.temp_dir.path().to_path_buf(),
            PARTITIONS_PER_PEER,
        )?;
        let second_peer_node = second_peer_builder.start_with_name("ASSIGNED_PEER_2").await;

        genesis_node.mine_block().await?;
        let mut commitment_ids = Vec::new();
        for (node, signer) in [
            (&first_peer_node, &first_peer_signer),
            (&second_peer_node, &second_peer_signer),
        ] {
            commitment_ids.push(node.post_stake_commitment_with_signer(signer).await?.id());
            for _ in 0..PARTITIONS_PER_PEER {
                commitment_ids.push(node.post_pledge_commitment_with_signer(signer).await.id());
            }
        }
        commitment_ids.push(
            first_peer_node
                .post_stake_commitment_with_signer(&proof_only_signer)
                .await?
                .id(),
        );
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
            required_proofs: usize::from(required_proofs),
            required_assignee_proofs: usize::from(required_assignee_proofs),
            proof_only_signer,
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
    network: &AssigneeProofNetwork,
    target_chunk_count: u32,
    upload_after_migration: Option<bool>,
) -> eyre::Result<(
    DataTransaction,
    u64,
    Arc<EpochSnapshot>,
    Option<IrysBlockHeader>,
)> {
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
        submit_slot_assignees(&assigned_epoch_snapshot, range.slot_index).len()
            < network.required_proofs
    }) {
        // A slot created by this epoch block can temporarily have fewer data
        // partitions than its replica target when capacity must be added in
        // the following snapshot. Advance once before proof generation so the
        // fixture always exercises the configured two assignee proofs.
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
        assert!(
            submit_slot_assignees(&assigned_epoch_snapshot, slot_range.slot_index).len()
                >= network.required_assignee_proofs,
            "every touched Submit slot must have enough assignees before proof generation"
        );
    }
    if upload_after_migration == Some(false) {
        network.genesis_node.upload_chunks(&target).await?;
    }
    let migration_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(migration_block.height).await?;
    if migration_block.data_ledgers[DataLedger::Publish]
        .tx_ids
        .contains(&target.header.id)
    {
        return Ok((
            target,
            submit_start_offset,
            assigned_epoch_snapshot,
            Some(migration_block),
        ));
    }
    if upload_after_migration == Some(true) {
        network.genesis_node.upload_chunks(&target).await?;
    }
    if upload_after_migration.is_none() {
        return Ok((target, submit_start_offset, assigned_epoch_snapshot, None));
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
    // Advance after durable storage so the next block can use proofs produced
    // by the background sweep.
    let restore_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(restore_block.height).await?;
    let promotion_block = restore_block.data_ledgers[DataLedger::Publish]
        .tx_ids
        .contains(&target.header.id)
        .then_some(restore_block);

    Ok((
        target,
        submit_start_offset,
        assigned_epoch_snapshot,
        promotion_block,
    ))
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

async fn wait_for_required_coverage(
    node: &IrysNodeTest<IrysNodeCtx>,
    target: &DataTransaction,
) -> eyre::Result<()> {
    if let Err(error) = node
        .wait_for_multiple_ingress_proofs_no_mining(
            vec![target.header.id],
            REQUIRED_PROOFS,
            SECONDS_TO_WAIT,
        )
        .await
    {
        let proofs = node
            .node_ctx
            .db
            .view_cache_eyre(|tx| irys_database::ingress_proofs_by_tx(tx, target.header.id))?;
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
        let assigned_slots_ready = coverage.assignees_required == 0
            || (!coverage.assigned_slots.is_empty()
                && coverage.assigned_slots.iter().all(|slot| {
                    let required = coverage.assignees_required.min(slot.assignees.len() as u64);
                    slot.proofs.len() as u64 >= required
                }));
        if coverage.lowest_chunk_coverage >= coverage.required && assigned_slots_ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            eyre::bail!("ingress-status did not report enough coverage: {coverage:?}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

fn assert_promoted_tx_proofs(
    network: &AssigneeProofNetwork,
    promotion_block: &IrysBlockHeader,
    target: &DataTransaction,
    submit_start_offset: u64,
    configured_assignee_proofs: usize,
    require_slot_local_composition: bool,
) -> eyre::Result<()> {
    let publish_ledger = &promotion_block.data_ledgers[DataLedger::Publish];
    assert_eq!(
        publish_ledger.tx_ids.as_slice(),
        [target.header.id],
        "the promotion block must publish the target"
    );
    assert_eq!(
        publish_ledger.required_proof_count,
        Some(u8::try_from(network.required_proofs)?)
    );
    let block_proofs = &publish_ledger
        .proofs
        .as_ref()
        .expect("the Publish ledger carries ingress proofs")
        .0;
    let proofs = block_proofs[0]
        .iter()
        .map(|proof| {
            proof.to_ingress_proof(&target.header, network.config.consensus_config().chain_id)
        })
        .collect::<Vec<_>>();
    let partition_chunks = network
        .genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&promotion_block.previous_block_hash)
        .expect("promotion parent has an epoch snapshot")
        .partition_chunks();
    let geometry = network.config.consensus_config().data_tree_geometry()?;
    let groups = split_into_groups(
        &proofs,
        &[(
            target.header.id,
            target.header.data_root,
            target.header.data_size,
        )],
        &geometry,
        usize::from(
            network
                .config
                .consensus_config()
                .hardforks
                .max_ingress_proofs_per_tx_at(promotion_block.timestamp_secs()),
        ),
    )?;
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    let signers = group
        .proofs
        .iter()
        .map(|proof| proof.recover_signer(&geometry))
        .collect::<eyre::Result<Vec<_>>>()?;
    check_group_order(
        0,
        group,
        &signers,
        usize::from(
            network
                .config
                .consensus_config()
                .hardforks
                .max_ingress_proofs_per_signer_per_tx_at(promotion_block.timestamp_secs()),
        ),
    )?;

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
    let slot_assignees = slot_ranges
        .iter()
        .map(|range| submit_slot_assignees(&parent_epoch_snapshot, range.slot_index))
        .collect::<Vec<_>>();
    let requirement = required_coverage(
        network.required_proofs,
        configured_assignee_proofs,
        &slot_assignees,
    );
    let credited = credit_tx(
        target.header.id,
        target.header.data_size,
        network.config.consensus_config().chunk_size,
        group,
        &signers,
        &slot_ranges,
        &slot_assignees,
        &requirement,
    )?;
    assert_eq!(
        credited.iter().sum::<u64>(),
        u64::try_from(network.required_proofs)? * target.header.data_size
    );
    for (slot_offset, slot_range) in slot_ranges.iter().enumerate() {
        let containing_assignees = group
            .proofs
            .iter()
            .zip(&signers)
            .filter(|(proof, signer)| {
                slot_assignees[slot_offset].contains(*signer)
                    && proof.chunk_start <= slot_range.chunk_start
                    && proof.chunk_end >= slot_range.chunk_end
            })
            .map(|(_, signer)| **signer)
            .collect::<BTreeSet<_>>();
        assert!(
            containing_assignees.len() >= requirement.required_assignee_counts[slot_offset],
            "Submit slot {} needs {} containing assignee proofs, found {containing_assignees:?}",
            slot_range.slot_index,
            requirement.required_assignee_counts[slot_offset],
        );
    }
    if require_slot_local_composition {
        let mut signer_slots = BTreeMap::<_, BTreeSet<_>>::new();
        for (proof, signer) in group.proofs.iter().zip(&signers) {
            assert_ne!(
                (proof.chunk_start, proof.chunk_end),
                (0, chunk_count),
                "the composition fixture must not publish a whole-transaction proof"
            );
            let containing_slots = slot_ranges
                .iter()
                .filter(|range| {
                    range.chunk_start <= proof.chunk_start && proof.chunk_end <= range.chunk_end
                })
                .map(|range| range.slot_index)
                .collect::<BTreeSet<_>>();
            assert_eq!(
                containing_slots.len(),
                1,
                "proof [{}, {}) must stay within one touched Submit slot",
                proof.chunk_start,
                proof.chunk_end
            );
            signer_slots
                .entry(*signer)
                .or_default()
                .extend(containing_slots);
        }
        assert!(
            signer_slots.values().all(|slots| slots.len() == 1),
            "each signer's published proofs must stay inside one Submit slot: {signer_slots:?}"
        );
        for chunk_index in 0..chunk_count {
            let covering_signers = group
                .proofs
                .iter()
                .zip(&signers)
                .filter(|(proof, _)| {
                    proof.chunk_start <= chunk_index && chunk_index < proof.chunk_end
                })
                .map(|(_, signer)| *signer)
                .collect::<BTreeSet<_>>();
            assert_eq!(
                covering_signers.len(),
                network.required_proofs,
                "chunk {chunk_index} must be covered by the required number of distinct slot-local signers"
            );
        }
    }

    Ok(())
}

/// Returns, per touched slot, the (signer, chunk_start, chunk_end) of each cached
/// assignee proof that contains the slot range. The sweep re-anchors a held
/// proof, which signs it again under a new id, so callers compare proofs by
/// signer and range, not by id.
async fn wait_for_cached_containing_assignee_proofs(
    network: &AssigneeProofNetwork,
    nodes: &[&IrysNodeTest<IrysNodeCtx>],
    target: &DataTransaction,
    submit_start_offset: u64,
    epoch_snapshot: &EpochSnapshot,
    minimum_signers_per_slot: usize,
    minimum_completed_slots: usize,
) -> eyre::Result<Vec<BTreeSet<(irys_types::IrysAddress, u32, u32)>>> {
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut cached = Vec::new();
        for node in nodes {
            cached.extend(node.node_ctx.db.view_cache_eyre(|read_tx| {
                irys_database::ingress_proofs_by_tx(read_tx, target.header.id)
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
        let proofs_by_slot = slot_ranges
            .iter()
            .map(|slot_range| {
                let assignees = submit_slot_assignees(epoch_snapshot, slot_range.slot_index);
                cached
                    .iter()
                    .filter_map(|(_, cached)| {
                        (cached.proof.chunk_start <= slot_range.chunk_start
                            && cached.proof.chunk_end >= slot_range.chunk_end
                            && assignees.contains(&cached.address))
                        .then_some((
                            cached.address,
                            cached.proof.chunk_start,
                            cached.proof.chunk_end,
                        ))
                    })
                    .collect::<BTreeSet<_>>()
            })
            .collect::<Vec<_>>();
        let completed_slots = proofs_by_slot
            .iter()
            .filter(|proofs| proofs.len() >= minimum_signers_per_slot)
            .count();
        if completed_slots >= minimum_completed_slots {
            return Ok(proofs_by_slot);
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
                    irys_database::ingress_proofs_by_tx(read_tx, target.header.id)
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
                "timed out waiting for {minimum_completed_slots} slot(s) with {minimum_signers_per_slot} containing assignee proof(s); containing proofs by slot {proofs_by_slot:?}; node proofs {node_proofs:?}"
            );
        }
        sleep(Duration::from_millis(100)).await;
    }
}

fn cached_proof_ids_and_anchors(
    node: &IrysNodeTest<IrysNodeCtx>,
    target: &DataTransaction,
) -> eyre::Result<BTreeSet<(H256, H256)>> {
    let geometry = node.node_ctx.config.data_tree_geometry();
    Ok(node
        .node_ctx
        .db
        .view_cache_eyre(|read_tx| irys_database::ingress_proofs_by_tx(read_tx, target.header.id))?
        .into_iter()
        .map(|(_, cached)| (cached.proof.id(&geometry), cached.proof.anchor))
        .collect())
}

async fn promote_straddling_target(
    target_chunk_count: u32,
    expected_slot_count: usize,
    configured_assignee_proofs: usize,
) -> eyre::Result<()> {
    let network =
        AssigneeProofNetwork::start(REQUIRED_PROOFS as u8, configured_assignee_proofs as u8, 2)
            .await?;
    let (target, submit_start_offset, assigned_epoch_snapshot, early_promotion) =
        submit_target_across_slot_boundary(&network, target_chunk_count, None).await?;
    assert!(
        early_promotion.is_none(),
        "the target must wait for the manually composed slot-local proofs"
    );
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
    let required_assignee_counts = required_coverage(
        network.required_proofs,
        configured_assignee_proofs,
        &slot_assignees,
    )
    .required_assignee_counts;
    assert_eq!(
        required_assignee_counts,
        vec![configured_assignee_proofs; slot_ranges.len()],
        "the strengthened fixture must not clamp away an assignee requirement"
    );
    let node_signers = [
        network.genesis_node.cfg.signer(),
        network.first_peer_node.cfg.signer(),
        network.second_peer_node.cfg.signer(),
    ];
    let mut used_signers = BTreeSet::new();
    let mut proof_signers_by_slot = Vec::with_capacity(slot_ranges.len());
    for assignees in &slot_assignees {
        let signer = node_signers
            .iter()
            .find(|signer| {
                assignees.contains(&signer.address()) && !used_signers.contains(&signer.address())
            })
            .expect("each touched slot must have a distinct controlled assignee")
            .clone();
        used_signers.insert(signer.address());
        proof_signers_by_slot.push(vec![signer]);
    }
    let all_signers = node_signers
        .into_iter()
        .chain(std::iter::once(network.proof_only_signer.clone()));
    let remaining_signers = all_signers
        .filter(|signer| !used_signers.contains(&signer.address()))
        .collect::<Vec<_>>();
    assert_eq!(
        remaining_signers.len(),
        slot_ranges.len(),
        "the fixture needs one distinct coverage-only signer per touched slot"
    );
    for (slot_signers, coverage_signer) in proof_signers_by_slot.iter_mut().zip(remaining_signers) {
        used_signers.insert(coverage_signer.address());
        slot_signers.push(coverage_signer);
    }
    assert_eq!(
        used_signers.len(),
        network.required_proofs * slot_ranges.len(),
        "no signer may contribute proofs to more than one slot"
    );

    let data = data_for_chunks(target_chunk_count, 0x73);
    let anchor = network.genesis_node.get_anchor().await?;
    for (slot_range, proof_signers) in slot_ranges.iter().zip(&proof_signers_by_slot) {
        let byte_start = usize::try_from(slot_range.chunk_start)? * CHUNK_SIZE;
        let byte_end = usize::try_from(slot_range.chunk_end)? * CHUNK_SIZE;
        for proof_signer in proof_signers {
            let proof = generate_ingress_proof(
                proof_signer,
                target.header.id,
                target.header.data_root,
                target.header.data_size,
                slot_range.chunk_start,
                slot_range.chunk_end,
                data[byte_start..byte_end]
                    .chunks(CHUNK_SIZE)
                    .map(Ok::<_, eyre::Report>),
                network.config.consensus_config().chain_id,
                anchor,
            )?;
            network.genesis_node.ingest_ingress_proof(proof).await?;
        }
    }
    wait_for_required_coverage(&network.genesis_node, &target).await?;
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
        configured_assignee_proofs,
        true,
    )?;

    network.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn heavy_multi_slot_tx_promotes_with_assignee_proofs() -> eyre::Result<()> {
    promote_straddling_target(15, 2, 1).await
}

#[test_log::test(tokio::test)]
async fn heavy_shared_data_proof_promotes_only_later_placement() -> eyre::Result<()> {
    let network = AssigneeProofNetwork::start(1, 1, 1).await?;
    let partition_chunks = network
        .genesis_node
        .get_canonical_epoch_snapshot()
        .partition_chunks();
    let signer = network.config.signer();
    let current_submit_total = network
        .genesis_node
        .get_max_difficulty_block()
        .ledger_total_chunks(DataLedger::Submit);
    let filler_chunks = filler_chunks_for_remainder(current_submit_total, partition_chunks, 0);
    let filler = network
        .genesis_node
        .post_publish_data_tx(&signer, data_for_chunks(filler_chunks, 0x41))
        .await?;
    let filler_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(filler_block.height).await?;
    assert!(
        filler_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&filler.header.id)
    );
    let first_submit_start = filler_block.ledger_total_chunks(DataLedger::Submit);
    assert_eq!(first_submit_start % partition_chunks, 0);

    let data = data_for_chunks(u32::try_from(partition_chunks)?, 0x91);
    let template = network
        .genesis_node
        .create_signed_data_tx(&signer, data.clone())
        .await?;
    let candidate_count = PARTITIONS_PER_PEER + 4;
    let mut candidates = Vec::with_capacity(candidate_count);
    for marker in 1..=candidate_count {
        let mut candidate = template.clone();
        candidate.header.metadata_format = u8::try_from(marker)?;
        let candidate = signer.sign_transaction(candidate)?;
        network
            .genesis_node
            .ingest_data_tx(candidate.header.clone())
            .await?;
        candidates.push(candidate);
    }
    let candidates_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(candidates_block.height).await?;
    let ordered_candidate_ids = candidates_block.data_ledgers[DataLedger::Submit]
        .tx_ids
        .iter()
        .copied()
        .filter(|tx_id| {
            candidates
                .iter()
                .any(|candidate| candidate.header.id == *tx_id)
        })
        .collect::<Vec<_>>();
    assert_eq!(ordered_candidate_ids.len(), candidate_count);

    network.genesis_node.mine_until_next_epoch().await?;
    let epoch_height = network.genesis_node.get_canonical_chain_height().await;
    network.wait_for_peers_at(epoch_height).await?;
    let epoch_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    let nodes = [
        &network.genesis_node,
        &network.first_peer_node,
        &network.second_peer_node,
    ];
    let selected_pair = (0..ordered_candidate_ids.len()).find_map(|first_index| {
        let first_slot = first_submit_start / partition_chunks + u64::try_from(first_index).ok()?;
        let first_assignees = submit_slot_assignees(&epoch_snapshot, first_slot);
        ((first_index + 1)..ordered_candidate_ids.len()).find_map(|second_index| {
            let second_slot =
                first_submit_start / partition_chunks + u64::try_from(second_index).ok()?;
            submit_slot_assignees(&epoch_snapshot, second_slot)
                .difference(&first_assignees)
                .copied()
                .find(|address| {
                    nodes
                        .iter()
                        .any(|node| node.cfg.signer().address() == *address)
                })
                .map(|address| (first_index, second_index, address))
        })
    });
    let (first_index, second_index, proof_signer_address) = selected_pair.expect(
        "the candidate placements must include two slots with different controlled assignees",
    );
    let first = candidates
        .iter()
        .find(|candidate| candidate.header.id == ordered_candidate_ids[first_index])
        .expect("the earlier placement belongs to the candidate set");
    let second = candidates
        .iter()
        .find(|candidate| candidate.header.id == ordered_candidate_ids[second_index])
        .expect("the later placement belongs to the candidate set");
    assert_ne!(first.header.id, second.header.id);
    assert_eq!(
        first
            .header
            .data_commitment(&network.config.consensus_config().data_tree_geometry()?),
        second
            .header
            .data_commitment(&network.config.consensus_config().data_tree_geometry()?)
    );
    let proof_signer = nodes
        .into_iter()
        .find(|node| node.cfg.signer().address() == proof_signer_address)
        .expect("the selected assignee belongs to a test node")
        .cfg
        .signer();
    let chunk_count = network
        .config
        .consensus_config()
        .data_tree_geometry()?
        .chunk_count(second.header.data_size)?;
    let proof = generate_ingress_proof(
        &proof_signer,
        second.header.id,
        second.header.data_root,
        second.header.data_size,
        0,
        chunk_count,
        data.chunks(CHUNK_SIZE).map(Ok::<_, eyre::Report>),
        network.config.consensus_config().chain_id,
        network.genesis_node.get_anchor().await?,
    )?;
    let geometry = network.config.consensus_config().data_tree_geometry()?;
    assert!(matches!(
        split_into_groups(
            std::slice::from_ref(&proof),
            &[(
                first.header.id,
                first.header.data_root,
                first.header.data_size
            )],
            &geometry,
            80,
        ),
        Err(CoverageRuleError::ProofsAfterLastGroup { .. }
            | CoverageRuleError::ProofForAnotherTransaction { .. })
    ));
    network.genesis_node.ingest_ingress_proof(proof).await?;

    let parent = network.genesis_node.get_max_difficulty_block();
    let selected = network
        .genesis_node
        .get_best_mempool_tx(parent.block_hash)
        .await?;
    let selected_ids = selected
        .publish_tx
        .txs
        .iter()
        .map(|tx| tx.id)
        .collect::<BTreeSet<_>>();
    assert!(
        selected_ids.contains(&second.header.id) && !selected_ids.contains(&first.header.id),
        "the proof must promote the later placement without satisfying the earlier slot's assignee rule; selected={selected_ids:?}"
    );
    assert_eq!(
        selected
            .publish_tx
            .proofs
            .as_ref()
            .expect("the later placement has a proof group")
            .len(),
        1
    );
    let promotion_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(promotion_block.height).await?;
    assert!(
        promotion_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&second.header.id)
    );
    assert!(
        !promotion_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&first.header.id)
    );

    network.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn heavy_promotion_across_an_epoch_change_in_assignment() -> eyre::Result<()> {
    let network = AssigneeProofNetwork::start(1, 1, 1).await?;
    let epoch_length = network.config.consensus_config().epoch.num_blocks_in_epoch;
    let current_height = network.genesis_node.get_canonical_chain_height().await;
    let alignment_blocks = (epoch_length - (current_height + 1) % epoch_length) % epoch_length;
    if alignment_blocks > 0 {
        network
            .genesis_node
            .mine_blocks(usize::try_from(alignment_blocks)?)
            .await?;
        network
            .wait_for_peers_at(current_height + alignment_blocks)
            .await?;
    }

    let signer = network.config.signer();
    let data = data_for_chunks(5, 0xb7);
    let submit_start_offset = network
        .genesis_node
        .get_max_difficulty_block()
        .ledger_total_chunks(DataLedger::Submit);
    let target = network
        .genesis_node
        .post_publish_data_tx(&signer, data.clone())
        .await?;
    let submit_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(submit_block.height).await?;
    assert_eq!(submit_block.height % epoch_length, 0);
    assert!(
        submit_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&target.header.id)
    );
    let submit_snapshot = network.genesis_node.get_canonical_epoch_snapshot();
    let slot_index = submit_start_offset / submit_snapshot.partition_chunks();
    let submit_assignees = submit_slot_assignees(&submit_snapshot, slot_index);
    let nodes = [
        &network.genesis_node,
        &network.first_peer_node,
        &network.second_peer_node,
    ];
    let assignment_to_remove = submit_snapshot
        .partition_assignments
        .data_partitions
        .values()
        .find(|assignment| {
            assignment.ledger_id == Some(u32::from(DataLedger::Submit))
                && assignment
                    .slot_index
                    .and_then(|slot| u64::try_from(slot).ok())
                    == Some(slot_index)
                && nodes
                    .iter()
                    .any(|node| node.cfg.signer().address() == assignment.miner_address)
        })
        .copied()
        .expect("the target slot must have an assignee controlled by the test");
    let assignment_node = nodes
        .iter()
        .copied()
        .find(|node| node.cfg.signer().address() == assignment_to_remove.miner_address)
        .expect("the removed assignment belongs to a test node");
    let mut assignments_to_remove = vec![assignment_to_remove];
    assignments_to_remove.extend(
        submit_snapshot
            .partition_assignments
            .capacity_partitions
            .values()
            .filter(|assignment| assignment.miner_address == assignment_to_remove.miner_address)
            .copied(),
    );
    let mut unpledge_ids = Vec::with_capacity(assignments_to_remove.len());
    for assignment in assignments_to_remove {
        let mut unpledge = CommitmentTransaction::new_unpledge(
            &network.genesis_node.node_ctx.config.consensus,
            network.genesis_node.get_anchor().await?,
            network
                .genesis_node
                .node_ctx
                .mempool_pledge_provider
                .as_ref(),
            assignment.miner_address,
            assignment.partition_hash,
        )
        .await;
        assignment_node
            .cfg
            .signer()
            .sign_commitment(&mut unpledge)?;
        network.genesis_node.post_commitment_tx(&unpledge).await?;
        unpledge_ids.push(unpledge.id());
    }
    let unpledge_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(unpledge_block.height).await?;
    let included_commitments = unpledge_block.commitment_tx_ids();
    assert!(
        unpledge_ids
            .iter()
            .all(|id| included_commitments.contains(id)),
        "the old assignment and all of its miner's free capacity must be unpledged"
    );
    network.genesis_node.mine_until_next_epoch().await?;
    let reassignment_height = network.genesis_node.get_canonical_chain_height().await;
    network.wait_for_peers_at(reassignment_height).await?;
    let promotion_parent = network.genesis_node.get_max_difficulty_block();
    let promotion_parent_snapshot = network
        .genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&promotion_parent.block_hash)
        .expect("the promotion parent has an epoch snapshot");
    assert!(
        promotion_parent_snapshot
            .partition_assignments
            .capacity_partitions
            .values()
            .all(|assignment| assignment.miner_address != assignment_to_remove.miner_address),
        "the old assignee must have no free capacity partition available for reassignment"
    );
    let promotion_assignees = submit_slot_assignees(&promotion_parent_snapshot, slot_index);
    assert_ne!(
        submit_assignees, promotion_assignees,
        "the promotion parent's epoch snapshot must change the target slot's assignee"
    );
    let new_assignee = promotion_assignees
        .difference(&submit_assignees)
        .copied()
        .find(|address| {
            nodes
                .iter()
                .any(|node| node.cfg.signer().address() == *address)
        })
        .expect("the reassigned slot must add an assignee controlled by the test");
    let proof_signer = nodes
        .iter()
        .copied()
        .find(|node| node.cfg.signer().address() == new_assignee)
        .expect("the new assignee belongs to a test node")
        .cfg
        .signer();
    let chunk_count = network
        .config
        .consensus_config()
        .data_tree_geometry()?
        .chunk_count(target.header.data_size)?;
    let proof = generate_ingress_proof(
        &proof_signer,
        target.header.id,
        target.header.data_root,
        target.header.data_size,
        0,
        chunk_count,
        data.chunks(CHUNK_SIZE).map(Ok::<_, eyre::Report>),
        network.config.consensus_config().chain_id,
        network.genesis_node.get_anchor().await?,
    )?;
    network.genesis_node.ingest_ingress_proof(proof).await?;
    let promotion_block = network.genesis_node.mine_block().await?;
    network.wait_for_peers_at(promotion_block.height).await?;
    assert_eq!(
        promotion_block.previous_block_hash, promotion_parent.block_hash,
        "the checked reassignment snapshot must belong to the promotion parent"
    );
    assert!(
        promotion_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&target.header.id)
    );
    assert!(
        !submit_slot_assignees(&submit_snapshot, slot_index).contains(&new_assignee)
            && submit_slot_assignees(&promotion_parent_snapshot, slot_index)
                .contains(&new_assignee),
        "promotion must use the parent snapshot's reassigned assignee"
    );
    let publish_ledger = &promotion_block.data_ledgers[DataLedger::Publish];
    let block_proofs = &publish_ledger
        .proofs
        .as_ref()
        .expect("the promotion carries a proof group")
        .0;
    let proofs = block_proofs[0]
        .iter()
        .map(|proof| {
            proof.to_ingress_proof(&target.header, network.config.consensus_config().chain_id)
        })
        .collect::<Vec<_>>();
    let geometry = network.config.consensus_config().data_tree_geometry()?;
    let groups = split_into_groups(
        &proofs,
        &[(
            target.header.id,
            target.header.data_root,
            target.header.data_size,
        )],
        &geometry,
        usize::from(
            network
                .config
                .consensus_config()
                .hardforks
                .max_ingress_proofs_per_tx_at(promotion_block.timestamp_secs()),
        ),
    )?;
    let group = &groups[0];
    let signers = group
        .proofs
        .iter()
        .map(|proof| proof.recover_signer(&geometry))
        .collect::<eyre::Result<Vec<_>>>()?;
    let slot_ranges = touched_slot_ranges(
        submit_start_offset,
        chunk_count,
        promotion_parent_snapshot.partition_chunks(),
    );
    let slot_assignees = slot_ranges
        .iter()
        .map(|range| submit_slot_assignees(&promotion_parent_snapshot, range.slot_index))
        .collect::<Vec<_>>();
    credit_tx(
        target.header.id,
        target.header.data_size,
        network.config.consensus_config().chunk_size,
        group,
        &signers,
        &slot_ranges,
        &slot_assignees,
        &required_coverage(1, 1, &slot_assignees),
    )?;

    network.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn heavy_reorg_moving_the_submit_offset_keeps_a_containing_proof() -> eyre::Result<()> {
    let network = AssigneeProofNetwork::start(REQUIRED_PROOFS as u8, 1, 2).await?;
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
    let target_data = data_for_chunks(15, 0xa4);
    let target = network
        .genesis_node
        .create_signed_data_tx(&signer, target_data.clone())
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
    let old_slot_ranges = touched_slot_ranges(old_submit_start_offset, 15, partition_chunks);
    let mut common_proofs = BTreeSet::new();
    let mut common_proof_ids_and_anchors = BTreeSet::new();
    let geometry = network.config.consensus_config().data_tree_geometry()?;
    for proof_signer in [
        network.genesis_node.cfg.signer(),
        network.first_peer_node.cfg.signer(),
        network.second_peer_node.cfg.signer(),
    ] {
        let proof = generate_ingress_proof(
            &proof_signer,
            target.header.id,
            target.header.data_root,
            target.header.data_size,
            0,
            15,
            target_data.chunks(CHUNK_SIZE).map(Ok::<_, eyre::Report>),
            network.config.consensus_config().chain_id,
            common_parent.block_hash,
        )?;
        common_proofs.insert((proof_signer.address(), proof.chunk_start, proof.chunk_end));
        common_proof_ids_and_anchors.insert((proof.id(&geometry), proof.anchor));
        assert!(
            network.genesis_node.ingest_ingress_proof(proof).await?,
            "common-ancestor proof must reach a final outcome"
        );
    }
    let old_proofs_by_slot = wait_for_cached_containing_assignee_proofs(
        &network,
        &[&network.genesis_node, &network.second_peer_node],
        &target,
        old_submit_start_offset,
        &old_epoch_snapshot,
        1,
        old_slot_ranges.len(),
    )
    .await?;
    let old_proofs = old_proofs_by_slot
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>();
    assert!(
        old_proofs_by_slot
            .iter()
            .all(|proofs| !proofs.is_disjoint(&common_proofs)),
        "each losing-branch slot range must accept a common-ancestor proof; common={common_proofs:?}, old={old_proofs_by_slot:?}"
    );
    network.genesis_node.upload_chunks(&target).await?;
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

    let pre_reorg_proofs = cached_proof_ids_and_anchors(&network.genesis_node, &target)?;
    assert!(
        common_proof_ids_and_anchors.is_subset(&pre_reorg_proofs),
        "the exact common-ancestor proofs must be stored before the reorg: expected={common_proof_ids_and_anchors:?}, stored={pre_reorg_proofs:?}"
    );

    let reorg_future = network.genesis_node.wait_for_reorg(SECONDS_TO_WAIT);
    for block in &winning_blocks {
        network.first_peer_node.gossip_block_to_peers(block)?;
        network
            .genesis_node
            .wait_for_block(&block.block_hash, SECONDS_TO_WAIT)
            .await?;
    }
    reorg_future.await?;
    let post_reorg_proofs = cached_proof_ids_and_anchors(&network.genesis_node, &target)?;
    assert!(
        common_proof_ids_and_anchors.is_subset(&post_reorg_proofs),
        "the branch switch must retain the exact common-ancestor proof ids and anchors: expected={common_proof_ids_and_anchors:?}, stored={post_reorg_proofs:?}"
    );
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

    let old_ranges = old_slot_ranges
        .iter()
        .map(|range| (range.chunk_start, range.chunk_end))
        .collect::<Vec<_>>();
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
    let new_required_assignee_counts =
        required_coverage(network.required_proofs, 1, &new_slot_assignees).required_assignee_counts;
    assert_eq!(
        new_required_assignee_counts,
        vec![1; new_slot_ranges.len()],
        "the winning Submit placement must retain its configured assignee requirement"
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
            promotion_block = Some(restore_block);
            break;
        }
        // A stale proof from the losing branch can arrive after the first
        // canonical sweep. Let gossip settle before the next attempt.
        sleep(Duration::from_millis(500)).await;
    }
    let promotion_block = if let Some(promotion_block) = promotion_block {
        promotion_block
    } else {
        wait_for_cached_containing_assignee_proofs(
            &network,
            &[
                &network.genesis_node,
                &network.first_peer_node,
                &network.second_peer_node,
            ],
            &target,
            new_submit_start_offset,
            &new_epoch_snapshot,
            1,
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
                if coverage.lowest_chunk_coverage >= coverage.required
                    && status.proof_requirements_met == Some(true)
                {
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
    let new_proofs_by_slot = wait_for_cached_containing_assignee_proofs(
        &network,
        &[
            &network.genesis_node,
            &network.first_peer_node,
            &network.second_peer_node,
        ],
        &target,
        new_submit_start_offset,
        &new_epoch_snapshot,
        1,
        new_slot_ranges.len(),
    )
    .await?;
    assert!(
        new_proofs_by_slot.iter().all(|proofs| {
            !proofs.is_disjoint(&old_proofs) && !proofs.is_disjoint(&common_proofs)
        }),
        "each moved slot range must keep a containing (signer, range) that was already proved before the reorg"
    );
    assert_promoted_tx_proofs(
        &network,
        &promotion_block,
        &target,
        new_submit_start_offset,
        1,
        false,
    )?;
    let published_proofs = &promotion_block.data_ledgers[DataLedger::Publish]
        .proofs
        .as_ref()
        .expect("the promotion block carries ingress proofs")
        .0;
    let published_proof_ranges = published_proofs
        .iter()
        .flatten()
        .map(|proof| {
            let proof =
                proof.to_ingress_proof(&target.header, network.config.consensus_config().chain_id);
            Ok((
                proof.recover_signer(&geometry)?,
                proof.chunk_start,
                proof.chunk_end,
            ))
        })
        .collect::<eyre::Result<BTreeSet<_>>>()?;
    assert!(
        !published_proof_ranges.is_disjoint(&common_proofs),
        "the promotion block must publish a common-ancestor signer and range: common={common_proofs:?}, published={published_proof_ranges:?}"
    );

    network.stop().await;
    Ok(())
}
