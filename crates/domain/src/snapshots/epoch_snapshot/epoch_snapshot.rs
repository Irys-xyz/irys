#[path = "partition_resize.rs"]
mod partition_resize;

use super::{CommitmentState, PartitionAssignments, PledgeEntry, StakeEntry};
use crate::EpochBlockData;
use eyre::{Error, Result};
use irys_database::{ExpiringPartitionInfo, Ledgers};
use irys_types::Config;
use irys_types::{
    CommitmentStatus, DataLedger, H256, IrysBlockHeader, SimpleRNG, SystemLedger,
    partition::{PartitionAssignment, PartitionHash},
    partition_packing::PartitionPacking,
};
use irys_types::{
    CommitmentTransaction, ConsensusConfig, IrysAddress,
    hardfork_config::{Activation, Cascade, Delta, ForBlock},
};
use std::collections::{BTreeMap, HashSet, VecDeque};
use tracing::{debug, error, trace, warn};

/// Temporarily track all of the ledger definitions inside the epoch service actor
#[derive(Debug, Clone)]
pub struct EpochSnapshot {
    /// Branch-local Fission (partition-resize) activation, reconstructed during epoch replay.
    pub partition_resize: Option<irys_types::partition_resize::PartitionResizeState>,
    /// Protocol-managed data ledgers (one permanent, N term)
    pub ledgers: Ledgers,
    /// Tracks active mining assignments for partitions (by hash)
    pub partition_assignments: PartitionAssignments,
    /// Sequential list of activated partition hashes
    pub all_active_partitions: Vec<PartitionHash>,
    /// List of partition hashes not yet assigned to a mining address
    pub unassigned_partitions: Vec<PartitionHash>,
    /// Current partition & ledger parameters
    pub config: Config,
    /// Commitment state (all stakes and pledges) as computed at this epoch's start
    pub commitment_state: CommitmentState,
    /// The epoch block that was used to compute this snapshot
    pub epoch_block: IrysBlockHeader,
    /// The prior epoch block
    pub previous_epoch_block: Option<IrysBlockHeader>,
    /// Partition that expired with this snapshot (only happens at epoch boundaries)
    pub expired_partition_infos: Option<Vec<ExpiringPartitionInfo>>,
    /// Epoch block height this snapshot was computed for
    pub epoch_height: u64,
}

#[cfg(any(test, feature = "test-utils"))]
impl Default for EpochSnapshot {
    fn default() -> Self {
        let node_config = irys_types::NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        Self {
            ledgers: Ledgers::new(&config.consensus, ForBlock::inactive()),
            partition_assignments: PartitionAssignments::new(),
            all_active_partitions: Vec::new(),
            unassigned_partitions: Vec::new(),
            config: config.clone(),
            commitment_state: CommitmentState::default(),
            epoch_block: IrysBlockHeader::default(),
            previous_epoch_block: None,
            partition_resize: None,
            expired_partition_infos: None,
            epoch_height: IrysBlockHeader::default().height,
        }
    }
}

/// Resolution result for an `Unpledge` transaction's target hash against an `EpochSnapshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnpledgeTarget {
    /// Target matches a data or capacity partition assignment owned by the signer.
    AssignedPartition,
    /// Target matches an active, unassigned pledge (`partition_hash == None`) owned by the signer,
    /// referenced by its pledge commitment transaction ID.
    UnassignedPledge,
}

/// Reasons why the EpochSnapshot functions might fail
#[derive(Debug, thiserror::Error)]
pub enum EpochSnapshotError {
    /// Catchall error until more detailed errors are added
    #[error("internal epoch snapshot error")]
    InternalError,
    /// The partition-resize transition at this epoch is invalid
    #[error(transparent)]
    PartitionResize(#[from] irys_types::partition_resize::PartitionResizeError),
    /// Attempted to do epoch tasks on a block that was not an epoch block
    #[error("target block is not an epoch boundary")]
    NotAnEpochBlock,
    /// Provided an incorrect previous epoch block
    #[error("provided previous epoch block does not match snapshot history")]
    IncorrectPreviousEpochBlock,
    /// Validation of commitments failed
    #[error("validation of epoch commitments failed: {0}")]
    InvalidCommitments(String),
    /// Unpledge targeted partition not found in assignments
    #[error(
        "unpledge target partition {partition_hash:?} for signer {signer:?} not found in assignments"
    )]
    UnpledgeTargetNotFound {
        partition_hash: H256,
        signer: IrysAddress,
    },
    /// Unpledge signer does not match assignment owner
    #[error(
        "unpledge signer mismatch for partition {partition_hash:?}: expected {expected:?}, got {actual:?}"
    )]
    UnpledgeSignerMismatch {
        partition_hash: H256,
        expected: IrysAddress,
        actual: IrysAddress,
    },
    /// Inconsistent state: partition appears in both capacity and data maps
    #[error("partition {partition_hash:?} present in both capacity and data assignments")]
    UnpledgeTargetInBothMaps { partition_hash: H256 },
    /// Unstake signer does not have an active stake
    #[error("unstake signer {signer:?} is not currently staked")]
    UnstakeSignerNotStaked { signer: IrysAddress },
    /// Unstake attempted while pledges still active
    #[error("unstake for signer {signer:?} has active pledges: {remaining}")]
    UnstakeHasActivePledges { signer: IrysAddress, remaining: u64 },
    /// UpdateRewardAddress signer does not have an active stake
    #[error("update reward address signer {signer:?} is not currently staked")]
    UpdateRewardAddressSignerNotStaked { signer: IrysAddress },
}

impl EpochSnapshot {
    /// Create a new instance of the epoch service actor
    pub fn new(
        genesis_block: IrysBlockHeader,
        commitments: Vec<CommitmentTransaction>,
        config: &Config,
    ) -> Self {
        let cascade = config
            .consensus
            .hardforks
            .cascade_for_block(genesis_block.timestamp_secs());
        let mut new_self = Self {
            ledgers: Ledgers::new(&config.consensus, cascade),
            partition_assignments: PartitionAssignments::new(),
            all_active_partitions: Vec::new(),
            unassigned_partitions: Vec::new(),
            config: config.clone(),
            commitment_state: Default::default(),
            epoch_block: genesis_block.clone(),
            previous_epoch_block: None,
            partition_resize: None,
            expired_partition_infos: None,
            epoch_height: genesis_block.height,
        };

        match new_self.perform_epoch_tasks(&None, &genesis_block, commitments) {
            Ok(_) => debug!("Initialized Epoch Snapshot"),
            Err(e) => {
                panic!("Error performing init tasks {:?}", e);
            }
        }

        new_self
    }

    /// Resolves a miner address to their configured reward address.
    /// Returns the reward_address from the stake entry if present, falling back to miner_address
    /// if there is no stake entry.
    pub fn resolve_reward_address(&self, miner_address: IrysAddress) -> IrysAddress {
        self.commitment_state
            .stake_commitments
            .get(&miner_address)
            .map(|entry| entry.reward_address)
            .unwrap_or(miner_address)
    }

    pub fn replay_epoch_data(
        &mut self,
        epoch_replay_data: Vec<EpochBlockData>,
    ) -> eyre::Result<()> {
        // Initialize as None for the first iteration
        let mut previous_epoch_block: Option<IrysBlockHeader> = self.previous_epoch_block.clone();

        for replay_data in epoch_replay_data {
            let block_header = replay_data.epoch_block;
            let commitments = replay_data.commitments;

            match self.perform_epoch_tasks(&previous_epoch_block, &block_header, commitments) {
                Ok(_expired_partition_hashes) => debug!("Processed replay epoch block"),
                Err(e) => {
                    return Err(eyre::eyre!("Error performing epoch tasks {:?}", e));
                }
            }

            // Store the owned block_header, not a reference
            previous_epoch_block = Some(block_header);
        }

        Ok(())
    }

    fn validate_commitments(
        block_header: &IrysBlockHeader,
        commitments: &[CommitmentTransaction],
    ) -> eyre::Result<()> {
        // Extract the commitments ledger from the system ledgers in the epoch block
        let commitment_ledger = block_header
            .system_ledgers
            .iter()
            .find(|b| b.ledger_id == SystemLedger::Commitment);

        // Verify that each commitment transaction ID referenced in the commitments ledger has a
        // corresponding commitment transaction in the replay data
        if let Some(commitment_ledger) = commitment_ledger {
            // Ensure the counts match exactly - no extra commitments allowed
            if commitment_ledger.tx_ids.len() != commitments.len() {
                return Err(eyre::eyre!(
                    "Commitment count mismatch for block {:?}: ledger has {} commitments, but {} commitments provided",
                    block_header.block_hash,
                    commitment_ledger.tx_ids.len(),
                    commitments.len()
                ));
            }

            // Verify each commitment transaction ID in the ledger has a corresponding commitment
            for txid in commitment_ledger.tx_ids.iter() {
                // If we can't find the commitment transaction for a referenced txid, return an error
                if !commitments.iter().any(|c| c.id() == *txid) {
                    return Err(eyre::eyre!(
                        "Missing commitment transaction {} for block {}",
                        txid,
                        block_header.block_hash
                    ));
                }
            }

            // Also check the other way around to verify each provided commitment is referenced in
            // the ledger (no extra commitments)
            for commitment in commitments.iter() {
                if !commitment_ledger.tx_ids.contains(&commitment.id()) {
                    return Err(eyre::eyre!(
                        "Extra commitment transaction {} not referenced in block {} ledger",
                        commitment.id(),
                        block_header.block_hash
                    ));
                }
            }
        } else {
            // If no commitment ledger exists, there should be no commitments provided
            if !commitments.is_empty() {
                return Err(eyre::eyre!(
                    "Block {} has no commitment ledger, but {} commitments were provided",
                    block_header.block_hash,
                    commitments.len()
                ));
            }
        }
        Ok(())
    }

    fn is_epoch_block(&self, block_header: &IrysBlockHeader) -> Result<(), EpochSnapshotError> {
        if !block_header
            .height
            .is_multiple_of(self.config.consensus.epoch.num_blocks_in_epoch)
        {
            error!(
                "Not an epoch block height: {} num_blocks_in_epoch: {}",
                block_header.height, self.config.consensus.epoch.num_blocks_in_epoch
            );
            return Err(EpochSnapshotError::NotAnEpochBlock);
        }
        Ok(())
    }

    /// Main worker function
    #[tracing::instrument(level = "trace", skip_all, err, fields(
        block.hash = ?new_epoch_block.block_hash
    ))]
    pub fn perform_epoch_tasks(
        &mut self,
        previous_epoch_block: &Option<IrysBlockHeader>,
        new_epoch_block: &IrysBlockHeader,
        new_epoch_commitments: Vec<CommitmentTransaction>,
    ) -> Result<(), EpochSnapshotError> {
        // Validate the epoch blocks
        self.is_epoch_block(new_epoch_block)?;

        self.epoch_height = new_epoch_block.height;

        // Skip previous block validation for genesis block (height 0)
        if new_epoch_block.height <= self.config.consensus.epoch.num_blocks_in_epoch {
            // Continue with validation logic for commitments
        } else {
            // For non-genesis blocks, previous epoch block must exist and have correct height
            let prev_block = previous_epoch_block
                .as_ref()
                .ok_or(EpochSnapshotError::IncorrectPreviousEpochBlock)?;

            // Validate the previous epoch block is the correct height
            if prev_block.height + self.config.consensus.epoch.num_blocks_in_epoch
                != new_epoch_block.height
            {
                return Err(EpochSnapshotError::IncorrectPreviousEpochBlock);
            }
        }

        // Validate the commitments
        Self::validate_commitments(new_epoch_block, &new_epoch_commitments)
            .map_err(|e| EpochSnapshotError::InvalidCommitments(e.to_string()))?;

        debug!(
            block.height = new_epoch_block.height,
            block.hash = %new_epoch_block.block_hash,
            "\u{001b}[32mProcessing epoch block\u{001b}[0m"
        );

        self.epoch_block = new_epoch_block.clone();
        self.previous_epoch_block = previous_epoch_block.clone();

        // The retention `last_height` refresh gates on Cascade activation; the
        // "this slot has canonical data" marker is updated unconditionally so
        // post-Cascade expiry can distinguish written slots from empty preallocations
        // (pre-Cascade, allocation-aged unwritten slots still expire).
        let cascade = self
            .config
            .consensus
            .hardforks
            .cascade_for_block(new_epoch_block.timestamp_secs());

        // Activate Cascade hardfork ledgers at the activation epoch boundary
        if cascade.is_active() {
            self.ledgers.activate_cascade(&self.config.consensus);
        }

        self.compute_commitment_state(&new_epoch_commitments);

        // Before genesis init: when genesis is activation block E, the chain
        // starts as if Fission was always active. There is no legacy pool to
        // preserve, and genesis init sizes the pool and stamps packing under
        // the Fission rules.
        self.activate_partition_resize(new_epoch_block)?;

        self.try_genesis_init(new_epoch_block)?;

        // Epoch-aligned, like the Cascade gate above, but only for slot seeding:
        // the epoch block's own timestamp gates `allocate_additional_ledger_slots`.
        // Other Delta changes resolve at each block's own timestamp.
        let delta = self
            .config
            .consensus
            .hardforks
            .delta_for_block(new_epoch_block.timestamp_secs());

        if self.partition_resize.is_some() {
            self.allocate_resize_slots(new_epoch_block)?;
        } else {
            self.allocate_additional_ledger_slots(previous_epoch_block, new_epoch_block, delta);
        }

        // Update the canonical write window AFTER allocation (so this epoch's
        // new slots exist) and BEFORE expiry (so freshly-written slots aren't
        // expired this same epoch). The "was ever written" marker is always
        // updated; only the last-write-height refresh is Cascade-gated.
        //
        // LOCKSTEP: the recycle set produced here (touch then `expire_ledger_slots`
        // on this post-touch snapshot) MUST equal the set the fee model settles,
        // which `block_producer::ledger_expiry` derives by calling
        // `get_expiring_partition_info` on the PARENT snapshot with the same
        // window exclusion. The last-height refresh above and that exclusion are
        // gated on this same `cascade` state (the new epoch block's Cascade
        // status); if one is gated and the other isn't they diverge — a slot
        // would recycle here yet still be settled, or vice versa. Keep the two
        // gates aligned.
        self.touch_active_ledger_slots(previous_epoch_block, new_epoch_block, cascade);

        self.expire_ledger_slots(new_epoch_block, cascade);

        self.apply_unpledges(&new_epoch_commitments)?;

        self.apply_unstakes(&new_epoch_commitments)?;

        self.apply_update_reward_addresses(&new_epoch_commitments)?;

        self.backfill_missing_partitions();

        if self.partition_resize.is_some() {
            self.allocate_resize_capacity()?;
        } else {
            self.allocate_additional_capacity();
        }

        self.assign_partition_hashes_to_pledges();

        Ok(())
    }

    /// Applies unstake operations found in a set of epoch commitments.
    ///
    /// Behavior:
    /// - For each Unstake commitment, verify the signer has no remaining pledges
    ///   (after unpledges were applied). If any remain, return an error to invalidate the epoch.
    /// - Remove the signer's stake from the commitment state; failure to find a stake is an error.
    pub fn apply_unstakes(
        &mut self,
        commitments: &[CommitmentTransaction],
    ) -> Result<(), EpochSnapshotError> {
        for commitment in commitments {
            let irys_types::CommitmentTypeV2::Unstake = &commitment.commitment_type() else {
                continue;
            };
            let signer = commitment.signer();

            // Effective pledges after unpledges applied
            let remaining = self
                .commitment_state
                .pledge_commitments
                .get(&signer)
                .map(|v| v.len() as u64)
                .unwrap_or(0);
            if remaining > 0 {
                return Err(EpochSnapshotError::UnstakeHasActivePledges { signer, remaining });
            }

            // Remove stake entry; error if not found
            let existed = self.commitment_state.stake_commitments.remove(&signer);
            if existed.is_none() {
                return Err(EpochSnapshotError::UnstakeSignerNotStaked { signer });
            }

            debug!(tx.signer = %signer, "unstake_applied");
        }
        Ok(())
    }

    /// Applies update reward address operations found in a set of epoch commitments.
    ///
    /// Behavior:
    /// - Verifies the signer has an active stake before applying.
    /// - Updates the stake entry's reward_address field to the new address.
    /// - Panics if duplicate signers are detected (CommitmentSnapshot guarantees uniqueness).
    pub fn apply_update_reward_addresses(
        &mut self,
        commitments: &[CommitmentTransaction],
    ) -> Result<(), EpochSnapshotError> {
        let mut seen_signers: HashSet<IrysAddress> = HashSet::new();

        for commitment in commitments {
            let irys_types::CommitmentTypeV2::UpdateRewardAddress { new_reward_address } =
                &commitment.commitment_type()
            else {
                continue;
            };
            let signer = commitment.signer();

            // Panic on duplicate - CommitmentSnapshot should guarantee uniqueness
            assert!(
                seen_signers.insert(signer),
                "Data consistency fault: multiple UpdateRewardAddress transactions for signer {}",
                signer
            );

            let stake_entry = self
                .commitment_state
                .stake_commitments
                .get_mut(&signer)
                .ok_or(EpochSnapshotError::UpdateRewardAddressSignerNotStaked { signer })?;

            stake_entry.reward_address = *new_reward_address;

            debug!(
                tx.signer = %signer,
                tx.new_reward_address = %new_reward_address,
                "update_reward_address_applied"
            );
        }
        Ok(())
    }

    /// Initializes genesis state when a genesis block is processed for the first time
    ///
    /// This function performs critical one-time setup when processing the genesis block:
    /// 1. Stores the genesis epoch hash
    /// 2. Allocates initial slots for each data ledger
    /// 3. Creates the necessary capacity partitions based on data partitions
    /// 4. Assigns capacity partitions to pledge commitments
    ///
    /// The function only executes if:
    /// - No active partitions exist yet (indicating first run)
    /// - The block is a genesis block
    ///
    /// When genesis is Fission's activation block, the Fission rules size the
    /// slots and the pool instead (`resize_genesis_init`).
    ///
    /// # Arguments
    /// * `new_epoch_block` - The genesis block to initialize from
    fn try_genesis_init(
        &mut self,
        new_epoch_block: &IrysBlockHeader,
    ) -> Result<(), EpochSnapshotError> {
        if self.all_active_partitions.is_empty() && new_epoch_block.is_genesis() {
            debug!("Performing genesis init");
            if self.partition_resize.is_some() {
                return self.resize_genesis_init(new_epoch_block);
            }
            // Allocate 1 slot to each active ledger and calculate the number of partitions
            let mut num_data_partitions = 0;
            let active_ledgers = self.ledgers.active_ledgers();
            {
                // Create a scope for the write lock to expire with
                for ledger in &active_ledgers {
                    debug!("Allocating 1 slot for {:?}", ledger);
                    num_data_partitions +=
                        self.ledgers[*ledger].allocate_slots(1, new_epoch_block.height);
                }
            }

            // Calculate the total number of capacity partitions
            let projected_capacity_parts = Self::get_num_capacity_partitions(
                num_data_partitions,
                &self.config.consensus,
                active_ledgers.len() as u64,
            );

            // Determine the number of capacity partitions to create
            // We take the greater of:
            // 1. The config override (if specified)
            // 2. The projected number calculated from data partitions
            self.add_capacity_partitions(std::cmp::max(
                self.config
                    .consensus
                    .epoch
                    .num_capacity_partitions
                    .unwrap_or(projected_capacity_parts),
                projected_capacity_parts,
            ));

            // Assign capacity partition hashes to genesis pledge commitments
            // In previous single-node testnet, these were automatically assigned to the local node
            // Now, with multi-node support, we explicitly assign them to pledge commitments
            // This ensures backfill_missing_partitions() has properly assigned partitions
            // available for data ledger slots during genesis perform_epoch_tasks()
            self.assign_partition_hashes_to_pledges();
        } else {
            debug!(
                "Skipping genesis init - active parts empty? {}, epoch height: {}",
                self.all_active_partitions.is_empty(),
                new_epoch_block.height
            );
        }
        Ok(())
    }

    /// Loops through all ledgers and looks for slots that are older
    /// than their configured epoch length. Marks them expired and stores
    /// the expired partition hashes in the epoch snapshot.
    fn expire_ledger_slots(
        &mut self,
        new_epoch_block: &IrysBlockHeader,
        cascade: ForBlock<Cascade>,
    ) {
        let epoch_height = new_epoch_block.height;
        // Same write-frontier inputs as `touch_active_ledger_slots`: the new
        // epoch block's cumulative per-ledger totals.
        let expired_partitions: Vec<ExpiringPartitionInfo> = self.ledgers.expire_partitions(
            epoch_height,
            cascade,
            |ledger| new_epoch_block.ledger_total_chunks(ledger),
            self.partition_chunks(),
        );

        // The list describes this epoch only. The snapshot is cloned from the previous
        // epoch, so clear it, or the previous epoch's expiries are reported again.
        if expired_partitions.is_empty() {
            self.expired_partition_infos = None;
            return;
        }

        // Expired partitions return to the snapshot's global capacity set.
        // The storage module service sees them as capacity in the next
        // assignment update and leaves the ledger slot, keeping the entropy.
        for partition_info in expired_partitions.iter() {
            self.return_expired_partition_to_capacity(partition_info.partition_hash);
        }

        self.expired_partition_infos = Some(expired_partitions);
    }

    /// Loops though all the ledgers both perm and term, checking to see if any
    /// require additional ledger slots added to accommodate data ingress.
    fn allocate_additional_ledger_slots(
        &mut self,
        previous_epoch_block: &Option<IrysBlockHeader>,
        new_epoch_block: &IrysBlockHeader,
        delta: Activation<Delta>,
    ) {
        for ledger in self.ledgers.active_ledgers() {
            // Skip ledgers not present in the block (e.g. pre-hardfork blocks)
            if !new_epoch_block
                .data_ledgers
                .iter()
                .any(|l| l.ledger_id == ledger as u32)
            {
                // A ledger activated by THIS epoch block cannot appear in its
                // own header: the producer derives the header ledger set from
                // the parent epoch snapshot, which still predates the
                // activation. Seed the ledger's first slots here so the epoch
                // that activates it can also serve it — blocks in that epoch
                // already accept data for it, and the header only catches up an
                // epoch later.
                //
                // Slots only. The partitions come from
                // `backfill_missing_partitions`, which draws from the
                // already-pledged capacity pool and leaves a slot empty if that
                // pool is exhausted — capacity minting runs after it. Unlike
                // genesis init, which mints capacity and assigns pledges before
                // the shared backfill, this path has no such guarantee.
                //
                // `slot_count() == 0` never recurs once seeded: slots are
                // marked expired, never removed.
                if let Activation::Active(delta) = delta
                    && self.ledgers[ledger].slot_count() == 0
                {
                    let slots = delta.initial_slots_per_new_ledger.get();
                    debug!(
                        "Seeding {} slots for newly activated ledger {:?}",
                        slots, ledger
                    );
                    self.ledgers[ledger].allocate_slots(slots, new_epoch_block.height);
                }
                continue;
            }
            let part_slots =
                self.calculate_additional_slots(previous_epoch_block, new_epoch_block, ledger);
            debug!("Allocating {} slots for ledger {:?}", &part_slots, &ledger);
            self.ledgers[ledger].allocate_slots(part_slots, new_epoch_block.height);
        }
    }

    /// Refreshes `last_height` for every slot that received canonical data this
    /// epoch, so each slot's expiry counts from the last write into it rather
    /// than from its allocation. The newly-written chunk window is the delta of
    /// the per-ledger cumulative `total_chunks` between the previous and current
    /// epoch blocks (the same values `calculate_additional_slots` reads).
    ///
    /// Caller passes whether the last-write-height refresh is Cascade-active.
    fn touch_active_ledger_slots(
        &mut self,
        previous_epoch_block: &Option<IrysBlockHeader>,
        new_epoch_block: &IrysBlockHeader,
        refresh_last_height: ForBlock<Cascade>,
    ) {
        let chunks_per_slot = self.partition_chunks();
        for ledger in self.ledgers.active_ledgers() {
            let new_total = new_epoch_block.ledger_total_chunks(ledger);
            let prev_total = previous_epoch_block
                .as_ref()
                .map_or(0, |b| b.ledger_total_chunks(ledger));

            self.ledgers.touch_filled_slots(
                ledger,
                prev_total,
                new_total,
                chunks_per_slot,
                new_epoch_block.height,
                refresh_last_height,
            );
        }
    }

    /// Based on the amount of data in each ledger, this function calculates
    /// the number of partitions the protocol should be managing and allocates
    /// additional partitions (and their state) as needed.
    fn allocate_additional_capacity(&mut self) {
        debug!("Allocating additional capacity");
        // Calculate total number of active partitions based on the amount of data stored
        let pa = &self.partition_assignments;
        let num_data_partitions = pa.data_partitions.len() as u64;
        let num_capacity_partitions = Self::get_num_capacity_partitions(
            num_data_partitions,
            &self.config.consensus,
            self.ledgers.active_ledgers().len() as u64,
        );
        let total_parts = num_capacity_partitions + num_data_partitions;

        // Add additional capacity partitions as needed
        if total_parts > self.all_active_partitions.len() as u64 {
            let parts_to_add = total_parts - self.all_active_partitions.len() as u64;
            self.add_capacity_partitions(parts_to_add);
        }
    }

    /// Visits all of the slots in all of the ledgers and see if the need
    /// capacity partitions assigned to maintain their replica counts
    fn backfill_missing_partitions(&mut self) {
        debug!("Backfilling missing partitions...");
        // Start with a sorted list of capacity partitions (sorted by hash)
        // Now collecting both the hash and the partition assignment

        let mut capacity_partitions: Vec<(H256, PartitionAssignment)> = self
            .partition_assignments
            .capacity_partitions
            .iter()
            .map(|(hash, assignment)| (*hash, *assignment))
            .collect();

        // Sort partitions by hash using `sort_unstable_by_key` for better performance.
        // Stability isn't needed/affected as each partition hash is unique.
        capacity_partitions.sort_unstable_by_key(|(hash, _)| *hash);

        // Use the previous epoch hash as a seed/entropy to the prng
        let seed = self.epoch_block.last_epoch_hash.to_u32();
        debug!("RNG seed: {}", self.epoch_block.last_epoch_hash);
        let mut rng = SimpleRNG::new(seed);

        // Loop though all of the active ledgers processing their slot needs
        for ledger in self.ledgers.active_ledgers() {
            self.process_slot_needs(ledger, &mut capacity_partitions, &mut rng);
        }
    }

    /// Process slot needs for a given ledger, assigning partitions to each slot
    /// as needed. Accounts for not assigning the same mining address to multiple
    /// replicas of a single slot.
    #[tracing::instrument(level = "trace", skip_all, fields(ledger = ?ledger))]
    pub fn process_slot_needs(
        &mut self,
        ledger: DataLedger,
        capacity_partitions: &mut Vec<(H256, PartitionAssignment)>,
        rng: &mut SimpleRNG,
    ) {
        debug!("Processing slot needs for ledger {:?}", &ledger);
        // Get slot needs for the specified ledger
        let slot_needs = self.ledgers.get_slot_needs(ledger);

        // Iterate over slots that need partitions and assign them
        for (slot_index, num_needed) in slot_needs {
            // Build a set of the mining addresses already assigned to this slot
            let slot = self
                .ledgers
                .get_slots(ledger)
                .get(slot_index)
                .expect("slot index should exist in the ledger");

            let mut assigned_addresses: HashSet<_> = HashSet::new();
            for partition_hash in &slot.partitions {
                let pa = self
                    .get_data_partition_assignment(*partition_hash)
                    .expect("a partition in a data ledger slot should have a partition assignment");

                assigned_addresses.insert(pa.miner_address);
            }

            // Create a slot specific view of the capacity partitions
            let mut slot_capacity_partitions = capacity_partitions.clone();

            // Filter out any mining addresses already in the slot from the slot specific capacity view
            slot_capacity_partitions.retain(|(_, partition_assignment)| {
                !assigned_addresses.contains(&partition_assignment.miner_address)
            });

            for _ in 0..num_needed {
                if slot_capacity_partitions.is_empty() {
                    warn!(
                        "No available capacity partitions (needs {}) for slot {} of ledger {:?}",
                        &num_needed, &slot_index, &ledger
                    );
                    break; // Exit if no more available hashes
                }

                // Pick a random capacity partition hash and assign it
                let part_index = rng.next_range(slot_capacity_partitions.len() as u32) as usize;
                let (partition_hash, pa) = slot_capacity_partitions.swap_remove(part_index);

                // Update local PartitionAssignment state and add to data_partitions
                self.assign_partition_to_slot(partition_hash, ledger, slot_index);

                // Remove any partitions belonging to the assigned miner from the slot capacity view
                // So no more partitions from this miner will be assigned to this slot
                slot_capacity_partitions
                    .retain(|(_, part_assign)| part_assign.miner_address != pa.miner_address);

                // Remove the specific assigned partition hash from the global capacity partitions list
                capacity_partitions.retain(|(part_hash, _)| (*part_hash) != partition_hash);

                // Push the newly assigned partition hash to the appropriate slot
                // in the ledger
                debug!(
                    "Assigning partition hash {} to slot {} for {:?} addr: {}",
                    partition_hash, &slot_index, &ledger, pa.miner_address
                );

                self.ledgers
                    .push_partition_to_slot(ledger, slot_index, partition_hash);
            }
        }
    }

    /// Computes active capacity partitions available for pledges based on
    /// data partitions and scaling factor
    pub fn get_num_capacity_partitions(
        num_data_partitions: u64,
        config: &ConsensusConfig,
        num_active_ledgers: u64,
    ) -> u64 {
        // Every active ledger needs at least one slot filled with data partitions
        let min_count = num_active_ledgers * config.num_partitions_per_slot.get();
        Self::capacity_partitions_for_demand(
            num_bigfloat::BigFloat::from_u64(num_data_partitions),
            min_count,
            config,
        )
        .expect("ceiled value must be in 0..=u64::MAX")
    }

    /// The capacity reserve rounding pipeline, shared by the legacy policy above
    /// and the partition-resize reserve (`resize_capacity_reserve`), which feeds
    /// it a fractional demand measured in original-size partitions. Floors
    /// `demand` at `min_count`, then `ceil(trunc3(trunc3(log10(base)) * scalar))`.
    /// Consensus-critical: every truncation happens here exactly once, in this
    /// order. `None` only if the ceiled value does not fit a `u64`.
    fn capacity_partitions_for_demand(
        demand: num_bigfloat::BigFloat,
        min_count: u64,
        config: &ConsensusConfig,
    ) -> Option<u64> {
        use num_bigfloat::BigFloat;

        // Deterministic computation using num-bigfloat (pure Rust, ~40 decimal digits).
        // Integers convert exactly, so this is the legacy integer `max` for whole demands.
        let minimum = BigFloat::from_u64(min_count);
        let base_f = if demand > minimum { demand } else { minimum };
        let log10 = base_f.log10();
        let trunc = bigfloat_truncate_to_3_decimals(&log10);

        let scalar = BigFloat::from_u64(config.epoch.capacity_scalar);
        let scaled = trunc * scalar;
        let scaled_trunc = bigfloat_truncate_to_3_decimals(&scaled);

        // Deterministic ceil to integer, then convert to u64
        scaled_trunc.ceil().to_u64()
    }

    /// Adds new capacity partition hashes to the protocols pool of active partition hashes. This
    /// follows the process of sequentially hashing the previous partitions
    /// hash to compute the next partitions hash.
    fn add_capacity_partitions(&mut self, parts_to_add: u64) {
        let mut prev_partition_hash = match self.all_active_partitions.last() {
            Some(last_hash) => *last_hash,
            None => self.epoch_block.last_epoch_hash,
        };

        debug!("Adding {} capacity partitions", &parts_to_add);
        // Compute the partition hashes for all of the added partitions
        for _i in 0..parts_to_add {
            let next_part_hash = H256(hash_sha256(&prev_partition_hash.0).unwrap());
            trace!(
                "Adding partition with hash: {} (prev: {})",
                next_part_hash, prev_partition_hash
            );
            self.all_active_partitions.push(next_part_hash);
            // All partition_hashes begin as unassigned capacity partitions
            self.unassigned_partitions.push(next_part_hash);
            prev_partition_hash = next_part_hash;
        }
    }

    // Updates PartitionAssignment information about a partition hash, marking
    // it as expired (or unassigned to a slot in a data ledger)
    fn return_expired_partition_to_capacity(&mut self, partition_hash: H256) {
        // Convert data partition to capacity partition if it exists
        if let Some(mut assignment) = self
            .partition_assignments
            .data_partitions
            .remove(&partition_hash)
        {
            // Remove the partition hash from the slots state
            let ledger: DataLedger = DataLedger::try_from(assignment.ledger_id.unwrap()).unwrap();
            let partition_hash = assignment.partition_hash;
            let slot_index = assignment.slot_index.unwrap();
            self.ledgers
                .remove_partition_from_slot(ledger, slot_index, &partition_hash);

            // Clear ledger assignment
            assignment.ledger_id = None;
            assignment.slot_index = None;

            // Return the partition hash to the capacity pool
            self.partition_assignments
                .capacity_partitions
                .insert(partition_hash, assignment);
        }
    }

    /// Takes a capacity partition hash and updates its `PartitionAssignment`
    /// state to indicate it is part of a data ledger
    fn assign_partition_to_slot(
        &mut self,
        partition_hash: H256,
        ledger: DataLedger,
        slot_index: usize,
    ) {
        debug!(
            "Assigning partition {} to slot {} of ledger {:?}",
            &partition_hash, &slot_index, &ledger
        );
        if let Some(mut assignment) = self
            .partition_assignments
            .capacity_partitions
            .remove(&partition_hash)
        {
            assignment.ledger_id = Some(ledger as u32);
            assignment.slot_index = Some(slot_index);
            self.partition_assignments
                .data_partitions
                .insert(partition_hash, assignment);
        }
    }

    /// Calculate partition slots to add to a ledger based on current utilization and growth rate
    ///
    /// This function implements the dynamic capacity management algorithm with two strategies:
    /// 1. Threshold-based: Adds slots when current utilization approaches capacity limit
    /// 2. Growth-based: Adds slots based on data ingress rate from previous epoch
    ///
    /// @param previous_epoch_block Optional header from previous epoch for growth calculation (can be None if genesis block is previous)
    /// @param new_epoch_block Current epoch header containing ledger state
    /// @param ledger Target data ledger to evaluate for expansion
    /// @return Number of partition slots to add
    fn calculate_additional_slots(
        &self,
        previous_epoch_block: &Option<IrysBlockHeader>,
        new_epoch_block: &IrysBlockHeader,
        ledger: DataLedger,
    ) -> u64 {
        // Get current ledger state
        let data_ledger = &self.ledgers[ledger];
        let num_slots = data_ledger.slot_count() as u64;

        let num_chunks_in_partition = self.partition_chunks();

        // Ledger Partitioning Model:
        //
        // - Ledgers are divided into 16TB "slots" containing the canonical data
        // - Each slot is replicated across multiple "partitions" stored by different miners
        // - Ledger capacity is calculated from canonical data size, not total replica storage
        // - New slots are added when canonical data approaches capacity limits
        //
        // Example: A ledger with 32TB of data uses 2 slots, regardless of whether
        // there are 2 or 10 partition replicas of each slot across the network.
        let max_ledger_capacity = num_slots * num_chunks_in_partition;

        // Safe lookup: the ledger may not exist in the block header (e.g. pre-Cascade blocks)
        let ledger_size = new_epoch_block
            .data_ledgers
            .iter()
            .find(|dl| dl.ledger_id == ledger as u32)
            .map(|dl| dl.total_chunks)
            .unwrap_or(0);

        // STRATEGY 1: Threshold-based capacity expansion
        // Add slots when utilization reaches within half partition of max capacity
        let add_capacity_threshold =
            max_ledger_capacity.saturating_sub(num_chunks_in_partition / 2);

        let mut slots_to_add: u64 = 0;
        if ledger_size >= add_capacity_threshold {
            slots_to_add = 2;
        }

        // STRATEGY 2: Growth-based capacity expansion
        // Add slots proportional to data ingress rate from previous epoch
        if new_epoch_block.height >= self.config.consensus.epoch.num_blocks_in_epoch {
            let previous_ledger_size = previous_epoch_block.as_ref().map_or(0, |prev| {
                prev.data_ledgers
                    .iter()
                    .find(|dl| dl.ledger_id == ledger as u32)
                    .map(|dl| dl.total_chunks)
                    .unwrap_or(0)
            });

            let data_added = ledger_size.saturating_sub(previous_ledger_size);

            // If data added exceeds a full partition, scale capacity proportionally
            if data_added > num_chunks_in_partition {
                slots_to_add += u64::div_ceil(data_added, num_chunks_in_partition);
            }
        }

        slots_to_add
    }

    /// Computes the commitment state based on an epoch block and commitment transactions
    ///
    /// This function processes stake and pledge commitments to build a complete
    /// commitment state representation. It validates that all commitment references
    /// in the ledger have corresponding transaction data.
    pub fn compute_commitment_state(&mut self, commitments: &[CommitmentTransaction]) {
        // Categorize commitments by their type for separate processing
        let mut stake_commitments: Vec<&CommitmentTransaction> = Vec::new();
        let mut pledge_commitments: Vec<&CommitmentTransaction> = Vec::new();
        for commitment_tx in commitments.iter() {
            match commitment_tx.commitment_type() {
                irys_types::CommitmentTypeV2::Stake => stake_commitments.push(commitment_tx),
                irys_types::CommitmentTypeV2::Pledge { .. } => {
                    pledge_commitments.push(commitment_tx)
                }
                // Unpledges are handled by `apply_unpledges()` during epoch processing
                irys_types::CommitmentTypeV2::Unpledge { .. } => {}
                // Unstakes are applied in `apply_unstakes()` after pledges have been processed
                irys_types::CommitmentTypeV2::Unstake => {}
                // UpdateRewardAddress is handled by `apply_update_reward_addresses()` during epoch processing
                irys_types::CommitmentTypeV2::UpdateRewardAddress { .. } => {}
            }
        }

        // Process stake commitments - these represent miners joining the network
        for stake_commitment in stake_commitments {
            // Register the commitment in the state
            // Assumption: Commitments are pre-validated, so we don't check for duplicates
            let value = StakeEntry {
                id: stake_commitment.id(),
                commitment_status: CommitmentStatus::Active,
                signer: stake_commitment.signer(),
                amount: stake_commitment.value(),
                // Initialize reward_address to signer - can be updated via UpdateRewardAddress tx
                reward_address: stake_commitment.signer(),
            };
            self.commitment_state
                .stake_commitments
                .insert(stake_commitment.signer(), value);
        }

        // Process pledge commitments - miners committing resources to the network
        for pledge_commitment in pledge_commitments {
            let address = pledge_commitment.signer();

            // Skip pledges that don't have a corresponding active stake
            // This ensures only staked miners can make pledges
            if !self
                .commitment_state
                .stake_commitments
                .get(&address)
                .is_some_and(|c| c.commitment_status == CommitmentStatus::Active)
            {
                panic!("Invalid commitments found in epoch block");
            }

            // Create the state entry for the pledge commitment
            let value = PledgeEntry {
                id: pledge_commitment.id(),
                commitment_status: CommitmentStatus::Active,
                signer: pledge_commitment.signer(),
                amount: pledge_commitment.value(),
                partition_hash: None, // Assigned later via assign_partition_hashes_to_pledges
            };

            // Add the pledge state to the signer's collection (or create a new collection if first pledge)
            self.commitment_state
                .pledge_commitments
                .entry(address)
                .or_default()
                .push(value);
        }
    }

    /// Resolves whether `signer` can unpledge `target` against this epoch snapshot.
    ///
    /// Assigned partitions take precedence: if `target` exists in `partition_assignments`, only
    /// that partition's owner may unpledge it. Otherwise, `target` resolves to
    /// [`UnpledgeTarget::UnassignedPledge`] iff `signer` holds an active pledge with
    /// `partition_hash == None` and `id == target`.
    pub fn resolve_unpledge_target(
        &self,
        signer: IrysAddress,
        target: H256,
    ) -> Option<UnpledgeTarget> {
        if let Some(assignment) = self.partition_assignments.get_assignment(target) {
            return (assignment.miner_address == signer)
                .then_some(UnpledgeTarget::AssignedPartition);
        }

        let has_unassigned = self
            .commitment_state
            .pledge_commitments
            .get(&signer)
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry.commitment_status == CommitmentStatus::Active
                        && entry.partition_hash.is_none()
                        && entry.id == target
                })
            });

        has_unassigned.then_some(UnpledgeTarget::UnassignedPledge)
    }

    /// Applies unpledge operations found in a set of epoch commitments.
    ///
    /// Behavior:
    /// - If the targeted partition is in `data_partitions`, remove it from the ledger slot
    ///   and from `data_partitions`, then add the partition hash to `unassigned_partitions`.
    /// - If the targeted partition is in `capacity_partitions`, remove it from that map and
    ///   add it to `unassigned_partitions`.
    /// - In all assigned cases the partition remains in `all_active_partitions` (global ordering).
    /// - If the target is in neither partition map, check whether `signer` holds an active,
    ///   unassigned pledge (`partition_hash == None`, not introduced in this same epoch batch)
    ///   whose `id == partition_hash`; if so, remove that pledge entry without touching
    ///   `unassigned_partitions` or `partition_assignments`.
    /// - If the signer does not own the targeted partition return `UnpledgeSignerMismatch`.
    /// - If the target matches neither a partition assignment nor an unassigned pledge return
    ///   `UnpledgeTargetNotFound`.
    /// - Remove the matching pledge entry (by `partition_hash`) from `commitment_state` when present.
    pub fn apply_unpledges(
        &mut self,
        commitments: &[CommitmentTransaction],
    ) -> Result<(), EpochSnapshotError> {
        // Pledges introduced in this same epoch batch were not present in the parent epoch
        // snapshot and cannot be unpledged in the same epoch they are committed.
        let same_epoch_pledge_ids: HashSet<H256> = commitments
            .iter()
            .filter(|c| {
                matches!(
                    c.commitment_type(),
                    irys_types::CommitmentTypeV2::Pledge { .. }
                )
            })
            .map(CommitmentTransaction::id)
            .collect();

        for commitment in commitments {
            let irys_types::CommitmentTypeV2::Unpledge { partition_hash, .. } =
                &commitment.commitment_type()
            else {
                continue;
            };
            let signer = commitment.signer();
            let ph: irys_types::H256 = *partition_hash;

            let cap_present = self.partition_assignments.capacity_partitions.remove(&ph);
            let data_present = self.partition_assignments.data_partitions.remove(&ph);
            let partition_miner_address = match (data_present, cap_present) {
                (None, None) => {
                    if !same_epoch_pledge_ids.contains(&ph)
                        && let Some(entries) =
                            self.commitment_state.pledge_commitments.get_mut(&signer)
                        && let Some(pos) = entries.iter().position(|e| {
                            e.commitment_status == CommitmentStatus::Active
                                && e.partition_hash.is_none()
                                && e.id == ph
                        })
                    {
                        entries.remove(pos);
                        debug!(
                            tx.pledge_id = %ph,
                            tx.signer = %signer,
                            "unpledge_removed_unassigned_pledge"
                        );
                        continue;
                    }
                    warn!(
                        tx.partition_hash = %ph,
                        tx.signer = %signer,
                        "unpledge_target_not_found"
                    );
                    return Err(EpochSnapshotError::UnpledgeTargetNotFound {
                        partition_hash: ph,
                        signer,
                    });
                }
                (None, Some(capacity_partition)) => {
                    // no extra special handling
                    capacity_partition.miner_address
                }
                (Some(data_partition), None) => {
                    let ledger: DataLedger =
                        DataLedger::try_from(data_partition.ledger_id.unwrap())
                            .expect("valid ledger id");
                    let slot_index = data_partition
                        .slot_index
                        .expect("data partitions must have slot index present");
                    self.ledgers
                        .remove_partition_from_slot(ledger, slot_index, &ph);
                    data_partition.miner_address
                }
                (Some(_), Some(_)) => {
                    warn!(tx.partition_hash = %ph, "unpledge_target_in_both_maps");
                    return Err(EpochSnapshotError::UnpledgeTargetInBothMaps {
                        partition_hash: ph,
                    });
                }
            };
            if partition_miner_address != signer {
                // note: this should never happen as commitment_snapshot should validate the ownership beforehand
                return Err(EpochSnapshotError::UnpledgeSignerMismatch {
                    partition_hash: ph,
                    expected: partition_miner_address,
                    actual: signer,
                });
            }

            // Make available for reassignment
            self.add_to_unassigned_if_absent(ph);

            // Remove pledge entry by targeted partition hash (best-effort)
            if let Some(entries) = self.commitment_state.pledge_commitments.get_mut(&signer)
                && let Some(pos) = entries.iter().position(|e| e.partition_hash == Some(ph))
            {
                entries.remove(pos);
            }

            debug!(
                tx.partition_hash = %ph,
                tx.signer = %signer,
                "unpledge_retired_to_unassigned"
            );
        }
        Ok(())
    }

    /// Adds a partition hash to `unassigned_partitions`.
    fn add_to_unassigned_if_absent(&mut self, partition_hash: H256) {
        if self.unassigned_partitions.contains(&partition_hash) {
            return;
        }
        self.unassigned_partitions.push(partition_hash);
    }

    /// Selects which pending pledges receive the `available` unowned capacity partitions.
    ///
    /// Water-filling: signers holding the fewest capacity partitions win first, so a scarce pool
    /// reaches as many distinct miner addresses as possible. Capacity pool diversity bounds data
    /// replication: `process_slot_needs` admits at most one replica per miner, so a slot cannot
    /// have more replicas than there are distinct capacity holders.
    ///
    /// Selection is separate from hash pairing — only selection affects diversity. Winners are
    /// returned in pledge-id order, so when `available` covers every pending pledge the result is
    /// plain id order and assignment is unchanged.
    ///
    /// `held` counts capacity partitions only: a partition promoted into a data slot no longer
    /// occupies the pool.
    ///
    /// The unstable sorts are safe because every key is unique (`id` is a transaction hash, so
    /// `(level, id)` is unique too), which makes the sorted sequence independent of the sort
    /// algorithm. Consensus state depends on this order, so any key that stops being unique needs
    /// a tiebreaker.
    fn water_fill_select(
        pending: Vec<PledgeEntry>,
        held: &BTreeMap<IrysAddress, usize>,
        available: usize,
    ) -> Vec<PledgeEntry> {
        // A signer's pending pledges claim consecutive holdings levels in id order: its k-th
        // pending pledge would take it from n+k-1 to n+k. Stamping levels up front makes one sort
        // equivalent to repeatedly re-picking the lowest current holder.
        let mut pending = pending;
        pending.sort_unstable_by_key(|pledge| pledge.id);
        let mut next_level: BTreeMap<IrysAddress, usize> = BTreeMap::new();
        let mut keyed: Vec<(usize, PledgeEntry)> = pending
            .into_iter()
            .map(|pledge| {
                let offset = next_level.entry(pledge.signer).or_default();
                let level = held.get(&pledge.signer).copied().unwrap_or(0) + *offset;
                *offset += 1;
                (level, pledge)
            })
            .collect();

        keyed.sort_unstable_by_key(|(level, pledge)| (*level, pledge.id));
        keyed.truncate(available);

        let mut winners: Vec<PledgeEntry> = keyed.into_iter().map(|(_, pledge)| pledge).collect();
        winners.sort_unstable_by_key(|pledge| pledge.id);
        winners
    }

    /// Packing stamped onto assignments created from this snapshot.
    ///
    /// Fission activation is branch-local. Once this snapshot has activated, new
    /// assignments take the Fission iteration count. Earlier assignments keep the
    /// value they were created with.
    pub fn active_partition_packing(&self) -> PartitionPacking {
        match self.partition_resize {
            Some(state) => PartitionPacking::Sha256Matrix {
                iterations: state.params.entropy_packing_iterations,
            },
            None => PartitionPacking::legacy(&self.config.consensus),
        }
    }

    /// Assigns partition hashes to unassigned pledge commitments
    ///
    /// This function pairs unassigned partition hashes with active pledge commitments
    /// that have no partition hash assigned. It:
    ///
    /// 1. Takes partition hashes from self.unassigned_partitions
    /// 2. Selects which active pledges are served, fewest capacity partitions held first
    /// 3. Updates PartitionAssignments to track the assignments
    /// 4. Removes assigned partitions from the unassigned_partitions list
    ///
    /// The assignment is deterministic: both the partition hashes and the selected pledges are
    /// sorted. When the pool can serve every pending pledge, the pledge order is plain id order,
    /// so the outcome matches assignment before water-filling. See `water_fill_select`.
    pub fn assign_partition_hashes_to_pledges(&mut self) {
        // Exit early if no partitions available
        if self.unassigned_partitions.is_empty() {
            return;
        }

        // Sort all the unassigned capacity partition_hashes
        let mut unassigned_partition_hashes = self.unassigned_partitions.clone();
        unassigned_partition_hashes.sort_unstable();
        let mut unassigned_parts: VecDeque<H256> = unassigned_partition_hashes.into();

        // Make a list of all the active pledges with no assigned partition hash
        let unassigned_pledges: Vec<PledgeEntry> = self
            .commitment_state
            .pledge_commitments
            .values()
            .flat_map(|entries| entries.iter())
            .filter(|entry| {
                entry.commitment_status == CommitmentStatus::Active
                    && entry.partition_hash.is_none()
            })
            .cloned()
            .collect();

        // Exit early if no unassigned pledges available
        if unassigned_pledges.is_empty() {
            return;
        }

        // Water-fill decides WHO is served when the pool cannot cover every pending pledge. It
        // returns winners in pledge-id order, so hash pairing is unchanged and an epoch whose
        // supply meets demand assigns as it always has.
        let capacity_held = self
            .partition_assignments
            .capacity_partitions
            .values()
            .fold(
                BTreeMap::new(),
                |mut counts: BTreeMap<IrysAddress, usize>, assignment| {
                    *counts.entry(assignment.miner_address).or_default() += 1;
                    counts
                },
            );
        let unassigned_pledges =
            Self::water_fill_select(unassigned_pledges, &capacity_held, unassigned_parts.len());

        // Packing is fixed here: slot moves and expiry carry this value unchanged.
        let packing = self.active_partition_packing();

        // Loop through both lists assigning capacity partitions to pledges
        for pledge in &unassigned_pledges {
            // Get the next available partition hash
            let Some(partition_hash) = unassigned_parts.pop_front() else {
                break; // No more partitions available
            };

            // Try to get all the pledge commitments for a particular address
            let Some(entries) = self
                .commitment_state
                .pledge_commitments
                .get_mut(&pledge.signer)
            else {
                continue; // No pledges for this signer, skip to next
            };

            // Find the specific pledge entry by ID
            let Some(entry) = entries.iter_mut().find(|entry| entry.id == pledge.id) else {
                continue; // Pledge not found, skip to next
            };

            // Assign the partition hash to this pledge
            entry.partition_hash = Some(partition_hash);

            // Update partition assignments state to reference the assigned address
            self.partition_assignments.capacity_partitions.insert(
                partition_hash,
                PartitionAssignment {
                    partition_hash,
                    miner_address: pledge.signer,
                    ledger_id: None,
                    slot_index: None,
                    packing,
                },
            );

            debug!(
                "Assigned partition_hash {} to address {} for pledge {}",
                &partition_hash, &pledge.signer, &pledge.id
            );

            // Remove the hash from unassigned partitions
            self.unassigned_partitions
                .retain(|&hash| hash != partition_hash);
        }
    }

    /// Returns a vector of all partition assignments associated with the provided miner address.
    ///
    /// This function extracts assignments from both data and capacity partitions where
    /// the miner_address matches the input. Data partition assignments are added first,
    /// followed by capacity partition assignments. Within each category, the ordering is
    /// determined by the underlying BTreeMap implementation which orders entries by their
    /// partition hash keys, ensuring consistent and deterministic iteration order.
    ///
    /// # Arguments
    /// * `miner_address` - The address of the miner to get assignments for
    ///
    /// # Returns
    /// * `Vec<PartitionAssignment>` - A vector containing all matching partition assignments
    pub fn get_partition_assignments(
        &self,
        miner_address: IrysAddress,
    ) -> Vec<PartitionAssignment> {
        let mut assignments = Vec::new();

        // Get a read only view of the partition assignments
        let pa = &self.partition_assignments;

        // Filter the data ledgers and get assignments matching the miner_address
        let assigned_data_partitions: Vec<&PartitionAssignment> = pa
            .data_partitions
            .iter()
            .filter(|(_, ass)| ass.miner_address == miner_address)
            .map(|(_, ass)| ass)
            .collect();

        assignments.extend(assigned_data_partitions);

        let assigned_capacity_partitions: Vec<&PartitionAssignment> = pa
            .capacity_partitions
            .iter()
            .filter(|(_, ass)| ass.miner_address == miner_address)
            .map(|(_, ass)| ass)
            .collect();

        assignments.extend(assigned_capacity_partitions);

        assignments
    }

    /// Returns partitions expiring at height + 1 to this [EpochSnapshot]. Empty unless next block is an epoch block with expiring partitions.
    ///
    /// Used during block production to produce epoch blocks with the correct term fee distributions.
    /// Partitions in `ledger` that will ACTUALLY recycle at `epoch_height`.
    ///
    /// This is the set the fee model must settle, and it must equal what
    /// `expire_partitions` recycles on the post-touch snapshot. It is the slots
    /// old enough to expire MINUS the slots that received data this epoch
    /// (`[prev_total, new_total)`), which the `last_height` touch rescues from
    /// recycling. Excluding the same window the touch bumps keeps the fee
    /// distribution (block_producer::ledger_expiry) in lockstep with the actual
    /// recycle — otherwise a slot written in its expiry epoch would be settled
    /// here yet survive, and be settled again when it later recycles.
    ///
    /// `new_total_chunks` is `ledger`'s cumulative `total_chunks` at the new
    /// epoch block; `prev` is read from this (parent) snapshot's epoch block,
    /// matching `touch_active_ledger_slots`.
    ///
    /// `cascade` MUST be the Cascade status of the epoch block being
    /// produced/validated (`cascade_for_block(new_epoch_block.timestamp)`),
    /// NOT of this parent snapshot — it has to mirror the
    /// `touch_active_ledger_slots` gate in `perform_epoch_tasks`, which keys off
    /// the new epoch block. When false, the window exclusion is skipped and the
    /// result reproduces the original (pre-Cascade) master set, so pre-activation
    /// history replays bit-identically.
    ///
    /// Flattened (per-partition) diagnostic/test view; the settlement path uses
    /// the slot-keyed `get_expiring_slot_partitions` instead.
    pub fn get_expiring_partition_info(
        &self,
        epoch_height: u64,
        ledger: DataLedger,
        new_total_chunks: u64,
        cascade: ForBlock<Cascade>,
    ) -> Vec<ExpiringPartitionInfo> {
        // Flattened per-partition view of the slot-keyed set, so the two can
        // never diverge. A slot with no partitions contributes nothing here.
        self.get_expiring_slot_partitions(epoch_height, ledger, new_total_chunks, cascade)
            .into_iter()
            .flat_map(|(slot_index, partition_hashes)| {
                partition_hashes
                    .into_iter()
                    .map(move |partition_hash| ExpiringPartitionInfo {
                        partition_hash,
                        ledger_id: ledger,
                        slot_index,
                    })
            })
            .collect()
    }

    /// Slot-keyed sibling of [`Self::get_expiring_partition_info`] (same
    /// write-window rescue exclusion): the slots of `ledger` that will actually
    /// recycle at `epoch_height`, each with its partition hashes — INCLUDING
    /// slots whose `partitions` vec is empty (every replica unpledged before
    /// expiry, never backfilled). Fee settlement keys on this so a
    /// partition-less expired slot still refunds its unpromoted txs; the
    /// flattened per-partition view is structurally blind to such slots.
    pub fn get_expiring_slot_partitions(
        &self,
        epoch_height: u64,
        ledger: DataLedger,
        new_total_chunks: u64,
        cascade: ForBlock<Cascade>,
    ) -> Vec<(usize, Vec<PartitionHash>)> {
        let chunks_per_slot = self.partition_chunks();
        let prev_total_chunks = self.epoch_block.ledger_total_chunks(ledger);

        // A slot that received data this epoch is rescued by the touch, not
        // recycled — same window as `Ledgers::touch_filled_slots`. The touch is
        // Cascade-gated, so pre-activation no slot is rescued: skip the exclusion
        // when Cascade is inactive so the expiring set matches the original
        // master behavior (no window exclusion) for bit-identical replay.
        let written_this_epoch = |slot_index: usize| -> bool {
            if !cascade.is_active() || new_total_chunks <= prev_total_chunks || chunks_per_slot == 0
            {
                return false;
            }
            let first = prev_total_chunks / chunks_per_slot;
            let last = (new_total_chunks - 1) / chunks_per_slot;
            // usize -> u64 is lossless on supported targets; convert via the
            // checked path but PANIC on the impossible failure rather than
            // silently treating the slot as outside the window — a wrong answer
            // here would diverge the settled set from the recycled set.
            let idx = u64::try_from(slot_index)
                .expect("slot_index fits in u64 (usize is <= 64 bits on supported targets)");
            first <= idx && idx <= last
        };

        self.ledgers
            .get_expiring_slots(
                epoch_height,
                cascade,
                // LOCKSTEP with `expire_ledger_slots`: the target ledger uses the
                // new epoch block's total. Other ledgers fall back to this
                // (parent) snapshot's totals — their entries are discarded by the
                // `ledger_id == ledger` filter below, so the fallback never
                // reaches the returned set.
                |l| {
                    if l == ledger {
                        new_total_chunks
                    } else {
                        self.epoch_block.ledger_total_chunks(l)
                    }
                },
                chunks_per_slot,
            )
            .into_iter()
            .filter(|(ledger_id, slot_index, _)| {
                *ledger_id == ledger && !written_this_epoch(*slot_index)
            })
            .map(|(_, slot_index, partition_hashes)| (slot_index, partition_hashes))
            .collect()
    }

    /// Slot indexes of the given term `ledger` whose storage has expired as of
    /// `epoch_height`, **inclusive** of slots that expired at an earlier epoch.
    /// Unlike `get_expiring_partition_info` (newly-expiring only, used by the
    /// refund pipeline), this is the set the NC-0042 publish-candidate filter and
    /// validator check key on: a tx is non-promotable for every block at-or-after
    /// its Submit slot's expiry. See `Ledgers::get_all_expired_term_slot_indexes`.
    /// `total_chunks` is `ledger`'s cumulative chunk count at the block whose
    /// view is being computed (callers pass the parent header's total — the same
    /// value that bounds the expired chunk range).
    pub fn get_all_expired_term_slot_indexes(
        &self,
        ledger: DataLedger,
        epoch_height: u64,
        cascade: ForBlock<Cascade>,
        total_chunks: u64,
    ) -> Vec<usize> {
        self.ledgers.get_all_expired_term_slot_indexes(
            ledger,
            epoch_height,
            cascade,
            total_chunks,
            self.partition_chunks(),
        )
    }

    pub fn get_first_unexpired_slot_index(&self, ledger_id: DataLedger) -> usize {
        let slots = self.ledgers[ledger_id].get_slots();

        // Try to find the first unexpired slot
        for i in 0..slots.len() {
            if !slots[i].is_expired {
                return i;
            }
        }
        // This should only be the case with the published/permanent ledger data
        0
    }

    /// Returns `true` if any slot of `ledger` overlapping the half-open ledger
    /// chunk range `[start_chunk, end_chunk)` is marked `is_expired` in this
    /// snapshot, using `self.partition_chunks()` as the slot width.
    pub fn is_chunk_range_expired(
        &self,
        ledger: DataLedger,
        start_chunk: u64,
        end_chunk: u64,
    ) -> bool {
        self.ledgers
            .is_chunk_range_expired(ledger, start_chunk, end_chunk, self.partition_chunks())
    }

    /// Gets a partitions assignment to a data partition by partition hash
    pub fn get_data_partition_assignment(
        &self,
        partition_hash: PartitionHash,
    ) -> Option<PartitionAssignment> {
        self.partition_assignments.get_assignment(partition_hash)
    }

    pub fn is_staked(&self, miner_address: IrysAddress) -> bool {
        self.commitment_state.is_staked(miner_address)
    }

    /// Number of addresses with an `Active` stake in this epoch.
    pub fn active_stake_count(&self) -> usize {
        self.commitment_state.active_stake_count()
    }

    // NON CANONICAL HASH
    // SHOULD BE USED FOR DEBUGGING ONLY
    pub fn get_hash(&self) -> String {
        let mut hasher = std::hash::DefaultHasher::new();
        use std::hash::Hash as _;
        self.ledgers.hash(&mut hasher);
        self.partition_assignments.hash(&mut hasher);
        self.all_active_partitions.hash(&mut hasher);
        self.unassigned_partitions.hash(&mut hasher);
        self.commitment_state.hash(&mut hasher);
        self.previous_epoch_block
            .as_ref()
            .map(|blk| blk.block_hash)
            .unwrap_or(H256::zero())
            .hash(&mut hasher);
        self.expired_partition_infos.hash(&mut hasher);
        self.epoch_height.hash(&mut hasher);
        use std::hash::Hasher as _;

        let res = hasher.finish();
        use irys_types::ToBase58 as _;
        res.to_le_bytes().to_base58()
    }
}

/// SHA256 hash the message parameter
fn hash_sha256(message: &[u8]) -> Result<[u8; 32], Error> {
    Ok(irys_types::hash_sha256(message))
}

/// Truncate a `BigFloat` value to exactly 3 decimal places deterministically.
///
/// Multiplies by 1000, floors to integer, divides by 1000. Pure-Rust
/// `num-bigfloat` (~40 decimal digits) is deterministic across all platforms.
fn bigfloat_truncate_to_3_decimals(value: &num_bigfloat::BigFloat) -> num_bigfloat::BigFloat {
    let thousand = num_bigfloat::BigFloat::from_u32(1000);
    let tmp = *value * thousand;
    tmp.floor() / thousand
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitmentState, PartitionAssignments};
    use irys_database::data_ledger::Ledgers;

    use irys_types::{
        Config, ConsensusConfig, ConsensusOptions, DataLedger, IrysBlockHeader, NodeConfig,
    };

    /// Validate that `calculate_additional_slots` allocates new slots when the
    /// ledger usage reaches the capacity threshold.
    #[test]
    fn threshold_based_allocation() {
        // Build a snapshot with a custom consensus configuration where each
        // slot can hold two partitions
        let mut node_config = NodeConfig::testing();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            num_partitions_per_slot: irys_types::ReplicaCount::new(2),
            ..node_config.consensus_config()
        });
        let config = Config::new_with_random_peer_id(node_config);
        let mut snapshot = EpochSnapshot {
            ledgers: Ledgers::new(&config.consensus, ForBlock::inactive()),
            partition_assignments: PartitionAssignments::new(),
            all_active_partitions: Vec::new(),
            unassigned_partitions: Vec::new(),
            config: config.clone(),
            commitment_state: CommitmentState::default(),
            epoch_block: IrysBlockHeader::default(),
            previous_epoch_block: None,
            partition_resize: None,
            expired_partition_infos: None,
            epoch_height: 0,
        };

        // Allocate four slots in the submit ledger so `slot_count()` returns 4.
        snapshot.ledgers[DataLedger::Submit].allocate_slots(4, 0);

        // mock header
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 0;
        // Modify mock block so the submit ledger has an offset up to 34 chunks. With the
        // correct capacity formula (4 slots * 10 chunks), this is below the
        // allocation threshold and should trigger two additional slots.
        for offset in 1..=34 {
            header.data_ledgers[DataLedger::Submit].total_chunks = offset;
            let slots_to_add =
                snapshot.calculate_additional_slots(&None, &header, DataLedger::Submit);
            assert_eq!(slots_to_add, 0, "offset: {:?}", offset);
        }

        // Modify mock block so the submit ledger has an offset between 35 and 40 chunks. With the
        // correct capacity formula (4 slots * 10 chunks), this is above the
        // allocation threshold and should trigger two additional slots.
        for offset in 35..=40 {
            header.data_ledgers[DataLedger::Submit].total_chunks = offset;
            let slots_to_add =
                snapshot.calculate_additional_slots(&None, &header, DataLedger::Submit);
            assert_eq!(slots_to_add, 2, "offset: {:?}", offset);
        }

        // and test for more than 40 chunks
        // should produce the same result as 35..=40 as new slots are capped at 2 using the Threshold-based capacity expansion
        for offset in 41..=99 {
            header.data_ledgers[DataLedger::Submit].total_chunks = offset;
            let slots_to_add =
                snapshot.calculate_additional_slots(&None, &header, DataLedger::Submit);
            assert_eq!(slots_to_add, 2, "offset: {:?}", offset);
        }
    }

    /// An epoch with no expiries clears the list it inherited from the previous epoch.
    #[test]
    fn epoch_without_expiries_clears_expired_partition_infos() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut snapshot = EpochSnapshot {
            ledgers: Ledgers::new(&config.consensus, ForBlock::inactive()),
            partition_assignments: PartitionAssignments::new(),
            all_active_partitions: Vec::new(),
            unassigned_partitions: Vec::new(),
            config: config.clone(),
            commitment_state: CommitmentState::default(),
            epoch_block: IrysBlockHeader::default(),
            previous_epoch_block: None,
            expired_partition_infos: Some(vec![ExpiringPartitionInfo {
                partition_hash: H256::random(),
                ledger_id: DataLedger::Submit,
                slot_index: 0,
            }]),
            epoch_height: 0,
            partition_resize: None,
        };
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = config.consensus.epoch.num_blocks_in_epoch;

        snapshot.expire_ledger_slots(&header, ForBlock::inactive());

        assert!(snapshot.expired_partition_infos.is_none());
    }

    mod validate_commitments {
        use crate::EpochSnapshot;
        use irys_types::SystemLedger;
        use irys_types::{ConsensusConfig, H256List, SystemTransactionLedger};

        #[test]
        fn should_check_that_all_commitments_are_included() {
            let config = ConsensusConfig::testing();
            let mut mocked_block = irys_types::IrysBlockHeader::new_mock_header();
            let mut comm_tx_1 = irys_types::CommitmentTransaction::new(&config);
            let mut comm_tx_2 = irys_types::CommitmentTransaction::new(&config);
            let mut unrelated_tx = irys_types::CommitmentTransaction::new(&config);

            comm_tx_1.set_id([1; 32].into());
            comm_tx_2.set_id([2; 32].into());
            unrelated_tx.set_id([3; 32].into());

            mocked_block.system_ledgers.push(SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(vec![comm_tx_1.id(), comm_tx_2.id()]),
            });

            let valid_commitments = vec![comm_tx_1.clone(), comm_tx_2.clone()];
            let too_few_commitments = vec![comm_tx_1.clone()];
            let too_many_commitments = vec![comm_tx_1.clone(), comm_tx_2.clone(), comm_tx_2];
            let valid_count_but_invalid_id = vec![comm_tx_1, unrelated_tx];

            let res = EpochSnapshot::validate_commitments(&mocked_block, &valid_commitments);
            assert!(res.is_ok());

            let err_str = EpochSnapshot::validate_commitments(&mocked_block, &too_few_commitments)
                .expect_err("Expected error for too many commitments")
                .to_string();
            assert_eq!(
                &err_str,
                "Commitment count mismatch for block 11111111111111111111111111111111: ledger has 2 commitments, but 1 commitments provided"
            );

            let err_str = EpochSnapshot::validate_commitments(&mocked_block, &too_many_commitments)
                .expect_err("Expected error for too many commitments")
                .to_string();
            assert_eq!(
                &err_str,
                "Commitment count mismatch for block 11111111111111111111111111111111: ledger has 2 commitments, but 3 commitments provided"
            );

            let err_str =
                EpochSnapshot::validate_commitments(&mocked_block, &valid_count_but_invalid_id)
                    .expect_err("Expected error for the wrong commitment ids")
                    .to_string();
            assert_eq!(
                err_str,
                "Missing commitment transaction 8qbHbw2BbbTHBW1sbeqakYXVKRQM8Ne7pLK7m6CVfeR for block 11111111111111111111111111111111"
            );
        }
    }

    mod unpledge_processing {
        use super::*;
        use irys_types::CommitmentStatus;
        use irys_types::{U256, transaction::CommitmentTypeV2};

        fn setup_snapshot_with_assignment(ph: H256, is_data: bool) -> EpochSnapshot {
            let mut snapshot = EpochSnapshot::default();
            let miner = snapshot.config.node_config.miner_address();

            // Add the partition to the appropriate assignment map
            let assignment = PartitionAssignment {
                partition_hash: ph,
                miner_address: miner,
                ledger_id: if is_data {
                    Some(DataLedger::Publish as u32)
                } else {
                    None
                },
                slot_index: if is_data { Some(0) } else { None },
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &snapshot.config.consensus,
                ),
            };

            if is_data {
                // Ensure a slot exists and the ledger contains the partition
                snapshot.ledgers[DataLedger::Publish].allocate_slots(1, snapshot.epoch_height);
                snapshot
                    .ledgers
                    .push_partition_to_slot(DataLedger::Publish, 0, ph);
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(ph, assignment);
            } else {
                snapshot
                    .partition_assignments
                    .capacity_partitions
                    .insert(ph, assignment);
            }

            // Track as active
            snapshot.all_active_partitions.push(ph);

            // Seed a pledge entry tied to the partition hash
            let pledge_entry = PledgeEntry {
                id: H256::zero(),
                commitment_status: CommitmentStatus::Active,
                signer: miner,
                amount: U256::zero(),
                partition_hash: Some(ph),
            };
            snapshot
                .commitment_state
                .pledge_commitments
                .entry(miner)
                .or_default()
                .push(pledge_entry);

            snapshot
        }

        fn make_unpledge_tx(
            config: &ConsensusConfig,
            signer: IrysAddress,
            ph: H256,
        ) -> CommitmentTransaction {
            let mut tx = CommitmentTransaction::new(config);
            tx.set_signer(signer);
            tx.set_commitment_type(CommitmentTypeV2::Unpledge {
                pledge_count_before_executing: 1,
                partition_hash: ph,
            });
            tx
        }

        #[test]
        fn unpledge_removes_capacity_partition_and_pledge() {
            let ph = H256::random();
            let mut snapshot = setup_snapshot_with_assignment(ph, false);
            let signer = snapshot.config.node_config.miner_address();
            let tx = make_unpledge_tx(&snapshot.config.consensus, signer, ph);

            snapshot.apply_unpledges(&[tx]).unwrap();

            // Removed from capacity map
            assert!(
                !snapshot
                    .partition_assignments
                    .capacity_partitions
                    .contains_key(&ph)
            );

            // Still present in active set
            assert!(snapshot.all_active_partitions.contains(&ph));

            // Added to unassigned list
            assert!(snapshot.unassigned_partitions.contains(&ph));

            // Removed pledge entry
            let entries = snapshot
                .commitment_state
                .pledge_commitments
                .get(&signer)
                .unwrap();
            assert!(entries.is_empty());
        }

        #[test]
        fn unpledge_removes_data_partition_and_pledge() {
            let ph = H256::random();
            let mut snapshot = setup_snapshot_with_assignment(ph, true);
            let signer = snapshot.config.node_config.miner_address();
            let tx = make_unpledge_tx(&snapshot.config.consensus, signer, ph);

            snapshot.apply_unpledges(&[tx]).unwrap();

            // Removed from data map
            assert!(
                !snapshot
                    .partition_assignments
                    .data_partitions
                    .contains_key(&ph)
            );

            // Still present in active set
            assert!(snapshot.all_active_partitions.contains(&ph));

            // Removed from the ledger slot
            let slots = snapshot.ledgers.get_slots(DataLedger::Publish);
            let slot0 = &slots[0];
            assert!(!slot0.partitions.contains(&ph));

            // Added to unassigned list
            assert!(snapshot.unassigned_partitions.contains(&ph));

            // Removed pledge entry
            let entries = snapshot
                .commitment_state
                .pledge_commitments
                .get(&signer)
                .unwrap();
            assert!(entries.is_empty());
        }

        #[test]
        fn unpledge_target_not_found_returns_error() {
            let ph = H256::random();
            let mut snapshot = EpochSnapshot::default();
            let signer = snapshot.config.node_config.miner_address();
            let tx = make_unpledge_tx(&snapshot.config.consensus, signer, ph);

            // Should return an error and not add to unassigned
            let res = snapshot.apply_unpledges(&[tx]);
            assert!(res.is_err());
            assert!(!snapshot.unassigned_partitions.contains(&ph));
        }

        #[test]
        fn unpledge_duplicate_in_same_epoch_is_not_duplicated() {
            let ph = H256::random();
            let mut snapshot = setup_snapshot_with_assignment(ph, false);
            let signer = snapshot.config.node_config.miner_address();
            let tx = make_unpledge_tx(&snapshot.config.consensus, signer, ph);

            // First application succeeds
            snapshot.apply_unpledges(std::slice::from_ref(&tx)).unwrap();

            // Second application errors (target not found anymore)
            let res = snapshot.apply_unpledges(&[tx]);
            assert!(res.is_err());

            // Only one entry in unassigned
            let count = snapshot
                .unassigned_partitions
                .iter()
                .filter(|h| **h == ph)
                .count();
            assert_eq!(count, 1);
        }

        fn make_epoch_header(
            height: u64,
            commitments: &[CommitmentTransaction],
        ) -> IrysBlockHeader {
            let mut header = IrysBlockHeader::new_mock_header();
            header.height = height;
            header.block_hash = H256::from_low_u64_be(height + 1);
            header.last_epoch_hash = H256::from_low_u64_be(height + 100);
            if !commitments.is_empty() {
                header
                    .append_commitments(commitments)
                    .expect("append commitments");
            }
            header
        }

        fn make_commitment_tx(
            config: &ConsensusConfig,
            signer: IrysAddress,
            id: H256,
            commitment_type: CommitmentTypeV2,
        ) -> CommitmentTransaction {
            let mut tx = CommitmentTransaction::new(config);
            tx.set_signer(signer);
            tx.set_id(id);
            tx.set_commitment_type(commitment_type);
            tx
        }

        #[test]
        fn zero_capacity_unassigned_pledges_can_unpledge_and_unstake_without_polluting_pool() {
            let mut node_config = NodeConfig::testing();
            let consensus = node_config.consensus.get_mut();
            consensus.epoch.num_blocks_in_epoch = 4;
            consensus.epoch.capacity_scalar = 0;
            consensus.epoch.num_capacity_partitions = Some(0);
            consensus.hardforks.fission = None;
            let config = Config::new_with_random_peer_id(node_config);

            let signer = IrysAddress::from([0x11; 20]);
            let other = IrysAddress::from([0x22; 20]);
            let pledge_1_id = H256::repeat_byte(0xA1);
            let pledge_2_id = H256::repeat_byte(0xA2);

            let genesis = make_epoch_header(0, &[]);
            let mut snapshot = EpochSnapshot::new(genesis.clone(), Vec::new(), &config);
            assert!(snapshot.unassigned_partitions.is_empty());

            // Epoch 1: stake + two pledges with zero capacity partitions available.
            let epoch1_commitments = vec![
                make_commitment_tx(
                    &config.consensus,
                    signer,
                    H256::repeat_byte(0x01),
                    CommitmentTypeV2::Stake,
                ),
                make_commitment_tx(
                    &config.consensus,
                    signer,
                    pledge_1_id,
                    CommitmentTypeV2::Pledge {
                        pledge_count_before_executing: 0,
                    },
                ),
                make_commitment_tx(
                    &config.consensus,
                    signer,
                    pledge_2_id,
                    CommitmentTypeV2::Pledge {
                        pledge_count_before_executing: 1,
                    },
                ),
            ];
            let epoch1 = make_epoch_header(4, &epoch1_commitments);
            snapshot
                .perform_epoch_tasks(&Some(genesis), &epoch1, epoch1_commitments)
                .expect("epoch 1 succeeds");

            assert!(snapshot.unassigned_partitions.is_empty());
            assert_eq!(
                snapshot.commitment_state.pledge_commitments[&signer].len(),
                2
            );
            assert!(
                snapshot.commitment_state.pledge_commitments[&signer]
                    .iter()
                    .all(|e| e.partition_hash.is_none())
            );
            assert_eq!(
                snapshot.resolve_unpledge_target(signer, pledge_1_id),
                Some(UnpledgeTarget::UnassignedPledge)
            );
            assert_eq!(
                snapshot.resolve_unpledge_target(signer, pledge_2_id),
                Some(UnpledgeTarget::UnassignedPledge)
            );
            assert_eq!(snapshot.resolve_unpledge_target(other, pledge_1_id), None);

            // Unstake alone is still blocked while unassigned pledges remain.
            let unstake_tx = make_commitment_tx(
                &config.consensus,
                signer,
                H256::repeat_byte(0x09),
                CommitmentTypeV2::Unstake,
            );
            assert!(matches!(
                snapshot.apply_unstakes(std::slice::from_ref(&unstake_tx)),
                Err(EpochSnapshotError::UnstakeHasActivePledges { remaining: 2, .. })
            ));

            // Epoch 2: unpledge both unassigned pledges by pledge ID + unstake.
            let epoch2_commitments = vec![
                make_commitment_tx(
                    &config.consensus,
                    signer,
                    H256::repeat_byte(0xB1),
                    CommitmentTypeV2::Unpledge {
                        pledge_count_before_executing: 2,
                        partition_hash: pledge_1_id,
                    },
                ),
                make_commitment_tx(
                    &config.consensus,
                    signer,
                    H256::repeat_byte(0xB2),
                    CommitmentTypeV2::Unpledge {
                        pledge_count_before_executing: 1,
                        partition_hash: pledge_2_id,
                    },
                ),
                unstake_tx,
            ];
            let epoch2 = make_epoch_header(8, &epoch2_commitments);
            snapshot
                .perform_epoch_tasks(&Some(epoch1), &epoch2, epoch2_commitments)
                .expect("epoch 2 unpledge + unstake succeeds");

            assert!(snapshot.commitment_state.pledge_commitments[&signer].is_empty());
            assert!(!snapshot.is_staked(signer));
            assert!(
                snapshot.unassigned_partitions.is_empty(),
                "unpledging unassigned pledges must never insert pledge IDs into unassigned_partitions"
            );
            assert!(snapshot.all_active_partitions.is_empty());
            assert!(
                snapshot
                    .partition_assignments
                    .capacity_partitions
                    .is_empty()
            );
            assert!(snapshot.partition_assignments.data_partitions.is_empty());
        }

        #[test]
        fn unpledge_mixed_assigned_and_unassigned_rejects_assigned_by_id() {
            let assigned_ph = H256::repeat_byte(0x55);
            let assigned_pledge_id = H256::repeat_byte(0xC1);
            let unassigned_pledge_id = H256::repeat_byte(0xC2);

            let mut snapshot = setup_snapshot_with_assignment(assigned_ph, false);
            let signer = snapshot.config.node_config.miner_address();
            snapshot.commitment_state.stake_commitments.insert(
                signer,
                StakeEntry {
                    id: H256::repeat_byte(0x01),
                    commitment_status: CommitmentStatus::Active,
                    signer,
                    amount: U256::from(1000),
                    reward_address: signer,
                },
            );
            snapshot
                .commitment_state
                .pledge_commitments
                .get_mut(&signer)
                .unwrap()[0]
                .id = assigned_pledge_id;
            snapshot
                .commitment_state
                .pledge_commitments
                .get_mut(&signer)
                .unwrap()
                .push(PledgeEntry {
                    id: unassigned_pledge_id,
                    commitment_status: CommitmentStatus::Active,
                    signer,
                    amount: U256::zero(),
                    partition_hash: None,
                });

            assert_eq!(
                snapshot.resolve_unpledge_target(signer, assigned_ph),
                Some(UnpledgeTarget::AssignedPartition)
            );
            assert_eq!(
                snapshot.resolve_unpledge_target(signer, unassigned_pledge_id),
                Some(UnpledgeTarget::UnassignedPledge)
            );
            assert_eq!(
                snapshot.resolve_unpledge_target(signer, assigned_pledge_id),
                None,
                "assigned pledge must be targeted by partition_hash, never by pledge ID"
            );

            // Attempting to unpledge an assigned pledge by its pledge ID fails.
            let bad_tx = make_unpledge_tx(&snapshot.config.consensus, signer, assigned_pledge_id);
            assert!(matches!(
                snapshot.apply_unpledges(&[bad_tx]),
                Err(EpochSnapshotError::UnpledgeTargetNotFound { .. })
            ));

            // Unpledging both (assigned by partition_hash, unassigned by pledge ID) + unstake works.
            let unpledge_assigned =
                make_unpledge_tx(&snapshot.config.consensus, signer, assigned_ph);
            let unpledge_unassigned =
                make_unpledge_tx(&snapshot.config.consensus, signer, unassigned_pledge_id);
            let unstake = make_commitment_tx(
                &snapshot.config.consensus,
                signer,
                H256::repeat_byte(0xD1),
                CommitmentTypeV2::Unstake,
            );

            snapshot
                .apply_unpledges(&[unpledge_assigned, unpledge_unassigned])
                .expect("mixed unpledges succeed");
            snapshot
                .apply_unstakes(&[unstake])
                .expect("unstake succeeds after both pledges removed");

            assert!(snapshot.commitment_state.pledge_commitments[&signer].is_empty());
            assert!(!snapshot.is_staked(signer));
            assert_eq!(snapshot.unassigned_partitions, vec![assigned_ph]);
        }

        #[test]
        fn unpledge_unassigned_rejects_other_signer_duplicate_and_same_epoch_pledge() {
            let mut snapshot = EpochSnapshot::default();
            let signer = IrysAddress::from([0x11; 20]);
            let other = IrysAddress::from([0x22; 20]);
            let unassigned_id = H256::repeat_byte(0xE1);
            let same_epoch_id = H256::repeat_byte(0xE2);

            snapshot.commitment_state.pledge_commitments.insert(
                signer,
                vec![
                    PledgeEntry {
                        id: unassigned_id,
                        commitment_status: CommitmentStatus::Active,
                        signer,
                        amount: U256::zero(),
                        partition_hash: None,
                    },
                    PledgeEntry {
                        id: same_epoch_id,
                        commitment_status: CommitmentStatus::Active,
                        signer,
                        amount: U256::zero(),
                        partition_hash: None,
                    },
                ],
            );

            // Other signer rejected.
            let other_tx = make_unpledge_tx(&snapshot.config.consensus, other, unassigned_id);
            assert!(matches!(
                snapshot.apply_unpledges(&[other_tx]),
                Err(EpochSnapshotError::UnpledgeTargetNotFound { .. })
            ));

            // Same-epoch pledge cannot be unpledged in the same batch.
            let same_epoch_pledge = make_commitment_tx(
                &snapshot.config.consensus,
                signer,
                same_epoch_id,
                CommitmentTypeV2::Pledge {
                    pledge_count_before_executing: 1,
                },
            );
            let same_epoch_unpledge =
                make_unpledge_tx(&snapshot.config.consensus, signer, same_epoch_id);
            assert!(matches!(
                snapshot.apply_unpledges(&[same_epoch_pledge, same_epoch_unpledge]),
                Err(EpochSnapshotError::UnpledgeTargetNotFound { .. })
            ));

            // First valid unpledge succeeds; duplicate fails.
            let valid_tx = make_unpledge_tx(&snapshot.config.consensus, signer, unassigned_id);
            snapshot
                .apply_unpledges(std::slice::from_ref(&valid_tx))
                .expect("first unassigned unpledge succeeds");
            assert!(matches!(
                snapshot.apply_unpledges(&[valid_tx]),
                Err(EpochSnapshotError::UnpledgeTargetNotFound { .. })
            ));
            assert!(snapshot.unassigned_partitions.is_empty());
        }
    }

    mod water_fill_selection {
        use super::*;
        use irys_types::{CommitmentStatus, U256};
        use std::collections::BTreeMap;

        fn pledge(signer: u8, id: u8) -> PledgeEntry {
            PledgeEntry {
                id: H256::from([id; 32]),
                commitment_status: CommitmentStatus::Active,
                signer: IrysAddress::from([signer; 20]),
                amount: U256::zero(),
                partition_hash: None,
            }
        }

        fn held(entries: &[(u8, usize)]) -> BTreeMap<IrysAddress, usize> {
            entries
                .iter()
                .map(|(signer, count)| (IrysAddress::from([*signer; 20]), *count))
                .collect()
        }

        fn ids(pledges: &[PledgeEntry]) -> Vec<H256> {
            pledges.iter().map(|pledge| pledge.id).collect()
        }

        /// Supply meeting demand must give plain pledge-id order with nothing dropped. The
        /// unchanged assignment loop consumes this list against an unchanged hash queue, so this
        /// identity is what keeps an uncontended epoch byte-identical to the pre-change behavior.
        #[test]
        fn uncontended_reproduces_legacy_id_order() {
            let pending = vec![pledge(1, 9), pledge(2, 3), pledge(1, 5)];
            let holdings = held(&[(1, 42), (2, 0)]);

            let winners = EpochSnapshot::water_fill_select(pending.clone(), &holdings, 3);

            let mut expected = pending;
            expected.sort_unstable_by_key(|pledge| pledge.id);
            assert_eq!(ids(&winners), ids(&expected));
        }

        /// Supply exactly equal to demand is still uncontended, and is the boundary most likely
        /// to regress into reordering or dropping.
        #[test]
        fn uncontended_at_exact_boundary() {
            let pending = vec![pledge(1, 9), pledge(1, 8), pledge(2, 7)];
            let holdings = held(&[(1, 30)]);

            let winners =
                EpochSnapshot::water_fill_select(pending.clone(), &holdings, pending.len());

            let mut expected = pending;
            expected.sort_unstable_by_key(|pledge| pledge.id);
            assert_eq!(ids(&winners), ids(&expected));
        }

        /// Contended: a deep holder is skipped for shallow holders. A holds 42 with 2 pending,
        /// B holds 0 with 3 pending, C holds 1 with 1 pending, four hashes available. B and C
        /// take all four, in id order.
        #[test]
        fn contended_selects_shallow_holders_first() {
            let pending = vec![
                pledge(0xA0, 0x21),
                pledge(0xA0, 0x22),
                pledge(0xB0, 0x11),
                pledge(0xB0, 0x12),
                pledge(0xB0, 0x13),
                pledge(0xC0, 0x31),
            ];
            let holdings = held(&[(0xA0, 42), (0xC0, 1)]);

            let winners = EpochSnapshot::water_fill_select(pending, &holdings, 4);

            assert_eq!(
                ids(&winners),
                vec![
                    H256::from([0x11; 32]),
                    H256::from([0x12; 32]),
                    H256::from([0x13; 32]),
                    H256::from([0x31; 32]),
                ]
            );
        }

        /// A signer's own pending pledges claim consecutive levels, so one signer cannot take
        /// the whole pool while another waits at a lower level.
        #[test]
        fn levels_advance_within_a_signer() {
            let pending = vec![
                pledge(1, 0x01),
                pledge(1, 0x02),
                pledge(1, 0x03),
                pledge(2, 0x04),
            ];

            let winners = EpochSnapshot::water_fill_select(pending, &BTreeMap::new(), 2);

            // Signer 1 takes level 0 with id 0x01, signer 2 takes level 0 with id 0x04.
            // Signer 1's id 0x02 sits at level 1 and loses to it.
            assert_eq!(
                ids(&winners),
                vec![H256::from([0x01; 32]), H256::from([0x04; 32])]
            );
        }

        #[test]
        fn no_supply_selects_nothing() {
            let pending = vec![pledge(1, 1), pledge(2, 2)];
            assert!(EpochSnapshot::water_fill_select(pending, &BTreeMap::new(), 0).is_empty());
        }

        /// A signer absent from the holdings map counts as zero.
        #[test]
        fn unknown_signer_counts_as_zero_holdings() {
            let pending = vec![pledge(1, 0x02), pledge(2, 0x01)];
            let holdings = held(&[(2, 5)]);

            let winners = EpochSnapshot::water_fill_select(pending, &holdings, 1);

            assert_eq!(ids(&winners), vec![H256::from([0x02; 32])]);
        }

        fn capacity_assignment(
            partition_hash: H256,
            miner_address: IrysAddress,
        ) -> PartitionAssignment {
            PartitionAssignment {
                partition_hash,
                miner_address,
                ledger_id: None,
                slot_index: None,
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            }
        }

        fn seed_pending_pledge(snapshot: &mut EpochSnapshot, signer: IrysAddress, id: u8) {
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
        }

        fn owner_of(snapshot: &EpochSnapshot, partition_hash: H256) -> Option<IrysAddress> {
            snapshot
                .partition_assignments
                .capacity_partitions
                .get(&partition_hash)
                .map(|assignment| assignment.miner_address)
        }

        /// End to end: two unowned hashes, pending pledges from a deep holder and two newcomers.
        /// The newcomers must be served and the deep holder skipped.
        #[test]
        fn assignment_spreads_scarce_capacity_across_signers() {
            let mut snapshot = EpochSnapshot::default();
            let deep = IrysAddress::from([0xA0; 20]);
            let newcomer_a = IrysAddress::from([0xB0; 20]);
            let newcomer_b = IrysAddress::from([0xC0; 20]);

            // The deep holder already owns five capacity partitions.
            for byte in 0..5_u8 {
                let partition_hash = H256::from([0xD0 + byte; 32]);
                snapshot
                    .partition_assignments
                    .capacity_partitions
                    .insert(partition_hash, capacity_assignment(partition_hash, deep));
            }

            let contested = [H256::from([0x01; 32]), H256::from([0x02; 32])];
            snapshot.unassigned_partitions = contested.to_vec();

            // The deep holder's pledges sort first by id, so the legacy lottery would have
            // handed it both hashes.
            seed_pending_pledge(&mut snapshot, deep, 0x10);
            seed_pending_pledge(&mut snapshot, deep, 0x11);
            seed_pending_pledge(&mut snapshot, newcomer_a, 0x12);
            seed_pending_pledge(&mut snapshot, newcomer_b, 0x13);

            snapshot.assign_partition_hashes_to_pledges();

            let owners: Vec<IrysAddress> = contested
                .iter()
                .filter_map(|hash| owner_of(&snapshot, *hash))
                .collect();
            assert_eq!(owners.len(), 2, "both contested hashes should be assigned");
            assert!(owners.contains(&newcomer_a), "newcomer A should be served");
            assert!(owners.contains(&newcomer_b), "newcomer B should be served");
            assert!(snapshot.unassigned_partitions.is_empty());
        }

        /// Uncontended end to end: with supply for every pledge the deep holder is served too,
        /// and the pairing is the legacy one — lowest pledge id takes the lowest hash.
        #[test]
        fn assignment_serves_everyone_when_supply_suffices() {
            let mut snapshot = EpochSnapshot::default();
            let deep = IrysAddress::from([0xA0; 20]);
            let newcomer = IrysAddress::from([0xB0; 20]);

            let existing = H256::from([0xD0; 32]);
            snapshot
                .partition_assignments
                .capacity_partitions
                .insert(existing, capacity_assignment(existing, deep));

            snapshot.unassigned_partitions = vec![H256::from([0x01; 32]), H256::from([0x02; 32])];

            seed_pending_pledge(&mut snapshot, deep, 0x10);
            seed_pending_pledge(&mut snapshot, newcomer, 0x11);

            snapshot.assign_partition_hashes_to_pledges();

            assert_eq!(
                snapshot.commitment_state.pledge_commitments[&deep][0].partition_hash,
                Some(H256::from([0x01; 32]))
            );
            assert_eq!(
                snapshot.commitment_state.pledge_commitments[&newcomer][0].partition_hash,
                Some(H256::from([0x02; 32]))
            );
            assert!(snapshot.unassigned_partitions.is_empty());
        }

        /// Holdings count capacity partitions only: a signer whose partitions were promoted into
        /// data slots counts as a zero holder.
        #[test]
        fn data_partitions_do_not_count_toward_holdings() {
            let mut snapshot = EpochSnapshot::default();
            let data_holder = IrysAddress::from([0xA0; 20]);
            let capacity_holder = IrysAddress::from([0xB0; 20]);

            // Same total footprint, different kind: one holds three data partitions, the other
            // three capacity partitions.
            for byte in 0..3_u8 {
                let data_hash = H256::from([0xE0 + byte; 32]);
                snapshot.partition_assignments.data_partitions.insert(
                    data_hash,
                    PartitionAssignment {
                        partition_hash: data_hash,
                        miner_address: data_holder,
                        ledger_id: Some(DataLedger::Publish as u32),
                        slot_index: Some(0),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &irys_types::ConsensusConfig::testing(),
                        ),
                    },
                );

                let capacity_hash = H256::from([0xF0 + byte; 32]);
                snapshot.partition_assignments.capacity_partitions.insert(
                    capacity_hash,
                    capacity_assignment(capacity_hash, capacity_holder),
                );
            }

            let contested = H256::from([0x01; 32]);
            snapshot.unassigned_partitions = vec![contested];

            // The capacity holder's pledge sorts first by id, so only the holdings count can
            // make the data holder win.
            seed_pending_pledge(&mut snapshot, capacity_holder, 0x10);
            seed_pending_pledge(&mut snapshot, data_holder, 0x11);

            snapshot.assign_partition_hashes_to_pledges();

            assert_eq!(owner_of(&snapshot, contested), Some(data_holder));
        }

        /// Reference implementation: repeatedly serve the signer holding the fewest capacity
        /// partitions, ties by id. The single-sort form must agree with it on every input.
        fn reference_select(
            pending: &[PledgeEntry],
            held: &BTreeMap<IrysAddress, usize>,
            available: usize,
        ) -> Vec<PledgeEntry> {
            let mut remaining = pending.to_vec();
            remaining.sort_unstable_by_key(|pledge| pledge.id);
            let mut counts = held.clone();
            let mut winners = Vec::new();
            for _ in 0..available {
                let Some((index, _)) = remaining.iter().enumerate().min_by_key(|(_, pledge)| {
                    (counts.get(&pledge.signer).copied().unwrap_or(0), pledge.id)
                }) else {
                    break;
                };
                let winner = remaining.remove(index);
                *counts.entry(winner.signer).or_default() += 1;
                winners.push(winner);
            }
            winners.sort_unstable_by_key(|pledge| pledge.id);
            winners
        }

        /// `commitment_dedup` rejects duplicate pledge ids upstream, and the reference
        /// `min_by_key` would tie on them, so generated inputs are deduped.
        fn distinct_pledges(specs: Vec<(u8, u8)>) -> Vec<PledgeEntry> {
            let mut seen = HashSet::new();
            specs
                .into_iter()
                .filter(|(_, id)| seen.insert(*id))
                .map(|(signer, id)| pledge(signer, id))
                .collect()
        }

        proptest::proptest! {
            #[test]
            fn matches_greedy_reference(
                specs in proptest::collection::vec((1_u8..4, 0_u8..32), 0..12),
                holdings in proptest::collection::vec((1_u8..4, 0_usize..6), 0..4),
                available in 0_usize..12,
            ) {
                let pending = distinct_pledges(specs);
                let holdings = held(&holdings);

                let actual = EpochSnapshot::water_fill_select(pending.clone(), &holdings, available);
                let expected = reference_select(&pending, &holdings, available);

                proptest::prop_assert_eq!(ids(&actual), ids(&expected));
                proptest::prop_assert!(actual.len() <= available);
                proptest::prop_assert!(actual.windows(2).all(|pair| pair[0].id <= pair[1].id));
            }

            /// The uncontended identity, over arbitrary holdings and pledge distributions.
            #[test]
            fn uncontended_is_always_legacy_order(
                specs in proptest::collection::vec((1_u8..5, 0_u8..40), 0..12),
                holdings in proptest::collection::vec((1_u8..5, 0_usize..50), 0..5),
            ) {
                let pending = distinct_pledges(specs);
                let holdings = held(&holdings);

                let actual = EpochSnapshot::water_fill_select(
                    pending.clone(),
                    &holdings,
                    pending.len(),
                );

                let mut expected = pending;
                expected.sort_unstable_by_key(|pledge| pledge.id);
                proptest::prop_assert_eq!(ids(&actual), ids(&expected));
            }
        }
    }
}
