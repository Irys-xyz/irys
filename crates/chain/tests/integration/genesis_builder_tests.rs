use irys_chain::genesis_builder::{
    GenesisMinerEntry, GenesisMinerManifest, GenesisMinerManifestEntry,
    build_genesis_block_from_commitments, build_signed_genesis_block,
};
use irys_domain::EpochSnapshot;
use irys_types::{CommitmentTransaction, Config, ConsensusConfig, IrysAddress, NodeConfig};
use k256::ecdsa::SigningKey;

const KEY_A: &str = "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0";
const KEY_B: &str = "f57554aff54acd4cfaa084f45a7062d5869c8dbb789f7d6a883fade660960303";

fn make_manifest(entries: Vec<(&str, u64)>) -> GenesisMinerManifest {
    GenesisMinerManifest {
        miners: entries
            .into_iter()
            .map(|(key, pledge_count)| GenesisMinerManifestEntry {
                mining_key: key.to_string(),
                pledge_count,
            })
            .collect(),
    }
}

#[test]
fn into_entries_rejects_duplicate_mining_keys() {
    let manifest = make_manifest(vec![(KEY_A, 5), (KEY_A, 3)]);
    let result = manifest.into_entries();
    match result {
        Ok(_) => panic!("should reject duplicate mining keys"),
        Err(e) => {
            let msg = e.to_string().to_lowercase();
            assert!(
                msg.contains("duplicate"),
                "error should mention 'duplicate', got: {msg}"
            );
        }
    }
}

#[test]
fn into_entries_rejects_zero_pledge_count() {
    let manifest = make_manifest(vec![(KEY_A, 0)]);
    let result = manifest.into_entries();
    match result {
        Ok(_) => panic!("should reject zero pledge_count"),
        Err(e) => {
            let msg = e.to_string().to_lowercase();
            assert!(
                msg.contains("pledge_count"),
                "error should mention 'pledge_count', got: {msg}"
            );
        }
    }
}

#[test]
fn into_entries_accepts_valid_manifest() {
    let manifest = make_manifest(vec![(KEY_A, 5), (KEY_B, 3)]);
    let entries = manifest
        .into_entries()
        .expect("valid manifest should be accepted");
    assert_eq!(entries.len(), 2);
    // Both pledge counts should be present (order may vary due to canonical sorting)
    let mut counts: Vec<u64> = entries.iter().map(|e| e.pledge_count).collect();
    counts.sort();
    assert_eq!(counts, vec![3, 5]);
}

#[test]
fn into_entries_canonicalizes_order() {
    // Manifest with miners in A, B order
    let manifest_ab = make_manifest(vec![(KEY_A, 3), (KEY_B, 5)]);
    let entries_ab = manifest_ab.into_entries().expect("valid");

    // Manifest with miners in reversed (B, A) order
    let manifest_rev = make_manifest(vec![(KEY_B, 5), (KEY_A, 3)]);
    let entries_rev = manifest_rev.into_entries().expect("valid");

    // Both should produce the same canonical order
    assert_eq!(entries_ab.len(), entries_rev.len());
    for (a, b) in entries_ab.iter().zip(entries_rev.iter()) {
        assert_eq!(
            a.signing_key.to_bytes(),
            b.signing_key.to_bytes(),
            "canonical sort should produce identical key order"
        );
        assert_eq!(a.pledge_count, b.pledge_count);
    }
}

fn test_config() -> Config {
    let node_config = NodeConfig::testing().with_consensus(|c| {
        // Ensure deterministic timestamp — testing() defaults to 0 which means "use now()"
        if c.genesis.timestamp_millis == 0 {
            c.genesis.timestamp_millis = 1_700_000_000_000;
        }
        // Difficulty source for genesis builder is config-driven.
        c.genesis.initial_packed_partitions = Some(5.0);
    });
    Config::new_with_random_peer_id(node_config)
}

fn test_config_with_cascade(activation_secs: u64) -> Config {
    use irys_types::{UnixTimestamp, hardfork_config::Cascade};
    let node_config = NodeConfig::testing().with_consensus(|c| {
        // Ensure deterministic timestamp — testing() defaults to 0 which means "use now()"
        if c.genesis.timestamp_millis == 0 {
            c.genesis.timestamp_millis = 1_700_000_000_000;
        }
        c.genesis.initial_packed_partitions = Some(5.0);
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(activation_secs),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
    });
    Config::new_with_random_peer_id(node_config)
}

/// Regression for the devnet cascade-from-genesis incident: a positive
/// activation timestamp at or before the resolved genesis timestamp
/// (1_700_000_000 s) must produce a genesis header with all four data ledgers
/// (>= comparison, matching the epoch-layer predicate); a later activation
/// leaves the two pre-Cascade ledgers. Before the fix, only a literal zero
/// activation timestamp produced four.
#[rstest::rstest]
#[case::before_genesis(1_600_000_000, 4)]
#[case::at_exact_genesis_timestamp(1_700_000_000, 4)]
#[case::after_genesis(1_800_000_000, 2)]
#[tokio::test]
async fn cascade_activation_genesis_ledger_count(
    #[case] activation_secs: u64,
    #[case] expected_ledgers: usize,
) {
    let config = test_config_with_cascade(activation_secs);
    let miners = test_miners();
    let output = build_signed_genesis_block(&config, &miners).await.unwrap();
    assert_eq!(output.block.data_ledgers.len(), expected_ledgers);
}

fn test_miners() -> Vec<GenesisMinerEntry> {
    let key_a = SigningKey::from_slice(&hex::decode(KEY_A).unwrap()).unwrap();
    let key_b = SigningKey::from_slice(&hex::decode(KEY_B).unwrap()).unwrap();

    let mut entries = vec![
        GenesisMinerEntry {
            signing_key: key_a,
            pledge_count: 3,
        },
        GenesisMinerEntry {
            signing_key: key_b,
            pledge_count: 2,
        },
    ];
    // Sort by IrysAddress to match canonical order from into_entries()
    entries.sort_by_cached_key(|e| {
        use alloy_signer::utils::secret_key_to_address;
        IrysAddress::from(secret_key_to_address(&e.signing_key))
    });
    entries
}

#[tokio::test]
async fn build_signed_genesis_block_is_deterministic() {
    let cfg1 = test_config();
    let cfg2 = test_config();
    let miners = test_miners();

    let output_1 = build_signed_genesis_block(&cfg1, &miners).await.unwrap();
    let output_2 = build_signed_genesis_block(&cfg2, &miners).await.unwrap();

    // Block hashes must match
    assert_eq!(
        output_1.block.block_hash, output_2.block.block_hash,
        "genesis block hash must be deterministic"
    );

    // Commitment count must match
    assert_eq!(output_1.commitments.len(), output_2.commitments.len());

    // Every commitment ID must match in order
    for (c1, c2) in output_1.commitments.iter().zip(output_2.commitments.iter()) {
        assert_eq!(
            c1.id(),
            c2.id(),
            "commitment IDs must be identical and in the same order"
        );
    }
}

#[tokio::test]
async fn partition_assignments_are_deterministic() {
    let cfg1 = test_config();
    let cfg2 = test_config();
    let miners = test_miners();
    let total_pledges: usize = miners.iter().map(|m| m.pledge_count as usize).sum();

    let output_1 = build_signed_genesis_block(&cfg1, &miners).await.unwrap();
    let output_2 = build_signed_genesis_block(&cfg2, &miners).await.unwrap();

    // Create two EpochSnapshots from separate genesis builds to test cross-node determinism
    let snap_1 = EpochSnapshot::new(output_1.block, output_1.commitments, &cfg1);
    let snap_2 = EpochSnapshot::new(output_2.block, output_2.commitments, &cfg2);

    // Extract partition assignments from both snapshots.
    // After genesis init, some pledged capacity partitions are moved to data partitions
    // via backfill_missing_partitions, so we must check both maps.
    let cap_1 = &snap_1.partition_assignments.capacity_partitions;
    let cap_2 = &snap_2.partition_assignments.capacity_partitions;
    let data_1 = &snap_1.partition_assignments.data_partitions;
    let data_2 = &snap_2.partition_assignments.data_partitions;

    // Capacity partition assignments must match
    assert_eq!(
        cap_1.len(),
        cap_2.len(),
        "capacity partition assignment count must match"
    );
    for ((hash_1, assign_1), (hash_2, assign_2)) in cap_1.iter().zip(cap_2.iter()) {
        assert_eq!(hash_1, hash_2, "capacity partition hashes must match");
        assert_eq!(
            assign_1, assign_2,
            "capacity partition assignments must match for partition {hash_1}"
        );
    }

    // Data partition assignments must match
    assert_eq!(
        data_1.len(),
        data_2.len(),
        "data partition assignment count must match"
    );
    for ((hash_1, assign_1), (hash_2, assign_2)) in data_1.iter().zip(data_2.iter()) {
        assert_eq!(hash_1, hash_2, "data partition hashes must match");
        assert_eq!(
            assign_1, assign_2,
            "data partition assignments must match for partition {hash_1}"
        );
    }

    // Verify we actually assigned partitions (not a vacuous pass).
    // Total assigned (capacity + data) must equal the total pledge count.
    let total_assigned = cap_1.len() + data_1.len();
    assert_eq!(
        total_assigned, total_pledges,
        "every pledge should have a partition assignment (capacity + data)"
    );
}

#[tokio::test]
async fn build_genesis_from_existing_commitments_matches_generated() {
    let config = test_config();
    let miners = test_miners();

    // First, generate commitments the normal way
    let generated = build_signed_genesis_block(&config, &miners).await.unwrap();

    // Now use those commitments to build a genesis block from existing commitments.
    // Use the first miner's key as the block signer (same as build_signed_genesis_block).
    let from_existing = build_genesis_block_from_commitments(
        &config,
        generated.commitments.clone(),
        &miners[0].signing_key,
    )
    .unwrap();

    // Both should produce the same block hash (same commitments, same config, same signer)
    assert_eq!(
        generated.block.block_hash, from_existing.block.block_hash,
        "genesis from existing commitments should match generated genesis"
    );
    assert_eq!(generated.commitments.len(), from_existing.commitments.len());
}

#[tokio::test]
async fn build_genesis_from_commitments_rejects_duplicate_txids() {
    let config = test_config();

    // Create a valid commitment, then duplicate it
    let generated = build_signed_genesis_block(&config, &test_miners())
        .await
        .unwrap();

    let mut duped = generated.commitments;
    // Duplicate the first commitment
    duped.push(duped[0].clone());

    let result =
        build_genesis_block_from_commitments(&config, duped, &test_miners()[0].signing_key);
    assert!(result.is_err(), "should reject duplicate commitment txids");
    let msg = result
        .err()
        .expect("expected Err")
        .to_string()
        .to_lowercase();
    assert!(
        msg.contains("duplicate"),
        "error should mention 'duplicate', got: {msg}"
    );
}

#[tokio::test]
async fn build_signed_genesis_rejects_non_canonical_miner_order() {
    let config = test_config();
    let mut miners = test_miners();

    // Reverse the canonical order
    miners.reverse();

    let result = build_signed_genesis_block(&config, &miners).await;
    assert!(
        result.is_err(),
        "should reject non-canonical miner ordering"
    );
    let msg = result
        .err()
        .expect("expected Err")
        .to_string()
        .to_lowercase();
    assert!(
        msg.contains("sorted"),
        "error should mention sorting, got: {msg}"
    );
}

#[tokio::test]
async fn build_genesis_from_commitments_rejects_missing_stake() {
    let config = test_config();

    // Create valid commitments, then remove all stakes
    let generated = build_signed_genesis_block(&config, &test_miners())
        .await
        .unwrap();

    let pledges_only: Vec<_> = generated
        .commitments
        .into_iter()
        .filter(|c| {
            matches!(
                c.commitment_type(),
                irys_types::CommitmentTypeV2::Pledge { .. }
            )
        })
        .collect();

    let result =
        build_genesis_block_from_commitments(&config, pledges_only, &test_miners()[0].signing_key);
    assert!(result.is_err(), "should reject commitments without a stake");
    let msg = result
        .err()
        .expect("expected Err")
        .to_string()
        .to_lowercase();
    assert!(
        msg.contains("stake"),
        "error should mention 'stake', got: {msg}"
    );
}

/// Testing geometry is 10-chunk partitions with 2-chunk recall ranges: this
/// resize halves the recall range, so a second scaling would show as a 2x error.
fn test_config_with_fission(activation_secs: u64) -> Config {
    use irys_types::{UnixTimestamp, hardfork_config::Fission};
    let mut config = test_config().node_config.clone();
    let consensus = config.consensus.get_mut();
    consensus.hardforks.fission = Some(Fission {
        activation_timestamp: UnixTimestamp::from_secs(activation_secs),
        partition_chunks: 4,
        recall_chunks: 1,
        target_ingress_bytes_per_second: 32,
        minimum_partition_ids: 0,
        // Above the legacy count, so a legacy-packed genesis assignment shows.
        entropy_packing_iterations: consensus
            .entropy_packing_iterations
            .checked_add(1)
            .expect("legacy packing iterations plus 1 fits in u32"),
        activation_difficulty: None,
    });
    Config::new_with_random_peer_id(config)
}

/// Genesis at 1_700_000_000 s is activation block E when Fission's timestamp
/// is at or before it. Its difficulty is computed for the resized recall range
/// once; neither genesis nor its children scale it again.
#[rstest::rstest]
#[case::before_genesis(1_600_000_000, true)]
#[case::at_exact_genesis_timestamp(1_700_000_000, true)]
#[case::after_genesis(1_800_000_000, false)]
#[tokio::test]
async fn fission_genesis_difficulty_is_sized_once(
    #[case] activation_secs: u64,
    #[case] activates_at_genesis: bool,
) {
    let config = test_config_with_fission(activation_secs);
    let consensus = &config.consensus;
    let fission = consensus.hardforks.fission.unwrap();
    let output = build_signed_genesis_block(&config, &test_miners())
        .await
        .unwrap();
    let genesis = output.block.clone();
    let packed = consensus.genesis.initial_packed_partitions.unwrap();
    let legacy_diff = irys_types::calculate_initial_difficulty(
        consensus,
        consensus.num_chunks_in_recall_range,
        packed,
    )
    .unwrap();
    let resized_diff =
        irys_types::calculate_initial_difficulty(consensus, fission.recall_chunks, packed).unwrap();
    assert_ne!(legacy_diff, resized_diff);

    let snapshot = EpochSnapshot::new(output.block, output.commitments, &config);
    let context = snapshot.consensus_context();
    if activates_at_genesis {
        let state = snapshot.partition_resize.expect("genesis is E");
        assert_eq!(state.activation_height, 0);
        assert_eq!(state.activation_hash, genesis.block_hash);
        assert_eq!(
            state.sampling_origin,
            genesis.vdf_limiter_info.global_step_number + 1
        );
        assert_eq!(genesis.diff, resized_diff);
        assert_ne!(
            genesis.diff,
            fission
                .scaled_activation_difficulty(resized_diff, consensus.num_chunks_in_recall_range),
            "the resized genesis difficulty must not be scaled again"
        );
        assert_eq!(context.geometry().recall_chunks, fission.recall_chunks);
        assert_eq!(
            context.geometry().partition_chunks,
            fission.partition_chunks
        );
    } else {
        assert!(snapshot.partition_resize.is_none());
        assert_eq!(genesis.diff, legacy_diff);
        assert!(context.pending_activation());
    }
    // Height 1 is neither an epoch block nor an adjustment block.
    let (child_diff, stats) = context.child_difficulty(1, genesis.timestamp, &genesis);
    assert!(stats.is_none());
    assert_eq!(child_diff, genesis.diff);

    // The first positive-height epoch block, past the activation timestamp, is
    // a second E only when genesis was not E. After a genesis E it gets the
    // normal adjustment, with no activation scaling on top.
    let epoch_height = consensus.epoch.num_blocks_in_epoch;
    let later = irys_types::UnixTimestampMs::from_millis(1_900_000_000_000);
    assert_eq!(
        context.activates_at(epoch_height, later.to_secs()),
        !activates_at_genesis
    );
    let (normal, _) = irys_types::calculate_difficulty(
        epoch_height,
        genesis.last_diff_timestamp,
        later,
        genesis.diff,
        &consensus.difficulty_adjustment,
    );
    let (epoch_diff, _) = context.child_difficulty(epoch_height, later, &genesis);
    if activates_at_genesis {
        assert_eq!(epoch_diff, normal);
    } else {
        assert_eq!(
            epoch_diff,
            fission.scaled_activation_difficulty(normal, consensus.num_chunks_in_recall_range)
        );
    }
}

/// Activating Fission at genesis starts the chain as if Fission was always
/// active: no legacy pool is preserved, the pool is sized by the resized rules
/// for the slots genesis requests, and every genesis assignment takes the
/// Fission packing.
#[tokio::test]
async fn fission_genesis_starts_as_if_always_active() {
    use irys_types::partition_packing::PartitionPacking;

    let miners = test_miners();
    let mut legacy_node_config = test_config().node_config.clone();
    // Legacy comparison branch: Fission is active in the testing preset.
    legacy_node_config.consensus.get_mut().hardforks.fission = None;
    let legacy_config = Config::new_with_random_peer_id(legacy_node_config);
    let fission_config = test_config_with_fission(0);
    let legacy_output = build_signed_genesis_block(&legacy_config, &miners)
        .await
        .unwrap();
    let fission_output = build_signed_genesis_block(&fission_config, &miners)
        .await
        .unwrap();
    // Same commitments, so the partition-hash chain and pledges are the same.
    let legacy_ids: Vec<_> = legacy_output
        .commitments
        .iter()
        .map(CommitmentTransaction::id)
        .collect();
    let fission_ids: Vec<_> = fission_output
        .commitments
        .iter()
        .map(CommitmentTransaction::id)
        .collect();
    assert_eq!(legacy_ids, fission_ids);

    let legacy = EpochSnapshot::new(
        legacy_output.block,
        legacy_output.commitments,
        &legacy_config,
    );
    let resized = EpochSnapshot::new(
        fission_output.block,
        fission_output.commitments,
        &fission_config,
    );
    let state = resized.partition_resize.expect("genesis is E");
    assert!(legacy.partition_resize.is_none());
    assert_eq!(state.preserved_id_floor, 0, "no legacy pool to preserve");

    // The pool is the resized target for the data partitions the genesis slots
    // request, filled or not: this fixture has fewer pledges than slot replicas.
    let assigned = resized.partition_assignments.data_partitions.len() as u64;
    assert!(assigned > 0, "backfill filled no genesis slot");
    assert!(
        assigned < genesis_slot_partitions(&resized),
        "the fixture must leave genesis slots unfilled"
    );
    assert_eq!(
        resized.all_active_partitions.len() as u64,
        expected_genesis_pool(&resized)
    );
    let shared = legacy
        .all_active_partitions
        .len()
        .min(resized.all_active_partitions.len());
    assert_eq!(
        legacy.all_active_partitions[..shared],
        resized.all_active_partitions[..shared]
    );

    let fission = PartitionPacking::Sha256Matrix {
        iterations: state.params.entropy_packing_iterations,
    };
    assert_ne!(fission, PartitionPacking::legacy(&fission_config.consensus));
    let assignments: Vec<_> = resized
        .partition_assignments
        .data_partitions
        .values()
        .chain(resized.partition_assignments.capacity_partitions.values())
        .collect();
    assert!(!assignments.is_empty());
    for assignment in assignments {
        assert_eq!(
            assignment.packing, fission,
            "genesis partition {} is not packed at the Fission count",
            assignment.partition_hash
        );
    }

    let pledges: Vec<_> = resized
        .commitment_state
        .pledge_commitments
        .values()
        .flatten()
        .collect();
    assert!(!pledges.is_empty());
    assert!(
        pledges.iter().all(|pledge| pledge.partition_hash.is_some()),
        "a genesis pledge has no partition"
    );
}

/// Data partitions the genesis slots request: the assigned ones plus the
/// replicas backfill left unfilled.
fn genesis_slot_partitions(snapshot: &EpochSnapshot) -> u64 {
    let assigned = snapshot.partition_assignments.data_partitions.len() as u64;
    let unfilled: u64 = snapshot
        .ledgers
        .active_ledgers()
        .into_iter()
        .flat_map(|ledger| snapshot.ledgers[ledger].get_slot_needs())
        .map(|(_, needed)| needed as u64)
        .sum();
    assigned + unfilled
}

/// The resized capacity rule for the requested slot partitions, before the
/// configured minimums.
fn genesis_policy_pool(snapshot: &EpochSnapshot) -> u64 {
    let requested = genesis_slot_partitions(snapshot);
    requested + snapshot.resize_capacity_reserve(requested).unwrap()
}

/// Partition IDs a genesis activation block must create.
fn expected_genesis_pool(snapshot: &EpochSnapshot) -> u64 {
    let state = snapshot.partition_resize.expect("genesis is E");
    genesis_policy_pool(snapshot)
        .max(state.params.minimum_partition_ids)
        .max(
            snapshot
                .config
                .consensus
                .epoch
                .num_capacity_partitions
                .unwrap_or(0),
        )
}

fn with_consensus(config: &Config, change: impl FnOnce(&mut ConsensusConfig)) -> Config {
    let mut node_config = config.node_config.clone();
    change(node_config.consensus.get_mut());
    Config::new_with_random_peer_id(node_config)
}

async fn fission_genesis_snapshot(config: &Config, miners: &[GenesisMinerEntry]) -> EpochSnapshot {
    let output = build_signed_genesis_block(config, miners).await.unwrap();
    EpochSnapshot::new(output.block, output.commitments, config)
}

/// Each configured minimum sets the genesis pool when it is above the resized
/// capacity rule. The extra IDs are capacity partitions at the Fission packing.
#[rstest::rstest]
#[case::minimum_partition_ids(true)]
#[case::num_capacity_partitions(false)]
#[tokio::test]
async fn fission_genesis_pool_meets_configured_minimum(#[case] fission_minimum: bool) {
    let miners = test_miners();
    let base_config = test_config_with_fission(0);
    let policy = genesis_policy_pool(&fission_genesis_snapshot(&base_config, &miners).await);
    let minimum = policy + 7;
    let config = with_consensus(&base_config, |consensus| {
        if fission_minimum {
            consensus
                .hardforks
                .fission
                .as_mut()
                .unwrap()
                .minimum_partition_ids = minimum;
        } else {
            consensus.epoch.num_capacity_partitions = Some(minimum);
        }
    });
    let snapshot = fission_genesis_snapshot(&config, &miners).await;
    assert_eq!(genesis_policy_pool(&snapshot), policy);
    assert_eq!(snapshot.all_active_partitions.len() as u64, minimum);

    let state = snapshot.partition_resize.expect("genesis is E");
    let fission = irys_types::partition_packing::PartitionPacking::Sha256Matrix {
        iterations: state.params.entropy_packing_iterations,
    };
    assert!(
        snapshot
            .partition_assignments
            .data_partitions
            .values()
            .chain(snapshot.partition_assignments.capacity_partitions.values())
            .all(|assignment| assignment.packing == fission)
    );
}

/// With fewer distinct miners than replicas per slot, backfill fills each
/// genesis slot with at most one partition per miner. The pool is still sized
/// for every requested replica, and every pledge still gets a partition.
#[tokio::test]
async fn fission_genesis_with_too_few_distinct_miners() {
    let mut miners = test_miners();
    for miner in &mut miners {
        miner.pledge_count = 20;
    }
    let config = with_consensus(&test_config_with_fission(0), |consensus| {
        consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(3);
    });
    let snapshot = fission_genesis_snapshot(&config, &miners).await;

    assert_eq!(
        snapshot.all_active_partitions.len() as u64,
        expected_genesis_pool(&snapshot)
    );
    let mut slots_checked = 0;
    for ledger in snapshot.ledgers.active_ledgers() {
        for slot in snapshot.ledgers.get_slots(ledger) {
            let mut slot_miners = std::collections::HashSet::new();
            for hash in &slot.partitions {
                let assignment = snapshot.partition_assignments.data_partitions[hash];
                assert!(
                    slot_miners.insert(assignment.miner_address),
                    "two replicas of one slot belong to one miner"
                );
            }
            assert!(slot.partitions.len() <= miners.len());
            slots_checked += 1;
        }
    }
    assert!(slots_checked > 0);
    assert!(
        genesis_slot_partitions(&snapshot)
            > snapshot.partition_assignments.data_partitions.len() as u64,
        "two miners cannot fill three replicas per slot"
    );
    assert!(
        snapshot
            .commitment_state
            .pledge_commitments
            .values()
            .flatten()
            .all(|pledge| pledge.partition_hash.is_some()),
        "a genesis pledge has no partition"
    );
}

/// Every node that builds the genesis epoch snapshot (the genesis node, a
/// restart, a syncing peer) gets the same pool and assignments.
#[tokio::test]
async fn fission_genesis_snapshot_is_deterministic() {
    let config = test_config_with_fission(0);
    let output = build_signed_genesis_block(&config, &test_miners())
        .await
        .unwrap();
    let first = EpochSnapshot::new(output.block.clone(), output.commitments.clone(), &config);
    let second = EpochSnapshot::new(output.block, output.commitments, &config);
    assert_eq!(first.partition_resize, second.partition_resize);
    assert_eq!(first.all_active_partitions, second.all_active_partitions);
    assert_eq!(
        first.partition_assignments.data_partitions,
        second.partition_assignments.data_partitions
    );
    assert_eq!(
        first.partition_assignments.capacity_partitions,
        second.partition_assignments.capacity_partitions
    );
    for ledger in first.ledgers.active_ledgers() {
        let first_slots: Vec<_> = first
            .ledgers
            .get_slots(ledger)
            .iter()
            .map(|slot| slot.partitions.clone())
            .collect();
        let second_slots: Vec<_> = second
            .ledgers
            .get_slots(ledger)
            .iter()
            .map(|slot| slot.partitions.clone())
            .collect();
        assert_eq!(first_slots, second_slots);
    }
}

/// A config that makes genesis Fission's activation block is refused for a
/// genesis built without Fission, and accepted for one built with it.
#[tokio::test]
async fn fission_genesis_activation_guard_refuses_legacy_genesis() {
    use irys_chain::genesis_builder::ensure_genesis_matches_fission_activation;
    let miners = test_miners();
    let legacy_config = test_config();
    let fission_config = test_config_with_fission(0);
    let legacy = build_signed_genesis_block(&legacy_config, &miners)
        .await
        .unwrap();
    let resized = build_signed_genesis_block(&fission_config, &miners)
        .await
        .unwrap();

    ensure_genesis_matches_fission_activation(&legacy_config, &legacy.block, &legacy.commitments)
        .unwrap();
    ensure_genesis_matches_fission_activation(
        &fission_config,
        &resized.block,
        &resized.commitments,
    )
    .unwrap();
    // Activation after genesis: E is a later epoch block, nothing to check.
    ensure_genesis_matches_fission_activation(
        &test_config_with_fission(1_800_000_000),
        &legacy.block,
        &legacy.commitments,
    )
    .unwrap();
    let err = ensure_genesis_matches_fission_activation(
        &fission_config,
        &legacy.block,
        &legacy.commitments,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match a Fission genesis built from this config"),
        "{err}"
    );

    // Legacy rate 2 x 0.3 rounds to 1 hash; Fission rate 1 x 0.3 rounds to 0.
    // The guard must refuse with the activation message, not tell the operator
    // to raise the packed count (that path can reach equal rates).
    let with_packed = |config: &Config| {
        let mut node_config = config.node_config.clone();
        node_config
            .consensus
            .get_mut()
            .genesis
            .initial_packed_partitions = Some(0.3);
        Config::new_with_random_peer_id(node_config)
    };
    let legacy_low_rate = build_signed_genesis_block(&with_packed(&legacy_config), &miners)
        .await
        .unwrap();
    let err = ensure_genesis_matches_fission_activation(
        &with_packed(&fission_config),
        &legacy_low_rate.block,
        &legacy_low_rate.commitments,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match a Fission genesis built from this config"),
        "{err}"
    );
}

/// A genesis E uses the fixed activation difficulty without scaling it.
#[tokio::test]
async fn fission_genesis_uses_fixed_activation_difficulty() {
    use irys_chain::genesis_builder::ensure_genesis_matches_fission_activation;
    use irys_types::{U256, hardfork_config::Fission};

    let miners = test_miners();
    let mut node_config = test_config_with_fission(0).node_config.clone();
    let fission = node_config
        .consensus
        .get_mut()
        .hardforks
        .fission
        .as_mut()
        .unwrap();
    *fission = Fission {
        activation_difficulty: Some(U256::from(1_000_000_u64)),
        ..*fission
    };
    let config = Config::new_with_random_peer_id(node_config);
    let output = build_signed_genesis_block(&config, &miners).await.unwrap();
    assert_eq!(output.block.diff, U256::from(1_000_000_u64));
    ensure_genesis_matches_fission_activation(&config, &output.block, &output.commitments).unwrap();

    let legacy_config = test_config();
    let legacy = build_signed_genesis_block(&legacy_config, &miners)
        .await
        .unwrap();
    let err =
        ensure_genesis_matches_fission_activation(&config, &legacy.block, &legacy.commitments)
            .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match [hardforks.fission] activation_difficulty 1000000"),
        "{err}"
    );

    // A fixed difficulty is invalid when E is after genesis. Both public
    // builders run this check before they return.
    let mut later_config = test_config_with_fission(1_800_000_000).node_config.clone();
    later_config
        .consensus
        .get_mut()
        .hardforks
        .fission
        .as_mut()
        .unwrap()
        .activation_difficulty = Some(U256::from(1_000_000_u64));
    let later_config = Config::new_with_random_peer_id(later_config);
    let err = build_signed_genesis_block(&later_config, &miners)
        .await
        .err()
        .expect("a later E must reject the fixed difficulty");
    assert!(
        err.to_string().contains("activation_difficulty")
            && err.to_string().contains("not the Fission activation block"),
        "{err}"
    );
    let err = build_genesis_block_from_commitments(
        &later_config,
        legacy.commitments.clone(),
        &miners[0].signing_key,
    )
    .err()
    .expect("a later E must reject the fixed difficulty");
    assert!(
        err.to_string().contains("activation_difficulty")
            && err.to_string().contains("not the Fission activation block"),
        "{err}"
    );

    // With no fixed value, a later activation passes as before.
    let later_config = test_config_with_fission(1_800_000_000);
    let later = build_signed_genesis_block(&later_config, &miners)
        .await
        .unwrap();
    ensure_genesis_matches_fission_activation(&later_config, &later.block, &later.commitments)
        .unwrap();

    // A fixed value equal to the legacy genesis difficulty would let a legacy
    // genesis pass as a Fission one.
    let mut same_as_legacy = config.node_config.clone();
    if let Some(fission) = same_as_legacy
        .consensus
        .get_mut()
        .hardforks
        .fission
        .as_mut()
    {
        fission.activation_difficulty = Some(legacy.block.diff);
    }
    let same_as_legacy = Config::new_with_random_peer_id(same_as_legacy);
    let err = build_signed_genesis_block(&same_as_legacy, &miners)
        .await
        .err()
        .expect("the builder must reject an ambiguous fixed difficulty");
    assert!(err.to_string().contains("cannot tell"), "{err}");

    // The fixed path must fail closed when the legacy fingerprint cannot be
    // computed.
    let mut low_rate = config.node_config.clone();
    low_rate
        .consensus
        .get_mut()
        .genesis
        .initial_packed_partitions = Some(0.1);
    let low_rate = Config::new_with_random_peer_id(low_rate);
    let err = build_signed_genesis_block(&low_rate, &miners)
        .await
        .err()
        .expect("the builder must require a legacy difficulty fingerprint");
    assert!(
        err.to_string()
            .contains("cannot compute the legacy genesis difficulty"),
        "{err}"
    );
    assert!(
        err.to_string()
            .contains("Increase consensus.genesis.initial_packed_partitions"),
        "{err}"
    );

    let snapshot = EpochSnapshot::new(output.block, output.commitments, &config);
    assert!(snapshot.partition_resize.is_some(), "genesis is E");
}

/// At a genesis activation, each ledger gets `ceil(one epoch of target ingress
/// / partition_chunks)` slots. Slots are filled in ledger order. When one
/// epoch of ingress fits one partition, every ledger gets one slot with a
/// partition.
#[tokio::test]
async fn fission_genesis_derived_reserve_gives_every_ledger_a_partition() {
    use irys_types::{DataLedger, hardfork_config::Fission};

    let miners = vec![GenesisMinerEntry {
        signing_key: SigningKey::from_slice(&hex::decode(KEY_A).unwrap()).unwrap(),
        pledge_count: 20,
    }];
    let mut node_config = test_config_with_fission(0).node_config.clone();
    let consensus = node_config.consensus.get_mut();
    let partition_chunks = 8;
    let target_ingress_bytes_per_second = partition_chunks * consensus.chunk_size
        / consensus.epoch.num_blocks_in_epoch
        / consensus.difficulty_adjustment.block_time;
    assert!(target_ingress_bytes_per_second > 0);
    let fission = consensus.hardforks.fission.as_mut().unwrap();
    *fission = Fission {
        partition_chunks,
        target_ingress_bytes_per_second,
        ..*fission
    };
    let fission = *fission;
    let reserve_chunks = fission.reserve_chunks(consensus).unwrap();
    assert!((1..=partition_chunks).contains(&reserve_chunks));
    let config = Config::new_with_random_peer_id(node_config);
    let output = build_signed_genesis_block(&config, &miners).await.unwrap();
    let snapshot = EpochSnapshot::new(output.block, output.commitments, &config);
    assert!(snapshot.partition_resize.is_some(), "genesis is E");

    for ledger in snapshot.ledgers.active_ledgers() {
        let slots = snapshot.ledgers.get_slots(ledger);
        assert_eq!(slots.len(), 1, "{ledger:?} keeps only its epoch-0 slot");
        assert!(
            !slots[0].partitions.is_empty(),
            "{ledger:?} slot 0 has no partition"
        );
    }
    assert!(
        snapshot
            .ledgers
            .active_ledgers()
            .contains(&DataLedger::Submit)
    );
}
