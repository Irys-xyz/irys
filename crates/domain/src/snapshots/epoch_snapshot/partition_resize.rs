//! Partition-resize transition kept beside the epoch allocation paths it replaces.
use super::{EpochSnapshot, EpochSnapshotError};
use irys_types::{
    IrysBlockHeader,
    consensus_context::EpochConsensusContext,
    partition_resize::{PartitionGeometry, PartitionResizeError, PartitionResizeState},
};
use num_bigfloat::BigFloat;

impl EpochSnapshot {
    /// The single resolution point for the geometry, sampling origin, and
    /// difficulty window of blocks mined against this snapshot. Consensus code
    /// takes the returned context rather than re-deriving any of them.
    pub fn consensus_context(&self) -> EpochConsensusContext {
        EpochConsensusContext::new(&self.config.consensus, self.partition_resize)
    }

    /// Partition geometry for blocks mined against this snapshot.
    pub fn geometry(&self) -> PartitionGeometry {
        self.consensus_context().geometry()
    }

    /// Partition size of the geometry above.
    pub fn partition_chunks(&self) -> u64 {
        self.geometry().partition_chunks
    }

    /// Returns this snapshot's partition-resize activation once `block_index` has
    /// finalized its activation block; `Ok(None)` before activation or before finality.
    pub fn finalized_partition_resize(
        &self,
        block_index: &crate::BlockIndex,
    ) -> eyre::Result<Option<PartitionResizeState>> {
        let Some(resize) = self.partition_resize else {
            return Ok(None);
        };
        let Some(latest_height) = block_index.try_latest_height()? else {
            return Ok(None);
        };
        let finalized = crate::forkchoice_markers::finalized_height(
            latest_height,
            self.config.consensus.block_tree_depth,
            u64::from(self.config.consensus.block_migration_depth),
        )
        .max(crate::forkchoice_markers::stored_finalized_height(
            block_index.db(),
        )?);
        if finalized < resize.activation_height {
            return Ok(None);
        }
        eyre::ensure!(
            block_index
                .get_item(resize.activation_height)
                .is_some_and(|b| b.block_hash == resize.activation_hash),
            "finalized partition resize activation differs from canonical branch"
        );
        Ok(Some(resize))
    }

    pub(super) fn activate_partition_resize(
        &mut self,
        block: &IrysBlockHeader,
    ) -> Result<(), EpochSnapshotError> {
        if !self
            .consensus_context()
            .activates_at(block.height, block.timestamp_secs())
        {
            return Ok(());
        }
        let params = self
            .config
            .consensus
            .hardforks
            .fission
            .expect("activation requires resize parameters");
        let state = PartitionResizeState::activate(
            params,
            &self.config.consensus,
            block,
            self.all_active_partitions.len() as u64,
        )?;
        self.partition_resize = Some(state);
        Ok(())
    }

    pub(super) fn allocate_resize_slots(
        &mut self,
        block: &IrysBlockHeader,
    ) -> Result<(), EpochSnapshotError> {
        let params = self.partition_resize.expect("active resize").params;
        for ledger in self.ledgers.active_ledgers() {
            // A ledger first activated here is absent from this header and has no reservations yet.
            let reserved = block.ledger_total_chunks(ledger);
            let allocated = self.ledgers[ledger].slot_count() as u64;
            let additional =
                params.additional_slots(reserved, allocated, &self.config.consensus)?;
            self.ledgers[ledger].allocate_slots(additional, block.height);
        }
        Ok(())
    }

    /// Evaluate the legacy reserve policy in original-partition storage units.
    /// Its result is an original-size reserve budget, converted to current IDs once.
    pub fn resize_capacity_reserve(
        &self,
        data_partitions: u64,
    ) -> Result<u64, PartitionResizeError> {
        let state = self.partition_resize.expect("active resize");
        let config = &self.config.consensus;
        let reference_demand = BigFloat::from_u64(data_partitions)
            * BigFloat::from_u64(state.params.partition_chunks)
            / BigFloat::from_u64(state.reference_partition_chunks);
        let min_count = (self.ledgers.active_ledgers().len() as u64)
            .checked_mul(config.num_partitions_per_slot.get())
            .ok_or(PartitionResizeError::Overflow("capacity minimum"))?;
        let budget = Self::capacity_partitions_for_demand(reference_demand, min_count, config)
            .ok_or(PartitionResizeError::Overflow("capacity reserve"))?;
        state
            .params
            .preserved_id_floor(budget, state.reference_partition_chunks)
    }

    /// Partition IDs the resized rules require for `data_partitions` data partitions.
    fn resize_pool_target(&self, data_partitions: u64) -> Result<u64, EpochSnapshotError> {
        let state = self.partition_resize.expect("active resize");
        let policy_total = data_partitions
            .checked_add(self.resize_capacity_reserve(data_partitions)?)
            .ok_or(PartitionResizeError::Overflow("capacity total"))?;
        Ok(policy_total
            .max(state.preserved_id_floor)
            .max(state.params.minimum_partition_ids))
    }

    pub(super) fn allocate_resize_capacity(&mut self) -> Result<(), EpochSnapshotError> {
        let data = self.partition_assignments.data_partitions.len() as u64;
        let required = self.resize_pool_target(data)?;
        let additional = required.saturating_sub(self.all_active_partitions.len() as u64);
        self.add_capacity_partitions(additional);
        Ok(())
    }

    /// Genesis init when genesis is activation block E: the chain starts as if
    /// Fission was always active. Slots follow the target-ingress rule. The pool
    /// follows the resized capacity rule for the data partitions those slots
    /// need; backfill fills them as far as pledges allow. `epoch.num_capacity_partitions`
    /// stays a genesis minimum, as in the legacy genesis init. Pledges take the
    /// Fission packing.
    pub(super) fn resize_genesis_init(
        &mut self,
        genesis: &IrysBlockHeader,
    ) -> Result<(), EpochSnapshotError> {
        self.allocate_resize_slots(genesis)?;
        let mut slot_partitions: u64 = 0;
        for ledger in self.ledgers.active_ledgers() {
            for (_, needed) in self.ledgers[ledger].get_slot_needs() {
                slot_partitions = slot_partitions
                    .checked_add(needed as u64)
                    .ok_or(PartitionResizeError::Overflow("genesis slot partitions"))?;
            }
        }
        let required = self.resize_pool_target(slot_partitions)?.max(
            self.config
                .consensus
                .epoch
                .num_capacity_partitions
                .unwrap_or(0),
        );
        self.add_capacity_partitions(required);
        self.assign_partition_hashes_to_pledges();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EpochBlockData, PledgeEntry};
    use eyre::Result;
    use irys_types::{
        CommitmentStatus, CommitmentTransaction, Config, ConsensusConfig, DataLedger, H256,
        IrysAddress, NodeConfig, U256, UnixTimestamp, UnixTimestampMs, hardfork_config::Fission,
        partition::PartitionAssignment, partition_packing::PartitionPacking,
        transaction::CommitmentTypeV2,
    };
    use std::collections::BTreeMap;

    fn parent() -> EpochSnapshot {
        let mut node = NodeConfig::testing();
        let c = node.consensus.get_mut();
        c.num_chunks_in_partition = 100;
        c.num_chunks_in_recall_range = 10;
        c.epoch.num_blocks_in_epoch = 6;
        c.difficulty_adjustment.difficulty_adjustment_interval = 4;
        c.difficulty_adjustment.block_time = 1;
        c.epoch.capacity_scalar = 0; // Isolate the one-time baseline from the reserve policy.
        // Above the testing count so a branch that ignores activation cannot pass.
        let fission_iterations = c
            .entropy_packing_iterations
            .checked_add(7)
            .expect("legacy packing iterations plus 7 fits in u32");
        c.hardforks.fission = Some(Fission {
            activation_timestamp: UnixTimestamp::from_secs(10),
            partition_chunks: 40,
            recall_chunks: 2,
            target_ingress_bytes_per_second: 32,
            minimum_partition_ids: 0,
            entropy_packing_iterations: fission_iterations,
            activation_difficulty: None,
        });
        let mut snapshot = EpochSnapshot {
            config: Config::new_with_random_peer_id(node),
            ..Default::default()
        };
        snapshot.add_capacity_partitions(3);
        snapshot
    }

    fn activation() -> IrysBlockHeader {
        let mut block = IrysBlockHeader::default();
        block.height = 12;
        block.timestamp = UnixTimestampMs::from_millis(10_000);
        block.block_hash = H256::repeat_byte(7);
        block.data_ledgers = vec![irys_types::DataTransactionLedger {
            ledger_id: DataLedger::Submit as u32,
            ..Default::default()
        }];
        block.vdf_limiter_info.global_step_number = 31;
        block
    }

    #[test]
    fn partition_resize_branch_baseline_replay_and_later_epochs() -> Result<()> {
        let parent = parent();
        let block = activation();
        let mut first = parent.clone();
        first.activate_partition_resize(&block)?;
        first.allocate_resize_capacity()?;
        assert_eq!(first.all_active_partitions.len(), 8); // ceil(3 * 100 / 40)
        assert_eq!(
            &first.all_active_partitions[..3],
            parent.all_active_partitions.as_slice()
        );
        assert_eq!(first.partition_resize.unwrap().sampling_origin, 32);
        assert_eq!(first.consensus_context().geometry().partition_chunks, 40);
        assert_eq!(first.consensus_context().geometry().recall_chunks, 2);
        assert_eq!(first.config.consensus.num_chunks_in_partition, 100);
        assert_eq!(
            first
                .config
                .node_config
                .consensus_config()
                .num_chunks_in_partition,
            100
        );
        let mut replay = parent.clone();
        replay.activate_partition_resize(&block)?;
        replay.allocate_resize_capacity()?;
        assert_eq!(first.all_active_partitions, replay.all_active_partitions);
        let mut later = block.clone();
        later.height = 24;
        first.activate_partition_resize(&later)?;
        first.allocate_resize_capacity()?;
        assert_eq!(first.all_active_partitions, replay.all_active_partitions);
        // A reorg selects its own parent inventory and sampling origin.
        let mut other_branch = parent.clone();
        other_branch.add_capacity_partitions(2);
        let mut other_block = block;
        other_block.block_hash = H256::repeat_byte(8);
        other_block.vdf_limiter_info.global_step_number = 50;
        other_branch.activate_partition_resize(&other_block)?;
        other_branch.allocate_resize_capacity()?;
        assert_eq!(other_branch.all_active_partitions.len(), 13);
        assert_eq!(other_branch.partition_resize.unwrap().sampling_origin, 51);
        assert!(parent.partition_resize.is_none());
        assert_eq!(parent.config.consensus.num_chunks_in_partition, 100);
        Ok(())
    }

    #[test]
    fn partition_resize_reanchors_difficulty_at_timestamp_gated_epoch() -> Result<()> {
        let mut snapshot = parent(); // epochs 6, difficulty interval 4, timestamp 10s
        let mut previous = IrysBlockHeader::default();
        previous.height = 5;
        previous.diff = irys_types::U256::MAX - irys_types::U256::from(999);
        previous.last_diff_timestamp = UnixTimestampMs::from_millis(8_000);
        let mut block = activation();
        block.height = 6;
        // Crossing the timestamp in a non-epoch block does not activate.
        assert!(
            !snapshot
                .consensus_context()
                .activates_at(5, block.timestamp_secs())
        );
        assert!(
            !snapshot
                .consensus_context()
                .activates_at(6, UnixTimestamp::from_secs(9))
        );
        let (difficulty, stats) =
            snapshot
                .consensus_context()
                .child_difficulty(6, block.timestamp, &previous);
        assert!(stats.is_none()); // no partial old-window adjustment
        assert_eq!(
            difficulty,
            snapshot
                .config
                .consensus
                .hardforks
                .fission
                .unwrap()
                .scaled_activation_difficulty(previous.diff, 10)
        );
        block.diff = difficulty;
        block.last_diff_timestamp =
            snapshot
                .consensus_context()
                .child_last_diff_timestamp(6, block.timestamp, &previous);
        assert_eq!(block.last_diff_timestamp, block.timestamp);
        snapshot.activate_partition_resize(&block)?;
        let at_eight = UnixTimestampMs::from_millis(12_000);
        assert!(
            snapshot
                .consensus_context()
                .child_difficulty(8, at_eight, &block)
                .1
                .is_none()
        );
        assert_eq!(
            snapshot
                .consensus_context()
                .child_last_diff_timestamp(8, at_eight, &block),
            block.timestamp
        );
        let at_ten = UnixTimestampMs::from_millis(14_000);
        let (next_diff, stats) = snapshot
            .consensus_context()
            .child_difficulty(10, at_ten, &block);
        assert!(stats.is_some());
        assert_eq!(next_diff, block.diff); // four blocks in four target seconds
        assert_eq!(
            snapshot
                .consensus_context()
                .child_last_diff_timestamp(10, at_ten, &block),
            at_ten
        );
        Ok(())
    }

    #[test]
    fn partition_resize_reservations_and_new_ledgers_need_no_assignees() -> Result<()> {
        let mut snapshot = parent();
        let mut block = activation();
        snapshot.activate_partition_resize(&block)?;
        snapshot.allocate_resize_slots(&block)?;
        assert_eq!(snapshot.ledgers[DataLedger::Submit].slot_count(), 1);
        // Synthetic cumulative reservation frontier, not a transaction fixture.
        block.data_ledgers[DataLedger::Submit].total_chunks = 400;
        snapshot.allocate_resize_slots(&block)?;
        assert_eq!(snapshot.ledgers[DataLedger::Submit].slot_count(), 11);
        snapshot.allocate_resize_slots(&block)?;
        assert_eq!(snapshot.ledgers[DataLedger::Submit].slot_count(), 11);
        block.height = 100_000;
        snapshot.expire_ledger_slots(&block, irys_types::hardfork_config::ForBlock::inactive());
        assert!(
            snapshot
                .ledgers
                .get_slots(DataLedger::Submit)
                .iter()
                .any(|s| s.is_expired)
        );
        snapshot.allocate_resize_slots(&block)?;
        assert_eq!(snapshot.ledgers[DataLedger::Submit].slot_count(), 11);
        // Newly activated Cascade ledgers have no header yet but receive a target reserve.
        snapshot
            .ledgers
            .activate_cascade(&snapshot.config.consensus);
        snapshot.allocate_resize_slots(&block)?;
        assert_eq!(snapshot.ledgers[DataLedger::OneYear].slot_count(), 1);
        assert_eq!(snapshot.ledgers[DataLedger::ThirtyDay].slot_count(), 1);
        snapshot.backfill_missing_partitions();
        assert!(
            snapshot
                .ledgers
                .get_slots(DataLedger::Submit)
                .iter()
                .all(|s| s.partitions.is_empty())
        );
        Ok(())
    }

    #[test]
    fn partition_resize_requires_empty_ledgers_and_honors_higher_floor() -> Result<()> {
        let mut snapshot = parent();
        let mut block = activation();
        block.data_ledgers[DataLedger::Submit].total_chunks = 1;
        assert!(matches!(
            snapshot.activate_partition_resize(&block),
            Err(EpochSnapshotError::PartitionResize(
                PartitionResizeError::NonEmptyLedgers
            ))
        ));
        assert!(snapshot.partition_resize.is_none());
        block.data_ledgers[DataLedger::Submit].total_chunks = 0;
        snapshot.activate_partition_resize(&block)?;
        snapshot
            .partition_resize
            .as_mut()
            .unwrap()
            .params
            .minimum_partition_ids = 20;
        snapshot.allocate_resize_capacity()?;
        assert_eq!(snapshot.all_active_partitions.len(), 20);
        Ok(())
    }

    #[test]
    fn partition_resize_reserve_preserves_equivalent_storage_budget() -> Result<()> {
        let mut snapshot = parent();
        let mut node = snapshot.config.node_config.clone();
        node.consensus.get_mut().epoch.capacity_scalar = 100;
        snapshot.config = Config::new_with_random_peer_id(node);
        let original = snapshot.config.consensus.clone();
        snapshot.activate_partition_resize(&activation())?;
        for old_data in [0, 2, 20, 200] {
            let budget = EpochSnapshot::get_num_capacity_partitions(
                old_data,
                &original,
                snapshot.ledgers.active_ledgers().len() as u64,
            ) * 100;
            let new_reserve = snapshot.resize_capacity_reserve(old_data * 5 / 2)? * 40;
            assert!(new_reserve >= budget && new_reserve - budget < 40);
        }
        Ok(())
    }

    /// One active pledge with no partition yet. `id` is both the address byte and the pledge id.
    fn add_pending_pledge(snapshot: &mut EpochSnapshot, id: u8) -> IrysAddress {
        let signer = IrysAddress::from([id; 20]);
        snapshot
            .commitment_state
            .pledge_commitments
            .entry(signer)
            .or_default()
            .push(PledgeEntry {
                id: H256::from([id; 32]),
                commitment_status: CommitmentStatus::Active,
                signer,
                amount: U256::zero(),
                partition_hash: None,
            });
        signer
    }

    fn parent_with_pledge() -> EpochSnapshot {
        let mut snapshot = parent();
        add_pending_pledge(&mut snapshot, 1);
        snapshot
    }

    fn sole_capacity(snapshot: &EpochSnapshot) -> PartitionAssignment {
        let mut values = snapshot
            .partition_assignments
            .capacity_partitions
            .values()
            .copied();
        let assignment = values.next().expect("one capacity assignment");
        assert!(
            values.next().is_none(),
            "expected a single capacity assignment"
        );
        assignment
    }

    fn unpledge_tx(
        config: &ConsensusConfig,
        signer: IrysAddress,
        partition_hash: H256,
    ) -> CommitmentTransaction {
        let mut tx = CommitmentTransaction::new(config);
        tx.set_signer(signer);
        tx.set_commitment_type(CommitmentTypeV2::Unpledge {
            pledge_count_before_executing: 1,
            partition_hash,
        });
        tx
    }

    #[test]
    fn stamp_follows_branch_activation() -> Result<()> {
        let base = parent_with_pledge();
        let legacy = PartitionPacking::legacy(&base.config.consensus);
        let fission = fission_packing(&base.config.consensus);
        // The fixture count must differ from legacy, or both branches look the same.
        assert_ne!(legacy, fission);

        let mut activated = base.clone();
        activated.activate_partition_resize(&activation())?;
        activated.assign_partition_hashes_to_pledges();
        assert_eq!(sole_capacity(&activated).packing, fission);

        let mut inactive = base;
        inactive.assign_partition_hashes_to_pledges();
        assert_eq!(sole_capacity(&inactive).packing, legacy);
        Ok(())
    }

    #[test]
    fn active_packing_is_legacy_before_activation() {
        let snapshot = parent();
        assert_eq!(
            snapshot.active_partition_packing(),
            PartitionPacking::legacy(&snapshot.config.consensus)
        );
    }

    #[test]
    fn slot_and_expiry_keep_packing() -> Result<()> {
        let mut snapshot = parent_with_pledge();
        snapshot.assign_partition_hashes_to_pledges();
        let legacy = PartitionPacking::legacy(&snapshot.config.consensus);
        let hash = sole_capacity(&snapshot).partition_hash;
        assert_eq!(
            snapshot.partition_assignments.capacity_partitions[&hash].packing,
            legacy
        );

        snapshot.activate_partition_resize(&activation())?;
        assert_eq!(
            snapshot.partition_assignments.capacity_partitions[&hash].packing,
            legacy
        );

        snapshot.ledgers[DataLedger::Publish].allocate_slots(1, snapshot.epoch_height);
        snapshot
            .ledgers
            .push_partition_to_slot(DataLedger::Publish, 0, hash);
        snapshot.assign_partition_to_slot(hash, DataLedger::Publish, 0);
        assert_eq!(
            snapshot.partition_assignments.data_partitions[&hash].packing,
            legacy
        );

        snapshot.return_expired_partition_to_capacity(hash);
        assert_eq!(
            snapshot.partition_assignments.capacity_partitions[&hash].packing,
            legacy
        );
        Ok(())
    }

    #[test]
    fn reassigned_partition_takes_active_packing() -> Result<()> {
        let mut snapshot = parent_with_pledge();
        snapshot.assign_partition_hashes_to_pledges();
        let hash = sole_capacity(&snapshot).partition_hash;
        let signer = snapshot.partition_assignments.capacity_partitions[&hash].miner_address;
        assert_eq!(
            snapshot.partition_assignments.capacity_partitions[&hash].packing,
            PartitionPacking::legacy(&snapshot.config.consensus)
        );

        snapshot.activate_partition_resize(&activation())?;
        snapshot.apply_unpledges(&[unpledge_tx(&snapshot.config.consensus, signer, hash)])?;
        add_pending_pledge(&mut snapshot, 2);
        snapshot.assign_partition_hashes_to_pledges();

        assert_eq!(
            snapshot.partition_assignments.capacity_partitions[&hash].packing,
            fission_packing(&snapshot.config.consensus)
        );
        Ok(())
    }

    fn fission_packing(config: &ConsensusConfig) -> PartitionPacking {
        PartitionPacking::Sha256Matrix {
            iterations: config
                .hardforks
                .fission
                .expect("fixture configures fission")
                .entropy_packing_iterations,
        }
    }

    /// Hash, miner, and packing for every assignment. A hash in both maps is a bug.
    fn assignment_records(
        snapshot: &EpochSnapshot,
    ) -> BTreeMap<H256, (IrysAddress, PartitionPacking)> {
        let data = &snapshot.partition_assignments.data_partitions;
        let capacity = &snapshot.partition_assignments.capacity_partitions;
        assert!(
            data.keys().all(|hash| !capacity.contains_key(hash)),
            "a partition is in both assignment maps"
        );
        data.values()
            .chain(capacity.values())
            .map(|assignment| {
                (
                    assignment.partition_hash,
                    (assignment.miner_address, assignment.packing),
                )
            })
            .collect()
    }

    fn epoch_header(height: u64, timestamp_ms: u128, marker: u8) -> IrysBlockHeader {
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = height;
        block.timestamp = UnixTimestampMs::from_millis(timestamp_ms);
        block.block_hash = H256::repeat_byte(marker);
        block.last_epoch_hash = H256::repeat_byte(marker.wrapping_add(1));
        for ledger in &mut block.data_ledgers {
            ledger.total_chunks = 0;
        }
        block
    }

    fn commitment(
        config: &ConsensusConfig,
        signer: IrysAddress,
        id_byte: u8,
        kind: CommitmentTypeV2,
    ) -> CommitmentTransaction {
        let mut tx = CommitmentTransaction::new(config);
        tx.set_signer(signer);
        tx.set_id(H256::repeat_byte(id_byte));
        tx.set_commitment_type(kind);
        tx
    }

    /// Pledge assigned by `perform_epoch_tasks` at activation takes the Fission count.
    /// Assignments from earlier epochs keep the legacy count. `replay_epoch_data`
    /// rebuilds the same hash, miner, and packing. Activation runs before assignment;
    /// the reverse order stamps the new pledge with the legacy count.
    #[test]
    fn activation_epoch_assigns_fission_packing_and_replay_matches() -> Result<()> {
        let mut node = NodeConfig::testing();
        let c = node.consensus.get_mut();
        c.num_chunks_in_partition = 100;
        c.num_chunks_in_recall_range = 10;
        c.epoch.num_blocks_in_epoch = 6;
        c.difficulty_adjustment.difficulty_adjustment_interval = 4;
        c.difficulty_adjustment.block_time = 1;
        // A zero scalar adds no capacity. The override is the pre-E partition.
        c.epoch.capacity_scalar = 0;
        c.epoch.num_capacity_partitions = Some(1);
        // Above the testing count so a legacy stamp cannot satisfy the Fission assertions.
        let fission_iterations = c
            .entropy_packing_iterations
            .checked_add(7)
            .expect("legacy packing iterations plus 7 fits in u32");
        c.hardforks.fission = Some(Fission {
            activation_timestamp: UnixTimestamp::from_secs(10),
            partition_chunks: 40,
            recall_chunks: 2,
            target_ingress_bytes_per_second: 32,
            minimum_partition_ids: 0,
            entropy_packing_iterations: fission_iterations,
            activation_difficulty: None,
        });
        let config = Config::new_with_random_peer_id(node);
        let legacy = PartitionPacking::legacy(&config.consensus);
        let fission = PartitionPacking::Sha256Matrix {
            iterations: fission_iterations,
        };
        assert_ne!(legacy, fission);

        let miner_before = IrysAddress::from([1; 20]);
        let miner_at_e = IrysAddress::from([2; 20]);
        let genesis_commitments = vec![
            commitment(&config.consensus, miner_before, 1, CommitmentTypeV2::Stake),
            commitment(
                &config.consensus,
                miner_before,
                2,
                CommitmentTypeV2::Pledge {
                    pledge_count_before_executing: 0,
                },
            ),
        ];
        let mut genesis = epoch_header(0, 0, 1);
        genesis.append_commitments(&genesis_commitments)?;
        // Height 6 is the epoch before E. Its timestamp is before activation.
        let before = epoch_header(6, 1_000, 2);
        let mut activation_block = epoch_header(12, 10_000, 7);
        activation_block.vdf_limiter_info.global_step_number = 31;
        let activation_commitments = vec![
            commitment(&config.consensus, miner_at_e, 3, CommitmentTypeV2::Stake),
            commitment(
                &config.consensus,
                miner_at_e,
                4,
                CommitmentTypeV2::Pledge {
                    pledge_count_before_executing: 0,
                },
            ),
        ];
        activation_block.append_commitments(&activation_commitments)?;

        let mut live = EpochSnapshot::new(genesis.clone(), genesis_commitments.clone(), &config);
        live.perform_epoch_tasks(&Some(genesis.clone()), &before, Vec::new())?;
        let pre_e = assignment_records(&live);
        assert!(
            !pre_e.is_empty(),
            "the pre-activation pledge has no assignment"
        );
        assert!(
            pre_e.values().all(|(_, packing)| *packing == legacy),
            "pre-activation assignments are not legacy: {pre_e:?}"
        );

        live.perform_epoch_tasks(
            &Some(before.clone()),
            &activation_block,
            activation_commitments.clone(),
        )?;
        assert_eq!(
            live.partition_resize
                .expect("E activates partition resize")
                .params
                .entropy_packing_iterations,
            fission_iterations
        );
        let at_e = assignment_records(&live);
        for (hash, (miner, packing)) in &pre_e {
            let (current_miner, current_packing) = at_e
                .get(hash)
                .unwrap_or_else(|| panic!("pre-activation assignment {hash} is missing after E"));
            assert_eq!(*current_miner, *miner, "{hash}");
            assert_eq!(*current_packing, legacy, "{hash}");
            assert_eq!(*packing, legacy, "{hash}");
        }
        let created: Vec<_> = at_e
            .iter()
            .filter(|(hash, _)| !pre_e.contains_key(hash))
            .collect();
        assert!(
            !created.is_empty(),
            "E created no assignment for the new pledge"
        );
        for (hash, (miner, packing)) in created {
            assert_eq!(*miner, miner_at_e, "{hash}");
            assert_eq!(*packing, fission, "{hash}");
        }

        // Same entry point as block-tree restore: genesis `new`, then `replay_epoch_data`.
        let mut replayed = EpochSnapshot::new(genesis, genesis_commitments, &config);
        replayed.replay_epoch_data(vec![
            EpochBlockData {
                epoch_block: before,
                commitments: Vec::new(),
            },
            EpochBlockData {
                epoch_block: activation_block,
                commitments: activation_commitments,
            },
        ])?;
        assert_eq!(assignment_records(&replayed), at_e);
        Ok(())
    }

    #[test]
    fn finalized_partition_resize_honors_stored_finalized_height() -> Result<()> {
        use irys_database::{
            DatabaseProvider, DatabaseProviderTestExt as _, FinalizedBlock,
            advance_finalized_block, db::IrysDatabaseExt as _,
        };
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().with_tracing().build();
        let mut snapshot = parent();
        let mut node = snapshot.config.node_config.clone();
        node.base_directory = dir.path().to_path_buf();
        node.consensus.get_mut().block_migration_depth = 1;
        node.consensus.get_mut().block_tree_depth = 5;
        snapshot.config = Config::new_with_random_peer_id(node);

        let activation_block = activation();
        snapshot.activate_partition_resize(&activation_block)?;

        let db = DatabaseProvider::for_testing(
            &snapshot.config.node_config.base_directory,
            &snapshot.config.node_config.irys_cache_data_dir(),
        )?;
        let block_index = crate::BlockIndex::new_for_testing(db.clone());
        for height in 0..=activation_block.height {
            let block_hash = if height == activation_block.height {
                activation_block.block_hash
            } else {
                H256::from_low_u64_be(height + 1)
            };
            block_index.push_item(
                &irys_types::BlockIndexItem {
                    block_hash,
                    num_ledgers: 0,
                    ledgers: vec![],
                },
                height,
            )?;
        }

        // Index tip is 12, so derived finalized_height is 12 - (5 - 1) = 8 < 12.
        assert!(snapshot.finalized_partition_resize(&block_index)?.is_none());

        // Persisting the durable FinalizedBlock record at the activation height
        // (e.g. after a stop between FCU and migration) must expose finality.
        db.update_eyre_at("advance_finalized_block", |tx| {
            advance_finalized_block(
                tx,
                &FinalizedBlock {
                    height: activation_block.height,
                    block_hash: activation_block.block_hash,
                },
            )
        })?;
        let finalized = snapshot.finalized_partition_resize(&block_index)?;
        assert_eq!(finalized, snapshot.partition_resize);
        Ok(())
    }

    /// Genesis is final from the start: a genesis activation needs no stored
    /// finalized record and no descendants.
    #[test]
    fn genesis_partition_resize_is_final_at_once() -> Result<()> {
        use irys_database::{DatabaseProvider, DatabaseProviderTestExt as _};
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().with_tracing().build();
        let mut snapshot = parent();
        let mut node = snapshot.config.node_config.clone();
        node.base_directory = dir.path().to_path_buf();
        snapshot.config = Config::new_with_random_peer_id(node);

        let mut genesis = activation();
        genesis.height = 0;
        snapshot.activate_partition_resize(&genesis)?;
        let state = snapshot.partition_resize.expect("genesis is E");
        assert_eq!(state.activation_height, 0);
        assert_eq!(state.sampling_origin, 32);

        let db = DatabaseProvider::for_testing(
            &snapshot.config.node_config.base_directory,
            &snapshot.config.node_config.irys_cache_data_dir(),
        )?;
        let block_index = crate::BlockIndex::new_for_testing(db);
        block_index.push_item(
            &irys_types::BlockIndexItem {
                block_hash: genesis.block_hash,
                num_ledgers: 0,
                ledgers: vec![],
            },
            0,
        )?;
        assert_eq!(
            snapshot.finalized_partition_resize(&block_index)?,
            Some(state)
        );
        Ok(())
    }
}
