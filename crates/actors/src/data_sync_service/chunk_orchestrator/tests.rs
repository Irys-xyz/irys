use super::{DispatchStart, *};
use crate::{
    chunk_fetcher::{ChunkFetchFailureKind, MockChunkFetcher},
    metrics,
    test_helpers::build_test_service_senders,
};
use irys_database::DatabaseProvider;
use irys_database::{
    DatabaseProviderTestExt as _, cache_chunk, cache_data_root,
    store_external_ingress_proof_checked,
};
use irys_domain::ChunkType;
use irys_domain::{BlockTree, StorageModuleInfo};
use irys_testing_utils::TempDirBuilder;
use irys_types::{
    Config, ConsensusConfig, DataLedger, DataTransaction, DataTransactionLedger, H256,
    IngressProof, IrysAddress, LedgerChunkOffset, LedgerChunkRange, NodeConfig, PeerAddress,
    PeerListItem, TxChunkOffset, UnixTimestamp, hardfork_config::Cascade, irys::IrysSigner,
    ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ie,
};
use nodit::interval::ii;
use std::sync::atomic::{AtomicU64, Ordering};

fn test_config(base_directory: std::path::PathBuf, num_chunks: u64) -> Config {
    test_config_with_pending_limit(base_directory, num_chunks, 1_000)
}

fn test_config_with_pending_limit(
    base_directory: std::path::PathBuf,
    num_chunks: u64,
    max_pending_chunk_requests: u64,
) -> Config {
    let mut node_config = NodeConfig {
        consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: num_chunks,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: irys_types::ReplicaCount::new(1),
            entropy_packing_iterations: 1,
            block_migration_depth: 1,
            chain_id: 1,
            ..ConsensusConfig::testing()
        }),
        base_directory,
        ..NodeConfig::testing()
    };
    node_config.data_sync.max_pending_chunk_requests = max_pending_chunk_requests;
    Config::new_with_random_peer_id(node_config)
}

fn packed_sm(config: &Config, num_chunks: u64) -> Arc<StorageModule> {
    packed_sm_for_ledger(config, num_chunks, DataLedger::Publish)
}

fn packed_sm_for_ledger(
    config: &Config,
    num_chunks: u64,
    ledger: DataLedger,
) -> Arc<StorageModule> {
    let pa = PartitionAssignment {
        ledger_id: Some(ledger.into()),
        slot_index: Some(0),
        miner_address: IrysAddress::from([1_u8; 20]),
        partition_hash: H256::random(),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let info = StorageModuleInfo {
        id: 0,
        partition_assignment: Some(pa),
        submodules: vec![(
            partition_chunk_offset_ie!(0, num_chunks as u32),
            "chunks".into(),
        )],
    };
    let sm = Arc::new(StorageModule::new(&info, config).expect("storage module"));
    sm.pack_with_zeros();
    sm
}

fn unpacked_sm_for_ledger(
    config: &Config,
    num_chunks: u64,
    ledger: DataLedger,
) -> Arc<StorageModule> {
    let pa = PartitionAssignment {
        ledger_id: Some(ledger.into()),
        slot_index: Some(0),
        miner_address: IrysAddress::from([1_u8; 20]),
        partition_hash: H256::random(),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let info = StorageModuleInfo {
        id: 0,
        partition_assignment: Some(pa),
        submodules: vec![(
            partition_chunk_offset_ie!(0, num_chunks as u32),
            "chunks".into(),
        )],
    };
    Arc::new(StorageModule::new(&info, config).expect("storage module"))
}

fn write_synced_chunk(sm: &StorageModule, offset: u32, chunk_size: usize, kind: ChunkType) {
    assert!(
        sm.write_chunk(
            PartitionChunkOffset::from(offset),
            vec![0xD4; chunk_size],
            kind,
        ),
        "write at {offset}"
    );
    sm.force_sync_pending_chunks().expect("sync");
}

fn open_test_db(config: &Config) -> DatabaseProvider {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = config
        .node_config
        .base_directory
        .join(format!("orchestrator-db-{n}"));
    DatabaseProvider::for_testing(&path, &path.join("cache")).expect("open orchestrator test db")
}

fn make_orchestrator(sm: Arc<StorageModule>, config: &Config) -> ChunkOrchestrator {
    let db = open_test_db(config);
    make_orchestrator_with_db(sm, config, db).0
}

fn try_make_orchestrator(
    sm: Arc<StorageModule>,
    config: &Config,
    ledger_id: u32,
) -> Option<ChunkOrchestrator> {
    let db = open_test_db(config);
    let genesis = irys_testing_utils::new_mock_signed_header();
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, _receivers) = build_test_service_senders();
    let storage_modules = Arc::new(RwLock::new(vec![sm.clone()]));
    ChunkOrchestrator::try_new_for_ledger(
        sm,
        storage_modules,
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        Arc::new(MockChunkFetcher::new(ledger_id as usize)),
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
        ledger_id,
    )
}

fn make_orchestrator_with_db_and_rx(
    sm: Arc<StorageModule>,
    config: &Config,
    db: DatabaseProvider,
) -> (
    ChunkOrchestrator,
    Arc<MockChunkFetcher>,
    tokio::sync::mpsc::UnboundedReceiver<irys_types::Traced<DataSyncServiceMessage>>,
) {
    let genesis = irys_testing_utils::new_mock_signed_header();
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, receivers) = build_test_service_senders();
    let ledger_id: u32 = DataLedger::Publish.into();
    let fetcher = Arc::new(MockChunkFetcher::new(ledger_id as usize));
    let orchestrator = ChunkOrchestrator::new(
        sm,
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        fetcher.clone(),
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
    );
    (orchestrator, fetcher, receivers.data_sync)
}

fn make_orchestrator_with_db(
    sm: Arc<StorageModule>,
    config: &Config,
    db: DatabaseProvider,
) -> (ChunkOrchestrator, Arc<MockChunkFetcher>) {
    let (orchestrator, fetcher, _rx) = make_orchestrator_with_db_and_rx(sm, config, db);
    (orchestrator, fetcher)
}

fn make_orchestrator_with_ledger_chunks(
    sm: Arc<StorageModule>,
    config: &Config,
    total_chunks: u64,
) -> ChunkOrchestrator {
    make_orchestrator_with_ledger_total(sm, config, DataLedger::Publish, total_chunks)
}

fn make_orchestrator_with_ledger_total(
    sm: Arc<StorageModule>,
    config: &Config,
    ledger: DataLedger,
    total_chunks: u64,
) -> ChunkOrchestrator {
    let db = open_test_db(config);
    make_orchestrator_with_ledger_total_and_db(sm, config, ledger, total_chunks, db)
}

fn make_orchestrator_with_ledger_total_and_db(
    sm: Arc<StorageModule>,
    config: &Config,
    ledger: DataLedger,
    total_chunks: u64,
    db: DatabaseProvider,
) -> ChunkOrchestrator {
    use irys_testing_utils::IrysBlockHeaderTestExt as _;

    let mut genesis = irys_testing_utils::new_mock_signed_header();
    genesis.data_ledgers[ledger].total_chunks = total_chunks;
    genesis.test_sign();
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, _receivers) = build_test_service_senders();
    ChunkOrchestrator::new(
        sm,
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        Arc::new(MockChunkFetcher::new(ledger as usize)),
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
    )
}

/// Makes `offset` durably `Data` the way the write path does: buffer, then
/// flush + fsync. `is_data_chunk_durable_at` only becomes true after the fsync.
fn store_durable_data(sm: &StorageModule, offset: PartitionChunkOffset, chunk_size: usize) {
    assert!(
        !sm.is_data_chunk_durable_at(offset),
        "offset must start non-durable"
    );
    sm.write_chunk(offset, vec![9_u8; chunk_size], ChunkType::Data);
    assert!(
        !sm.is_data_chunk_durable_at(offset),
        "a buffered write must not be reported as durable"
    );
    sm.force_sync_pending_chunks().expect("flush");
    assert!(
        sm.is_data_chunk_durable_at(offset),
        "an fsynced write must be reported as durable"
    );
}

/// Track `offset` in `state`. A Pending offset also joins the FIFO tail.
fn insert_request(
    orch: &mut ChunkOrchestrator,
    offset: PartitionChunkOffset,
    request_state: ChunkRequestState,
    local_cache_miss: bool,
) {
    let pending = matches!(request_state, ChunkRequestState::Pending);
    let delayed = matches!(request_state, ChunkRequestState::Delayed { .. });
    orch.chunk_requests.insert(
        offset,
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state,
            attempt_count: u32::from(!pending),
            retry_round: u32::from(delayed),
            ready_since: Instant::now(),
        },
    );
    if pending {
        orch.ready_offsets.push_back(offset);
    }
}

fn insert_requested(orch: &mut ChunkOrchestrator, offset: PartitionChunkOffset, peer: IrysAddress) {
    insert_request(
        orch,
        offset,
        ChunkRequestState::Requested(peer, Instant::now()),
        false,
    );
}

fn insert_pending(orch: &mut ChunkOrchestrator, offset: PartitionChunkOffset) {
    insert_request(orch, offset, ChunkRequestState::Pending, false);
}

/// A retry whose deadline is `now`. The memo is set so the test can see the
/// new attempt cycle clear it.
fn insert_due(orch: &mut ChunkOrchestrator, offset: PartitionChunkOffset, now: Instant) {
    insert_request(
        orch,
        offset,
        ChunkRequestState::Delayed { retry_at: now },
        true,
    );
}

fn add_assigned_peer(
    orch: &mut ChunkOrchestrator,
    config: &Config,
    byte: u8,
    port: u16,
) -> IrysAddress {
    let assignment = orch
        .storage_module
        .partition_assignment()
        .expect("assigned storage module");
    add_peer_with_assignment(orch, config, byte, port, assignment)
}

fn add_peer_with_assignment(
    orch: &mut ChunkOrchestrator,
    config: &Config,
    byte: u8,
    port: u16,
    assignment: PartitionAssignment,
) -> IrysAddress {
    let address = IrysAddress::from([byte; 20]);
    let api = format!("127.0.0.1:{port}").parse().unwrap();
    let item = PeerListItem {
        mining_address: address,
        address: PeerAddress {
            api,
            gossip: api,
            ..Default::default()
        },
        is_online: true,
        ..Default::default()
    };
    let mut manager = PeerBandwidthManager::new(&address, &item, config);
    manager.partition_assignments.push(assignment);
    orch.active_sync_peers
        .write()
        .unwrap()
        .insert(address, manager);
    orch.add_peer(address);
    address
}

#[test_log::test(tokio::test)]
async fn mark_helpers_require_valid_source_state() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([2_u8; 20]);
    let offset = PartitionChunkOffset::from(0_u32);

    // Unknown offset
    assert!(orch.mark_chunk_awaiting_durability(offset).is_err());
    assert!(orch.mark_chunk_already_durable(offset).is_err());
    assert!(
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .is_err()
    );
    assert!(orch.requeue_after_local_write_failure(offset).is_err());

    // Pending is not Requested
    orch.chunk_requests.insert(
        offset,
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::Pending,
            attempt_count: 0,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );
    assert!(orch.mark_chunk_awaiting_durability(offset).is_err());
    assert!(orch.mark_chunk_already_durable(offset).is_err());
    assert!(
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .is_err()
    );
    assert!(orch.requeue_after_local_write_failure(offset).is_err());

    // Requested accepts each initial local outcome.
    insert_requested(&mut orch, offset, peer);
    orch.mark_chunk_awaiting_durability(offset).expect("buffer");
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::AwaitingDurability(..)
        ),
        "buffered write must wait for durability"
    );
    store_durable_data(&orch.storage_module, offset, 32);
    orch.reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert_eq!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Completed
    );

    insert_requested(&mut orch, offset, peer);
    orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
        .expect("block");
    assert_eq!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );

    insert_requested(&mut orch, offset, peer);
    orch.requeue_after_local_write_failure(offset)
        .expect("requeue");
    assert_eq!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    );
    // Requeue must not blame the delivering peer.
    assert!(orch.chunk_requests[&offset].excluded.is_empty());
}

#[test_log::test(tokio::test)]
async fn durability_poll_promotes_only_fsynced_offsets() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(Arc::clone(&sm), &config);
    let peer = IrysAddress::from([8_u8; 20]);
    let waiting = PartitionChunkOffset::from(1_u32);
    let other = PartitionChunkOffset::from(2_u32);

    insert_requested(&mut orch, waiting, peer);
    orch.mark_chunk_awaiting_durability(waiting).unwrap();

    // Another offset becoming durable must not promote this one.
    store_durable_data(&sm, other, 32);
    orch.reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert!(
        matches!(
            orch.chunk_requests[&waiting].request_state,
            ChunkRequestState::AwaitingDurability(..)
        ),
        "durability credit must not leak across offsets"
    );

    store_durable_data(&sm, waiting, 32);
    orch.reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert_eq!(
        orch.chunk_requests[&waiting].request_state,
        ChunkRequestState::Completed
    );

    // Polling again is a no-op: a completed request stays completed.
    orch.reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert_eq!(
        orch.chunk_requests[&waiting].request_state,
        ChunkRequestState::Completed
    );
}

#[test_log::test(tokio::test)]
async fn durability_poll_returns_a_stalled_wait_to_pending() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([8_u8; 20]);
    let waiting = PartitionChunkOffset::from(1_u32);

    insert_requested(&mut orch, waiting, peer);
    orch.mark_chunk_awaiting_durability(waiting).unwrap();

    let started = Instant::now();
    orch.reconcile_awaiting_durability(started, DURABILITY_WAIT_TIMEOUT);
    assert!(matches!(
        orch.chunk_requests[&waiting].request_state,
        ChunkRequestState::AwaitingDurability(..)
    ));

    orch.reconcile_awaiting_durability(
        started + DURABILITY_WAIT_TIMEOUT + Duration::from_secs(1),
        DURABILITY_WAIT_TIMEOUT,
    );
    assert_eq!(
        orch.chunk_requests[&waiting].request_state,
        ChunkRequestState::Pending,
        "a write that never became durable must be re-fetchable"
    );
    assert!(
        orch.chunk_requests[&waiting].excluded.is_empty(),
        "a stalled local write must not blame the delivering peer"
    );
}

/// A slow flush is not a stalled write. While the module still holds the
/// write, a timed-out wait keeps waiting instead of fetching the chunk again,
/// up to the pending limit.
#[test_log::test(tokio::test)]
async fn a_write_still_in_the_module_keeps_waiting_past_the_timeout() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm.clone(), &config);
    let peer = IrysAddress::from([8_u8; 20]);
    let waiting = PartitionChunkOffset::from(1_u32);
    let chunk_size = usize::try_from(config.consensus.chunk_size).expect("chunk size");

    insert_requested(&mut orch, waiting, peer);
    orch.mark_chunk_awaiting_durability(waiting).unwrap();
    sm.write_chunk(waiting, vec![9_u8; chunk_size], ChunkType::Data);
    assert!(
        sm.is_data_write_pending_at(waiting),
        "buffered, not flushed"
    );

    let started = Instant::now();
    orch.reconcile_awaiting_durability(
        started + DURABILITY_WAIT_TIMEOUT + Duration::from_secs(1),
        DURABILITY_WAIT_TIMEOUT,
    );
    assert!(
        matches!(
            orch.chunk_requests[&waiting].request_state,
            ChunkRequestState::AwaitingDurability(..)
        ),
        "the write is still pending: fetching again would add nothing"
    );
    assert!(!orch.ready_offsets.contains(&waiting));

    orch.reconcile_awaiting_durability(
        started + DURABILITY_PENDING_LIMIT + Duration::from_secs(1),
        DURABILITY_WAIT_TIMEOUT,
    );
    assert_eq!(
        orch.chunk_requests[&waiting].request_state,
        ChunkRequestState::Pending,
        "past the pending limit the chunk is fetched again"
    );
}

#[test_log::test(tokio::test)]
async fn awaiting_durability_is_observable_and_times_out_to_pending() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([9_u8; 20]);
    let offset = PartitionChunkOffset::from(1_u32);

    insert_requested(&mut orch, offset, peer);
    orch.mark_chunk_awaiting_durability(offset).unwrap();
    let metrics = orch.get_metrics();
    assert_eq!(metrics.awaiting_durability_requests, 1);
    assert_eq!(metrics.active_requests, 0);

    orch.reconcile_awaiting_durability(Instant::now(), Duration::ZERO);
    assert_eq!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending,
        "a stalled durability wait must not park data sync forever"
    );
    assert_eq!(orch.get_metrics().awaiting_durability_requests, 0);
}

#[test_log::test(tokio::test)]
async fn awaiting_durability_rechecks_storage_before_refetching() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(Arc::clone(&sm), &config);
    let peer = IrysAddress::from([10_u8; 20]);
    let offset = PartitionChunkOffset::from(1_u32);

    insert_requested(&mut orch, offset, peer);
    orch.mark_chunk_awaiting_durability(offset).unwrap();
    sm.write_chunk(
        offset,
        vec![0xab; config.consensus.chunk_size as usize],
        ChunkType::Data,
    );
    sm.sync_pending_chunks().unwrap();
    assert!(sm.is_data_chunk_durable_at(offset));

    orch.reconcile_awaiting_durability(Instant::now(), Duration::ZERO);
    assert_eq!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Completed,
        "durable storage must win over a stale wait state"
    );
}

#[test_log::test(tokio::test)]
async fn on_chunk_fetched_does_not_mark_stored() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([3_u8; 20]);
    let offset = PartitionChunkOffset::from(1_u32);
    insert_requested(&mut orch, offset, peer);

    orch.on_chunk_fetched(offset, peer).expect("fetched");
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Requested(..)
        ),
        "fetch success must not imply durable store (Completed)"
    );
}

#[test_log::test(tokio::test)]
async fn blocked_retained_while_entropy_dropped_when_data() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm.clone(), &config);
    let peer = IrysAddress::from([4_u8; 20]);
    let offset = PartitionChunkOffset::from(0_u32);

    insert_requested(&mut orch, offset, peer);
    orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
        .unwrap();

    // Still Entropy → retain Blocked
    orch.populate_request_queue();
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
        ),
        "Blocked must stay while offset is Entropy"
    );

    // Become Data (e.g. gossip/heal) → drop request
    let data_bytes = vec![0xab; config.consensus.chunk_size as usize];
    sm.write_chunk(offset, data_bytes, ChunkType::Data);
    sm.sync_pending_chunks().unwrap();
    assert!(matches!(sm.get_chunk_type(&offset), Some(ChunkType::Data)));

    orch.populate_request_queue();
    assert!(
        !orch.chunk_requests.contains_key(&offset),
        "Blocked must drop once offset is Data"
    );
}

#[test_log::test(tokio::test)]
async fn blocked_excluded_from_pending_budget_and_dispatch_selection() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([5_u8; 20]);

    // Fill with Blocked offsets — must not count as pending budget consumers.
    for i in 0..3_u32 {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    let metrics = orch.get_metrics();
    assert_eq!(metrics.blocked_requests, 3);
    assert_eq!(metrics.pending_requests, 0);
    assert_eq!(metrics.active_requests, 0);

    // Only Pending is eligible for dispatch.
    let pending_for_dispatch: Vec<_> = orch
        .chunk_requests
        .iter()
        .filter_map(|(&offset, req)| {
            matches!(req.request_state, ChunkRequestState::Pending).then_some(offset)
        })
        .collect();
    assert!(
        pending_for_dispatch.is_empty(),
        "Blocked offsets must not be selected for re-dispatch"
    );

    // Pending budget counts only Pending, so a fresh Pending can still be inserted
    // even when many offsets are Blocked (Vacant entries only — offset 3 is free).
    let offset3 = PartitionChunkOffset::from(3_u32);
    orch.chunk_requests.insert(
        offset3,
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::Pending,
            attempt_count: 0,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );
    let metrics = orch.get_metrics();
    assert_eq!(metrics.pending_requests, 1);
    assert_eq!(metrics.blocked_requests, 3);
}

#[test]
fn metric_label_stable() {
    assert_eq!(
        ChunkBlockReason::MissingDataRootIndex.as_metric_label(),
        "missing_data_root_index"
    );
}

#[test_log::test(tokio::test)]
async fn unblock_missing_data_root_index_requeues_only_that_reason() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([6_u8; 20]);

    let blocked = PartitionChunkOffset::from(0_u32);
    let pending = PartitionChunkOffset::from(1_u32);
    let completed = PartitionChunkOffset::from(2_u32);
    let requested = PartitionChunkOffset::from(3_u32);

    insert_requested(&mut orch, blocked, peer);
    orch.mark_chunk_blocked(blocked, ChunkBlockReason::MissingDataRootIndex)
        .unwrap();

    orch.chunk_requests.insert(
        pending,
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::Pending,
            attempt_count: 0,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );

    insert_requested(&mut orch, completed, peer);
    orch.mark_chunk_awaiting_durability(completed).unwrap();
    store_durable_data(&orch.storage_module, completed, 32);
    orch.reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);

    insert_requested(&mut orch, requested, peer);

    let n = orch.unblock_missing_data_root_index(usize::MAX);
    assert_eq!(n, 1, "only MissingDataRootIndex Blocked should unblock");
    assert_eq!(
        orch.chunk_requests[&blocked].request_state,
        ChunkRequestState::Pending
    );
    assert_eq!(
        orch.chunk_requests[&pending].request_state,
        ChunkRequestState::Pending
    );
    assert_eq!(
        orch.chunk_requests[&completed].request_state,
        ChunkRequestState::Completed
    );
    assert!(matches!(
        orch.chunk_requests[&requested].request_state,
        ChunkRequestState::Requested(..)
    ));

    // Idempotent when nothing is blocked.
    assert_eq!(orch.unblock_missing_data_root_index(usize::MAX), 0);
}

#[test_log::test(tokio::test)]
async fn unblock_missing_data_root_index_respects_cap() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([7_u8; 20]);

    for i in 0..3_u32 {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    assert_eq!(orch.unblock_missing_data_root_index(0), 0);
    assert!(orch.chunk_requests.values().all(|r| {
        matches!(
            r.request_state,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
        )
    }));

    assert_eq!(orch.unblock_missing_data_root_index(2), 2);
    let pending = orch
        .chunk_requests
        .values()
        .filter(|r| matches!(r.request_state, ChunkRequestState::Pending))
        .count();
    let still_blocked = orch
        .chunk_requests
        .values()
        .filter(|r| {
            matches!(
                r.request_state,
                ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
            )
        })
        .count();
    assert_eq!(pending, 2);
    assert_eq!(still_blocked, 1);
}

/// With Blocked offsets {5, 1, 3} and `max = 2`, the lowest two offsets
/// (1, 3) must be unblocked — not an arbitrary HashMap-order pair.
#[test_log::test(tokio::test)]
async fn unblock_missing_data_root_index_picks_lowest_offsets_first() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 8;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([7_u8; 20]);

    for i in [5_u32, 1_u32, 3_u32] {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    let n = orch.unblock_missing_data_root_index(2);
    assert_eq!(n, 2);
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(1_u32)].request_state,
        ChunkRequestState::Pending,
        "lowest offset must be unblocked"
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(3_u32)].request_state,
        ChunkRequestState::Pending,
        "second-lowest offset must be unblocked"
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(5_u32)].request_state,
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
        "highest offset must remain Blocked when capped below the full backlog"
    );
}

/// `is_ready` must gate which Blocked offsets re-enter Pending — unready
/// offsets stay Blocked even when free-slot budget remains.
#[test_log::test(tokio::test)]
async fn unblock_where_skips_offsets_that_are_not_ready() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 8;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([7_u8; 20]);

    for i in 0..4_u32 {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    // Only even offsets are "index ready". Probe budget covers the full map.
    let n = orch.unblock_missing_data_root_index_where(10, 10, |off| *off % 2 == 0);
    assert_eq!(n, 2);
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(0_u32)].request_state,
        ChunkRequestState::Pending
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(1_u32)].request_state,
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(2_u32)].request_state,
        ChunkRequestState::Pending
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(3_u32)].request_state,
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );
}

/// Cap applies only to ready offsets: with max=1 and ready={0,2}, only the
/// lowest ready offset unblocks.
#[test_log::test(tokio::test)]
async fn unblock_where_respects_cap_among_ready_offsets() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 8;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([7_u8; 20]);

    for i in [0_u32, 1, 2] {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    let n = orch.unblock_missing_data_root_index_where(1, 10, |off| *off != 1);
    assert_eq!(n, 1);
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(0_u32)].request_state,
        ChunkRequestState::Pending
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(1_u32)].request_state,
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(2_u32)].request_state,
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
        "second ready offset must wait for a later re-arm pass"
    );
}

/// Probe budget stops after `max_probes` readiness checks even when free-slot
/// budget remains — a large unready prefix cannot force a full-map walk.
#[test_log::test(tokio::test)]
async fn unblock_where_respects_max_probes() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 16;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([7_u8; 20]);

    // Blocked 0..9; only offset 5 is ready. With max=3 free slots but max_probes=3
    // we only look at 0,1,2 — all unready — so nothing unblocks (would need probe 6).
    for i in 0..10_u32 {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    let n = orch.unblock_missing_data_root_index_where(3, 3, |off| *off == 5);
    assert_eq!(n, 0, "probe budget exhausted before the ready offset");
    assert!(orch.chunk_requests.values().all(|r| {
        matches!(
            r.request_state,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
        )
    }));

    // Wider probe budget reaches offset 5.
    let n = orch.unblock_missing_data_root_index_where(3, 6, |off| *off == 5);
    assert_eq!(n, 1);
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(5_u32)].request_state,
        ChunkRequestState::Pending
    );
}

/// Rotating `rearm_probe_cursor` ensures ready higher offsets behind a large
/// unready prefix make progress across bounded probe ticks and eventually wraps
/// back to lower offsets that become ready later.
#[test_log::test(tokio::test)]
async fn unblock_where_rotates_probe_cursor_past_unready_prefix() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 16;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    let peer = IrysAddress::from([7_u8; 20]);

    // Blocked 0..10; only offset 7 is initially ready, while max_probes=3.
    for i in 0..10_u32 {
        let offset = PartitionChunkOffset::from(i);
        insert_requested(&mut orch, offset, peer);
        orch.mark_chunk_blocked(offset, ChunkBlockReason::MissingDataRootIndex)
            .unwrap();
    }

    // Tick 1 probes 0,1,2 -> none ready.
    assert_eq!(
        orch.unblock_missing_data_root_index_where(3, 3, |off| *off == 7),
        0
    );
    // Tick 2 probes 3,4,5 -> none ready.
    assert_eq!(
        orch.unblock_missing_data_root_index_where(3, 3, |off| *off == 7),
        0
    );
    // Tick 3 probes 6,7,8 -> unblocks offset 7!
    assert_eq!(
        orch.unblock_missing_data_root_index_where(3, 3, |off| *off == 7),
        1
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(7_u32)].request_state,
        ChunkRequestState::Pending
    );

    // Tick 4 wraps around from 9 -> 0 -> 1 and unblocks offset 1 once ready.
    assert_eq!(
        orch.unblock_missing_data_root_index_where(3, 3, |off| *off == 1),
        1
    );
    assert_eq!(
        orch.chunk_requests[&PartitionChunkOffset::from(1_u32)].request_state,
        ChunkRequestState::Pending
    );
}

#[test_log::test(tokio::test)]
async fn failed_offset_returns_to_fifo_tail_after_other_ready_work() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 8);
    let sm = packed_sm(&config, 8);
    let mut orch = make_orchestrator(sm, &config);
    let peer_a = add_assigned_peer(&mut orch, &config, 21, 9021);
    let _peer_b = add_assigned_peer(&mut orch, &config, 22, 9022);
    let failed = PartitionChunkOffset::from(0_u32);
    let later_a = PartitionChunkOffset::from(6_u32);
    let later_b = PartitionChunkOffset::from(7_u32);

    insert_pending(&mut orch, later_a);
    insert_pending(&mut orch, later_b);
    insert_requested(&mut orch, failed, peer_a);
    orch.on_chunk_failed(
        failed,
        peer_a,
        crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
    )
    .unwrap();

    assert_eq!(
        orch.ready_offsets.iter().copied().collect::<Vec<_>>(),
        vec![later_a, later_b, failed],
        "a failed sparse-prefix offset must yield to every offset already ready"
    );
}

#[test_log::test(tokio::test)]
async fn not_found_rotates_peer_without_global_health_penalty() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer_a = add_assigned_peer(&mut orch, &config, 31, 9031);
    let peer_b = add_assigned_peer(&mut orch, &config, 32, 9032);
    let offset = PartitionChunkOffset::from(0_u32);
    insert_requested(&mut orch, offset, peer_a);
    orch.active_sync_peers
        .write()
        .unwrap()
        .get_mut(&peer_a)
        .unwrap()
        .stats
        .record_request_started();

    orch.on_chunk_failed(
        offset,
        peer_a,
        crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
    )
    .unwrap();

    let request = &orch.chunk_requests[&offset];
    assert!(matches!(request.request_state, ChunkRequestState::Pending));
    assert!(request.excluded.contains(&peer_a));
    assert!(!request.excluded.contains(&peer_b));
    assert_eq!(
        orch.find_best_peer(|p| !request.excluded.contains(p)),
        Some(peer_b)
    );
    let peers = orch.active_sync_peers.read().unwrap();
    let peer_a_stats = &peers[&peer_a];
    assert_eq!(peer_a_stats.stats.active_requests, 0);
    assert_eq!(peer_a_stats.stats.total_failures, 0);
}

#[test_log::test(tokio::test)]
async fn transport_failure_releases_concurrency_and_penalizes_peer() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 33, 9033);
    let offset = PartitionChunkOffset::from(0_u32);
    insert_requested(&mut orch, offset, peer);
    orch.active_sync_peers
        .write()
        .unwrap()
        .get_mut(&peer)
        .unwrap()
        .stats
        .record_request_started();

    orch.on_chunk_failed(
        offset,
        peer,
        crate::chunk_fetcher::ChunkFetchFailureKind::Transport,
    )
    .unwrap();

    let peers = orch.active_sync_peers.read().unwrap();
    assert_eq!(peers[&peer].stats.active_requests, 0);
    assert_eq!(peers[&peer].stats.total_failures, 1);
}

#[test_log::test(tokio::test)]
async fn exhausting_all_peers_delays_then_rearms_offset() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer_a = add_assigned_peer(&mut orch, &config, 41, 9041);
    let peer_b = add_assigned_peer(&mut orch, &config, 42, 9042);
    let offset = PartitionChunkOffset::from(0_u32);

    insert_requested(&mut orch, offset, peer_a);
    orch.on_chunk_failed(
        offset,
        peer_a,
        crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
    )
    .unwrap();
    orch.chunk_requests.get_mut(&offset).unwrap().request_state =
        ChunkRequestState::Requested(peer_b, Instant::now());
    orch.on_chunk_failed(
        offset,
        peer_b,
        crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
    )
    .unwrap();

    let retry_at = match orch.chunk_requests[&offset].request_state {
        ChunkRequestState::Delayed { retry_at } => retry_at,
        ref state => panic!("expected first delayed retry, got {state:?}"),
    };
    assert_eq!(orch.chunk_requests[&offset].retry_round, 1);
    assert_eq!(orch.chunk_requests[&offset].excluded.len(), 2);
    orch.populate_request_queue_at(
        retry_at
            .checked_sub(Duration::from_millis(1))
            .expect("retry deadline is at least one second in the future"),
    );
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Delayed { .. }
    ));

    orch.populate_request_queue_at(retry_at);
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    ));
    assert!(orch.chunk_requests[&offset].excluded.is_empty());
    assert_eq!(orch.ready_offsets.back(), Some(&offset));
}

#[test_log::test(tokio::test)]
async fn delayed_retry_metadata_discards_soonest_deadline_within_bound() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 2);
    let sm = packed_sm(&config, 8);
    let mut orch = make_orchestrator(sm, &config);
    let now = Instant::now();

    for value in 0..3_u32 {
        let offset = PartitionChunkOffset::from(value);
        orch.chunk_requests.insert(
            offset,
            ChunkRequest {
                excluded: HashSet::new(),
                local_cache_miss: false,
                local_miss_retry_at: None,
                body_in_ingress: false,
                expected_placement: None,
                request_state: ChunkRequestState::Delayed {
                    retry_at: now + Duration::from_secs(u64::from(value) + 1),
                },
                attempt_count: 1,
                retry_round: 1,
                ready_since: now,
            },
        );
    }
    orch.trim_delayed_requests();

    assert_eq!(
        orch.chunk_requests
            .values()
            .filter(|request| matches!(request.request_state, ChunkRequestState::Delayed { .. }))
            .count(),
        2
    );
    assert!(
        !orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(0_u32)),
        "the soonest retry has the least suppression left and returns to Entropy reconciliation"
    );
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(2_u32)),
        "the longest remaining backoff must be retained"
    );
}

/// A disconnected peer's in-flight offsets go back in scan order, so their
/// neighbours meet at the queue head and share one cache lookup.
#[test_log::test(tokio::test)]
async fn a_disconnected_peers_offsets_requeue_in_scan_order() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 16);
    let sm = packed_sm(&config, 16);
    let mut orch = make_orchestrator(sm, &config);
    let gone = add_assigned_peer(&mut orch, &config, 61, 9161);
    add_assigned_peer(&mut orch, &config, 62, 9162);
    for value in [9_u32, 3, 12, 5, 7, 4] {
        insert_requested(&mut orch, PartitionChunkOffset::from(value), gone);
    }

    orch.remove_peer(gone);

    let queued: Vec<u32> = orch.ready_offsets.iter().map(|offset| offset.0).collect();
    assert_eq!(queued, vec![3, 4, 5, 7, 9, 12], "Publish scans low to high");
}

#[test_log::test(tokio::test)]
async fn dispatch_restores_pending_offset_when_selected_peer_disappears() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 52, 9052);
    let offset = PartitionChunkOffset::from(0_u32);
    insert_pending(&mut orch, offset);
    orch.ready_offsets.clear();
    orch.active_sync_peers.write().unwrap().remove(&peer);

    assert_eq!(
        orch.dispatch_chunk_request(offset, peer),
        DispatchStart::Skip
    );
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    ));
    assert_eq!(orch.ready_offsets.front(), Some(&offset));
}

#[test_log::test(tokio::test)]
async fn production_shaped_sparse_prefix_yields_to_transaction_range() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 8);
    let sm = packed_sm_for_ledger(&config, 8, DataLedger::Submit);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 61, 9061);

    for value in 0..11_u32 {
        let offset = PartitionChunkOffset::from(value);
        insert_requested(&mut orch, offset, peer);
        orch.on_chunk_failed(
            offset,
            peer,
            crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
        )
        .unwrap();
    }

    for value in 168_586..=174_797_u32 {
        insert_pending(&mut orch, PartitionChunkOffset::from(value));
    }

    let first = orch.ready_offsets.front().copied();
    let last = orch.ready_offsets.back().copied();
    assert_eq!(first, Some(PartitionChunkOffset::from(168_586_u32)));
    assert_eq!(last, Some(PartitionChunkOffset::from(174_797_u32)));
    assert_eq!(orch.ready_offsets.len(), 6_212);
    assert_eq!(orch.get_metrics().delayed_requests, 11);
}

#[test_log::test(tokio::test)]
async fn delayed_prefix_frees_discovery_budget_for_later_entropy() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 2);
    let sm = packed_sm(&config, 8);
    let mut orch = make_orchestrator_with_ledger_chunks(sm, &config, 8);
    let peer = add_assigned_peer(&mut orch, &config, 71, 9071);

    orch.populate_request_queue();
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(0_u32))
    );
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(1_u32))
    );

    for value in 0..2_u32 {
        let offset = PartitionChunkOffset::from(value);
        orch.chunk_requests.get_mut(&offset).unwrap().request_state =
            ChunkRequestState::Requested(peer, Instant::now());
        orch.on_chunk_failed(
            offset,
            peer,
            crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
        )
        .unwrap();
    }

    orch.populate_request_queue();
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(2_u32))
            && orch
                .chunk_requests
                .contains_key(&PartitionChunkOffset::from(3_u32)),
        "delayed sparse-prefix work must not consume the hot discovery budget"
    );
    assert_eq!(orch.scan_cursor, 4);
}

#[test]
fn retry_backoff_is_exponential_jittered_and_capped() {
    let offset = PartitionChunkOffset::from(17_u32);
    let delays: Vec<_> = (1..=8)
        .map(|round| ChunkOrchestrator::retry_delay(offset, round, 16))
        .collect();
    assert!(delays.windows(2).all(|pair| pair[1] >= pair[0]));
    assert!(delays[0] >= RETRY_BACKOFF_INITIAL);
    let capped = *delays.last().unwrap();
    assert!(
        capped >= RETRY_BACKOFF_MAX * 3 / 4 && capped <= RETRY_BACKOFF_MAX,
        "the backoff reaches the capped tier: {capped:?}"
    );
}

/// A full delayed set reaches the cap together. Different runs must not share
/// one deadline, or the whole set comes due in one tick. One run must share
/// its deadline, or its retries come due one offset per tick and each costs
/// a cache lookup.
#[test]
fn capped_retry_deadlines_spread_runs_and_keep_each_run_together() {
    const BUCKET: u32 = 16;
    let delay = |value: u32, round: u32| {
        ChunkOrchestrator::retry_delay(PartitionChunkOffset::from(value), round, u64::from(BUCKET))
    };
    let per_run: HashSet<_> = (0..64_u32).map(|run| delay(run * BUCKET, 8)).collect();
    assert!(
        per_run.iter().all(|delay| *delay <= RETRY_BACKOFF_MAX),
        "the cap is still the maximum delay"
    );
    assert!(
        per_run
            .iter()
            .all(|delay| *delay >= RETRY_BACKOFF_MAX * 3 / 4),
        "jitter at the cap opens below it, not near zero"
    );
    assert!(
        per_run.len() > 32,
        "capped runs must not share one deadline: {per_run:?}"
    );
    for round in 1..=8 {
        let run: HashSet<_> = (BUCKET * 5..BUCKET * 6)
            .map(|value| delay(value, round))
            .collect();
        assert_eq!(run.len(), 1, "round {round}: one run, one deadline");
    }
}

/// Due retries are queued in scan order, so adjacent offsets meet at the queue
/// head and one cache lookup can cover them.
#[rstest::rstest]
#[case::publish(DataLedger::Publish, vec![1, 2, 3, 4, 5])]
#[case::term_ledger(DataLedger::Submit, vec![5, 4, 3, 2, 1])]
#[tokio::test]
async fn due_retries_are_queued_in_scan_order(
    #[case] ledger: DataLedger,
    #[case] expected: Vec<u32>,
) {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 8);
    let sm = packed_sm_for_ledger(&config, 8, ledger);
    // No migrated chunks, so the fill promotes retries and does not scan.
    let mut orch = make_orchestrator_with_ledger_total(sm, &config, ledger, 0);
    let now = Instant::now();
    for value in [3_u32, 1, 5, 2, 4] {
        insert_due(&mut orch, PartitionChunkOffset::from(value), now);
    }

    orch.populate_request_queue_at(now);

    let queued: Vec<u32> = orch.ready_offsets.iter().map(|offset| offset.0).collect();
    assert_eq!(queued, expected);
    assert!(
        orch.chunk_requests
            .values()
            .all(|request| !request.local_cache_miss),
        "a new attempt cycle reads the cache again"
    );
}

/// A wave that comes due together takes at most half of the free hot slots.
/// The scan keeps the rest, and the leftover retries go first next tick.
#[tokio::test]
async fn a_due_retry_wave_leaves_half_the_hot_budget_to_the_scan() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 32, 8);
    let sm = packed_sm(&config, 32);
    let mut orch = make_orchestrator_with_ledger_chunks(sm, &config, 32);
    let now = Instant::now();
    for value in 0..10_u32 {
        insert_due(&mut orch, PartitionChunkOffset::from(value), now);
    }

    orch.populate_request_queue_at(now);

    let retried: Vec<u32> = (0..10_u32)
        .filter(|value| {
            matches!(
                orch.chunk_requests[&PartitionChunkOffset::from(*value)].request_state,
                ChunkRequestState::Pending
            )
        })
        .collect();
    assert_eq!(
        retried,
        vec![0, 1, 2, 3],
        "half of 8 free slots, in scan order"
    );
    assert_eq!(
        count_state(&orch, &ChunkRequestState::Pending),
        8,
        "the scan filled the other half"
    );
    assert!(
        (10..32_u32).any(|value| orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(value))),
        "the scan queued entropy past the retry wave"
    );
    assert!(matches!(
        orch.chunk_requests[&PartitionChunkOffset::from(4_u32)].request_state,
        ChunkRequestState::Delayed { .. }
    ));
}

#[test_log::test(tokio::test)]
async fn restart_recovers_from_durable_storage_and_entropy_intervals() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 2);
    let sm = packed_sm(&config, 8);
    let mut before_restart = make_orchestrator_with_ledger_chunks(Arc::clone(&sm), &config, 8);
    let peer = add_assigned_peer(&mut before_restart, &config, 81, 9081);
    before_restart.populate_request_queue();

    let complete = PartitionChunkOffset::from(0_u32);
    let unresolved = PartitionChunkOffset::from(1_u32);
    store_durable_data(&sm, complete, 32);
    before_restart
        .chunk_requests
        .get_mut(&unresolved)
        .unwrap()
        .request_state = ChunkRequestState::Requested(peer, Instant::now());
    before_restart
        .on_chunk_failed(
            unresolved,
            peer,
            crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
        )
        .unwrap();
    assert!(matches!(
        before_restart.chunk_requests[&unresolved].request_state,
        ChunkRequestState::Delayed { .. }
    ));
    drop(before_restart);

    let mut after_restart = make_orchestrator_with_ledger_chunks(sm, &config, 8);
    after_restart.populate_request_queue();
    assert!(
        !after_restart.chunk_requests.contains_key(&complete),
        "durably stored data must remain complete without scheduler metadata"
    );
    assert!(after_restart.chunk_requests.contains_key(&unresolved));
    assert!(
        after_restart
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(2_u32)),
        "restart must still discover work after the formerly delayed offset"
    );
}

/// If the prefix is already Data and the hot budget is one slot, a low-to-high
/// Entropy walk queues `frontier-1` and never discovers the write head. That
/// is the "replica is one chunk below the frontier" shape: everything except
/// the newest migrated offset is durable. Term ledgers must queue the write
/// head first.
#[test_log::test(tokio::test)]
async fn term_ledger_hot_budget_queues_the_write_head_before_the_prefix() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 1);
    let sm = packed_sm_for_ledger(&config, 8, DataLedger::Submit);
    for value in 0..6_u32 {
        store_durable_data(&sm, PartitionChunkOffset::from(value), 32);
    }
    let mut orch = make_orchestrator_with_ledger_total(sm, &config, DataLedger::Submit, 8);
    orch.populate_request_queue();

    let frontier = PartitionChunkOffset::from(7_u32);
    let just_behind = PartitionChunkOffset::from(6_u32);
    assert_eq!(
        orch.ready_offsets.front().copied(),
        Some(frontier),
        "the term-ledger write head must dispatch before the remaining prefix hole"
    );
    assert!(orch.chunk_requests.contains_key(&frontier));
    assert!(
        !orch.chunk_requests.contains_key(&just_behind),
        "a one-slot hot budget must not be spent on frontier-1 while the write head is still Entropy"
    );
}

#[test_log::test(tokio::test)]
async fn publish_hot_budget_still_walks_from_the_slot_start() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 1);
    let sm = packed_sm(&config, 8);
    let mut orch = make_orchestrator_with_ledger_chunks(sm, &config, 8);
    orch.populate_request_queue();

    assert_eq!(
        orch.ready_offsets.front().copied(),
        Some(PartitionChunkOffset::from(0_u32)),
        "Publish must keep filling from the start of the slot"
    );
    assert!(
        !orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(7_u32)),
        "Publish must not spend its only hot slot on the write head"
    );
}

/// Term-ledger gaps at low offsets are often abandoned uploads. Discovery
/// must walk down from the write head so a small hot budget is spent on
/// frontier Entropy, not on the prefix.
#[test_log::test(tokio::test)]
async fn term_ledger_scan_walks_from_the_frontier_downward() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 2);
    let sm = packed_sm_for_ledger(&config, 8, DataLedger::Submit);
    let mut orch = make_orchestrator_with_ledger_total(sm, &config, DataLedger::Submit, 8);
    orch.populate_request_queue();

    assert_eq!(
        orch.ready_offsets.front().copied(),
        Some(PartitionChunkOffset::from(7_u32))
    );
    assert_eq!(
        orch.ready_offsets.back().copied(),
        Some(PartitionChunkOffset::from(6_u32))
    );
    assert!(
        !orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(0_u32)),
        "a two-slot budget must not be spent on the abandoned-upload prefix"
    );
}

/// After the frontier has been scanned, the reverse walk wraps and still
/// probes low-offset Entropy — just not first.
#[test_log::test(tokio::test)]
async fn term_ledger_reverse_scan_visits_the_prefix_after_the_frontier() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 8, 2);
    let sm = packed_sm_for_ledger(&config, 8, DataLedger::Submit);
    let mut orch = make_orchestrator_with_ledger_total(sm, &config, DataLedger::Submit, 8);
    let peer = add_assigned_peer(&mut orch, &config, 91, 9091);

    orch.populate_request_queue();
    for value in [7_u32, 6_u32] {
        let offset = PartitionChunkOffset::from(value);
        orch.chunk_requests.get_mut(&offset).unwrap().request_state =
            ChunkRequestState::Requested(peer, Instant::now());
        orch.on_chunk_failed(
            offset,
            peer,
            crate::chunk_fetcher::ChunkFetchFailureKind::NotFound,
        )
        .unwrap();
    }

    orch.populate_request_queue();
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(5_u32))
            && orch
                .chunk_requests
                .contains_key(&PartitionChunkOffset::from(4_u32)),
        "after the frontier is delayed, reverse discovery must continue downward"
    );
    assert!(
        !orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(0_u32)),
        "the prefix must still wait until higher offsets have been scanned"
    );
}

/// Offset 0 is in the first window when the cursor is 0, so the wrapped
/// window must be empty.
#[test]
fn forward_scan_ranges_visit_offset_zero_once() {
    assert_eq!(scan_ranges(0, 7, false), [(0, 7), (1, 0)]);
    assert_eq!(scan_ranges(1, 7, false), [(1, 7), (0, 0)]);
    assert_eq!(scan_ranges(5, 7, false), [(5, 7), (0, 4)]);
}

fn interval_count(sm: &StorageModule) -> usize {
    sm.intervals().read().unwrap().iter().count()
}

/// The interval budget is also the visit budget. A range with more fragments
/// than that budget must not be read to the end, in either direction.
#[test]
fn entropy_scan_reads_only_the_budgeted_intervals() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 32, 1);
    let sm = unpacked_sm_for_ledger(&config, 32, DataLedger::Publish);
    {
        let mut intervals = sm.intervals().write().unwrap();
        for offset in 0..32 {
            let kind = if offset % 2 == 0 {
                ChunkType::Data
            } else {
                ChunkType::Uninitialized
            };
            StorageModule::cut_then_insert_interval_if_touching(
                &mut intervals,
                PartitionChunkOffset::from(offset),
                kind,
            );
        }
    }
    assert!(
        interval_count(&sm) > 2,
        "the fixture must be more fragments than the budget"
    );

    let before = sm.interval_visit_count();
    let scan = entropy_scan_runs(&sm, 0, 31, false, 2);
    let visits = sm.interval_visit_count() - before;
    assert!(scan.interval_budget_spent);
    assert_eq!(visits, 2, "a forward budget of 2 read {visits} intervals");

    let before = sm.interval_visit_count();
    let scan = entropy_scan_runs(&sm, 0, 31, true, 2);
    let visits = sm.interval_visit_count() - before;
    assert!(scan.interval_budget_spent);
    assert_eq!(visits, 2, "a reverse budget of 2 read {visits} intervals");
}

/// Non-entropy fragments must spend the scan budget. A Publish slot whose
/// only Entropy sits past more fragments than `max_pending * 4` must not
/// queue that Entropy on the first tick, and the cursor must move so the
/// next tick continues.
#[test_log::test(tokio::test)]
async fn publish_entropy_scan_bounds_non_entropy_fragments() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 24, 1);
    let sm = unpacked_sm_for_ledger(&config, 24, DataLedger::Publish);
    for offset in (0..23).step_by(2) {
        write_synced_chunk(&sm, offset, 32, ChunkType::Data);
    }
    write_synced_chunk(&sm, 23, 32, ChunkType::Entropy);
    assert!(
        interval_count(&sm) > 4,
        "the fixture must be more fragments than the interval budget"
    );
    let mut orch = make_orchestrator_with_ledger_chunks(Arc::clone(&sm), &config, 24);
    let entropy = PartitionChunkOffset::from(23_u32);

    orch.populate_request_queue();
    assert!(
        !orch.chunk_requests.contains_key(&entropy),
        "the first tick must not walk every non-entropy fragment to the entropy tail"
    );
    assert_eq!(
        orch.scan_cursor, 4,
        "the first tick spends an interval budget of 4"
    );

    let mut ticks = 0_u32;
    while !orch.chunk_requests.contains_key(&entropy) {
        let before = orch.scan_cursor;
        orch.populate_request_queue();
        ticks += 1;
        assert!(
            ticks < 30,
            "the scan did not reach offset 23; cursor stayed near {before}"
        );
        if !orch.chunk_requests.contains_key(&entropy) {
            assert_ne!(
                orch.scan_cursor, before,
                "a tick that finds no entropy must still advance the cursor"
            );
        }
    }
}

/// One Uninitialized span is one visit. Entropy after it, still inside the
/// interval budget, is queued on the same tick.
#[test_log::test(tokio::test)]
async fn publish_entropy_scan_crosses_one_uninitialized_span() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 24, 1);
    let sm = unpacked_sm_for_ledger(&config, 24, DataLedger::Publish);
    write_synced_chunk(&sm, 23, 32, ChunkType::Entropy);
    assert!(
        interval_count(&sm) <= 4,
        "a fresh reset plus one entropy tail must stay inside the interval budget, got {}",
        interval_count(&sm)
    );
    let mut orch = make_orchestrator_with_ledger_chunks(sm, &config, 24);
    orch.populate_request_queue();
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(23_u32)),
        "one uninitialized span must not hide later entropy in the same tick"
    );
}

/// A chunk-budget clip inside one Entropy interval resumes at the next
/// offset. The request budget and the probe budget both outlast the clip, so
/// the scan reads `interval_budget_spent` instead of stopping on a slot.
#[test_log::test(tokio::test)]
async fn publish_entropy_scan_keeps_the_cursor_inside_a_clipped_entropy_run() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 24, 1);
    let sm = packed_sm(&config, 24);
    let entropy = sm.get_intervals(ChunkType::Entropy);
    assert_eq!(entropy.len(), 1, "a packed module is one entropy interval");
    let far_end = entropy[0].end().0;
    assert!(
        far_end > 4,
        "the interval must be wider than the clip, got {far_end}"
    );
    let scan = entropy_scan_runs(&sm, 0, far_end, false, 4);
    assert_eq!(scan.runs, vec![(0, 3)]);
    assert_eq!(scan.visited_edge, Some(far_end));
    assert!(
        !scan.interval_budget_spent,
        "a chunk clip must leave the interval flag clear"
    );

    let mut orch = make_orchestrator_with_ledger_chunks(sm, &config, 24);
    let mut probes = 0_usize;
    let mut requests_to_add = 100_usize;
    let mut found_entropy = false;
    let stop = orch.consume_entropy_scan(
        &[],
        0,
        far_end,
        false,
        4,
        far_end,
        Instant::now(),
        &mut probes,
        100,
        &mut requests_to_add,
        &mut found_entropy,
    );
    assert!(
        !stop,
        "the clip must not stop the tick before the flag is read"
    );
    assert_eq!(
        orch.scan_cursor, 4,
        "the cursor stays on the next offset inside the entropy run"
    );
    for offset in 0..4 {
        assert!(
            orch.chunk_requests
                .contains_key(&PartitionChunkOffset::from(offset)),
            "offset {offset} is inside the clip"
        );
    }
    assert!(
        !orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(4_u32)),
        "the offset past the clip waits"
    );
}

/// Term ledgers walk high to low. Data fragments at the write head must
/// spend the interval budget, so Entropy at offset 0 is not queued on the
/// first tick. The cursor moves down from the top.
#[test_log::test(tokio::test)]
async fn term_ledger_entropy_scan_bounds_high_fragments() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 24, 1);
    let sm = unpacked_sm_for_ledger(&config, 24, DataLedger::Submit);
    write_synced_chunk(&sm, 0, 32, ChunkType::Entropy);
    for offset in [16_u32, 18, 20, 22] {
        write_synced_chunk(&sm, offset, 32, ChunkType::Data);
    }
    assert_ne!(
        sm.get_chunk_type(&PartitionChunkOffset::from(23_u32)),
        Some(ChunkType::Entropy),
        "the write head must not be the special-cased entropy offset"
    );
    assert!(
        interval_count(&sm) > 4,
        "the high end must be more fragments than the interval budget"
    );
    let mut orch =
        make_orchestrator_with_ledger_total(Arc::clone(&sm), &config, DataLedger::Submit, 24);
    let entropy = PartitionChunkOffset::from(0_u32);

    orch.populate_request_queue();
    assert!(
        !orch.chunk_requests.contains_key(&entropy),
        "the first reverse tick must not walk every high fragment down to offset 0"
    );
    assert_eq!(
        orch.scan_cursor, 19,
        "the first reverse tick spends an interval budget of 4"
    );

    let mut ticks = 0_u32;
    while !orch.chunk_requests.contains_key(&entropy) {
        let before = orch.scan_cursor;
        orch.populate_request_queue();
        ticks += 1;
        assert!(
            ticks < 30,
            "the reverse scan did not reach offset 0; cursor stayed near {before}"
        );
        if !orch.chunk_requests.contains_key(&entropy) {
            assert_ne!(
                orch.scan_cursor, before,
                "a tick that finds no entropy must still advance the cursor"
            );
        }
    }
}

fn signed_tx_with_fill(config: &Config, num_chunks: u64, fill: u8) -> (DataTransaction, Vec<u8>) {
    let chunk_size = usize::try_from(config.consensus.chunk_size).expect("chunk size");
    let data = vec![fill; chunk_size * usize::try_from(num_chunks).expect("chunk count")];
    let signer = IrysSigner::random_signer(&config.consensus);
    let tx = signer
        .create_transaction(data.clone(), H256::zero())
        .expect("transaction");
    let tx = signer.sign_transaction(tx).expect("signed transaction");
    (tx, data)
}

fn signed_tx(config: &Config, num_chunks: u64) -> (DataTransaction, Vec<u8>) {
    signed_tx_with_fill(config, num_chunks, 7_u8)
}

fn index_tx_at(
    sm: &StorageModule,
    tx: &DataTransaction,
    start_inclusive: u64,
    last_inclusive: u64,
) {
    // The header default names Publish. The path leaf must name the module ledger.
    let ledger =
        DataLedger::try_from(sm.partition_assignment().unwrap().ledger_id.unwrap()).unwrap();
    let mut header = tx.header.clone();
    header.ledger_id = u32::from(ledger);
    let (_root, proofs) = DataTransactionLedger::merklize_tx_root(
        header.ledger_id,
        std::slice::from_ref(&header),
        sm.config.consensus.chunk_size,
    )
    .unwrap();
    sm.index_transaction_data(
        &header,
        &proofs[0].proof,
        LedgerChunkRange(ledger_chunk_offset_ii!(start_inclusive, last_inclusive)),
        0,
        ledger,
    )
    .expect("index tx");
}

/// Index the tx onto slot 0.
fn index_tx(sm: &StorageModule, tx: &DataTransaction, last_inclusive: u64) {
    index_tx_at(sm, tx, 0, last_inclusive);
}

/// Index the tx onto slot 0 so data sync owns the hole.
fn index_and_settle(sm: &StorageModule, tx: &DataTransaction, last_inclusive: u64) {
    index_tx(sm, tx, last_inclusive);
}

fn cache_bodies_at(db: &DatabaseProvider, tx: &DataTransaction, offsets: &[usize]) {
    db.update_cache_eyre(|wtx| {
        cache_data_root(
            wtx,
            &tx.header,
            None,
            &irys_types::data_tree::Geometry::TESTING,
        )?;
        let chunks = tx.data_chunks()?;
        for &i in offsets {
            cache_chunk(wtx, &chunks[i], &irys_types::data_tree::Geometry::TESTING)?;
        }
        Ok(())
    })
    .expect("cache bodies");
}

fn strip_cached_body(db: &DatabaseProvider, tx: &DataTransaction) {
    use irys_database::db_cache::CachedChunk;
    use irys_database::tables::CachedChunks;

    let chunk_key = irys_types::data_tree::chunk_key(
        tx.header
            .data_commitment(&irys_types::data_tree::Geometry::TESTING),
        TxChunkOffset::from(0),
    );
    db.update_cache_eyre(|wtx| {
        let existing = wtx
            .get::<CachedChunks>(chunk_key)?
            .expect("cached chunk row");
        wtx.put::<CachedChunks>(
            chunk_key,
            CachedChunk {
                chunk: None,
                ..existing
            },
        )?;
        Ok(())
    })
    .expect("strip cached body");
}

async fn wait_for_ledger_requests(fetcher: &MockChunkFetcher, n: usize) {
    for _ in 0..100 {
        if fetcher.request_log.read().unwrap().len() >= n {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("timed out waiting for {n} peer chunk requests");
}

async fn wait_for_commitment_requests(fetcher: &MockChunkFetcher, n: usize) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let notified = fetcher.commitment_request_notify.notified();
        if fetcher.commitment_request_log.read().unwrap().len() >= n {
            return;
        }
        tokio::time::timeout_at(deadline, notified)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {n} commitment-addressed requests"));
    }
}

#[test_log::test(tokio::test)]
async fn local_cache_hit_writes_without_a_peer_request() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 1);
    index_and_settle(&sm, &tx, 0);
    cache_bodies_at(&db, &tx, &[0]);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    add_assigned_peer(&mut orch, &config, 11, 9111);
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    let before = metrics::test_fetch_by_source_count("local_cache", "success");
    assert!(orch.dispatch_next());
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(
        fetcher.request_log.read().unwrap().is_empty(),
        "a cached body must not ask a peer"
    );
    assert!(fetcher.commitment_request_log.read().unwrap().is_empty());
    assert!(sm.is_data_write_pending_at(offset));
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::AwaitingDurability(_)
    ));
    assert!(!orch.chunk_requests[&offset].local_cache_miss);
    assert!(metrics::test_fetch_by_source_count("local_cache", "success") > before);
}

#[test_log::test(tokio::test)]
async fn local_cache_hit_writes_when_no_peer_is_connected() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 1);
    index_and_settle(&sm, &tx, 0);
    cache_bodies_at(&db, &tx, &[0]);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    assert!(orch.dispatch_next());
    assert!(fetcher.request_log.read().unwrap().is_empty());
    assert!(sm.is_data_write_pending_at(offset));
    sm.force_sync_pending_chunks().expect("sweep and flush");
    assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Data));
    assert!(
        sm.is_data_chunk_durable_at(offset),
        "a body only in the chunk cache reaches durable storage with no peer"
    );
}

#[test_log::test(tokio::test)]
async fn local_cache_contiguous_run_writes_hits_around_a_hole() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 3);
    index_and_settle(&sm, &tx, 2);
    cache_bodies_at(&db, &tx, &[0, 2]);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    add_assigned_peer(&mut orch, &config, 12, 9112);
    for value in 0..3_u32 {
        insert_pending(&mut orch, PartitionChunkOffset::from(value));
    }

    let before = metrics::test_fetch_by_source_count("local_cache", "success");
    assert!(orch.dispatch_next());
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(fetcher.request_log.read().unwrap().is_empty());
    assert!(sm.is_data_write_pending_at(PartitionChunkOffset::from(0)));
    assert!(!sm.is_data_write_pending_at(PartitionChunkOffset::from(1)));
    assert!(sm.is_data_write_pending_at(PartitionChunkOffset::from(2)));
    assert!(orch.chunk_requests[&PartitionChunkOffset::from(1)].local_cache_miss);
    assert_eq!(
        orch.ready_offsets.front(),
        Some(&PartitionChunkOffset::from(1))
    );
    assert!(metrics::test_fetch_by_source_count("local_cache", "success") >= before + 2);
}

/// Term ledgers queue offsets high to low. The run must still form, and each
/// offset must get its own placement: a body written at a mirrored offset
/// would fail its proof, or land on the wrong chunk.
#[test_log::test(tokio::test)]
async fn local_cache_descending_run_is_one_lookup() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 3);
    index_and_settle(&sm, &tx, 2);
    cache_bodies_at(&db, &tx, &[1, 2]);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    add_assigned_peer(&mut orch, &config, 13, 9113);
    for value in [2_u32, 1, 0] {
        insert_pending(&mut orch, PartitionChunkOffset::from(value));
    }

    assert!(orch.dispatch_next());
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert_eq!(orch.cache_lookups_this_tick, 1);
    assert!(fetcher.request_log.read().unwrap().is_empty());
    assert!(sm.is_data_write_pending_at(PartitionChunkOffset::from(2)));
    assert!(sm.is_data_write_pending_at(PartitionChunkOffset::from(1)));
    assert!(!sm.is_data_write_pending_at(PartitionChunkOffset::from(0)));
    assert!(orch.chunk_requests[&PartitionChunkOffset::from(0)].local_cache_miss);
    assert_eq!(
        orch.ready_offsets.front(),
        Some(&PartitionChunkOffset::from(0))
    );
}

/// The term-ledger tick itself: the write head goes to the front and the
/// scan queues the rest high to low. One lookup covers all of it.
#[test_log::test(tokio::test)]
async fn term_ledger_tick_writes_the_frontier_run_in_one_lookup() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm_for_ledger(&config, 4, DataLedger::Submit);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 4);
    index_and_settle(&sm, &tx, 3);
    cache_bodies_at(&db, &tx, &[0, 1, 2, 3]);
    let mut orch =
        make_orchestrator_with_ledger_total_and_db(sm.clone(), &config, DataLedger::Submit, 4, db);
    add_assigned_peer(&mut orch, &config, 14, 9114);

    orch.populate_request_queue_at(Instant::now());
    let queued: Vec<u32> = orch.ready_offsets.iter().map(|offset| offset.0).collect();
    assert_eq!(queued, vec![3, 2, 1, 0]);

    assert!(orch.dispatch_next());
    assert_eq!(orch.cache_lookups_this_tick, 1);
    for value in 0..4_u32 {
        assert!(
            sm.is_data_write_pending_at(PartitionChunkOffset::from(value)),
            "offset {value}"
        );
    }
}

/// A descending run that crosses a submodule boundary. The span joins two
/// index groups before the reversal; each offset must keep its own placement.
#[test_log::test(tokio::test)]
async fn local_cache_descending_run_crosses_a_submodule_boundary() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let info = StorageModuleInfo {
        id: 0,
        partition_assignment: Some(PartitionAssignment {
            ledger_id: Some(DataLedger::Publish.into()),
            slot_index: Some(0),
            miner_address: IrysAddress::from([1_u8; 20]),
            partition_hash: H256::random(),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        }),
        submodules: vec![
            (partition_chunk_offset_ie!(0, 2), "chunks_low".into()),
            (partition_chunk_offset_ie!(2, 4), "chunks_high".into()),
        ],
    };
    let sm = Arc::new(StorageModule::new(&info, &config).expect("storage module"));
    sm.pack_with_zeros();
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 4);
    index_and_settle(&sm, &tx, 3);
    cache_bodies_at(&db, &tx, &[1, 2, 3]);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    add_assigned_peer(&mut orch, &config, 15, 9115);
    for value in [3_u32, 2, 1, 0] {
        insert_pending(&mut orch, PartitionChunkOffset::from(value));
    }

    assert!(orch.dispatch_next());
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert_eq!(orch.cache_lookups_this_tick, 1);
    assert!(fetcher.request_log.read().unwrap().is_empty());
    for value in 1..4_u32 {
        assert!(
            sm.is_data_write_pending_at(PartitionChunkOffset::from(value)),
            "offset {value}"
        );
    }
    assert!(!sm.is_data_write_pending_at(PartitionChunkOffset::from(0)));
    assert!(orch.chunk_requests[&PartitionChunkOffset::from(0)].local_cache_miss);
}

#[test_log::test(tokio::test)]
async fn local_cache_miss_sticks_for_one_peer_cycle_then_retries_the_cache() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 1);
    index_and_settle(&sm, &tx, 0);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db.clone());
    add_assigned_peer(&mut orch, &config, 13, 9113);
    add_assigned_peer(&mut orch, &config, 14, 9114);
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    let before = metrics::test_fetch_by_source_count("local_cache", "not_found");
    assert!(orch.dispatch_next());
    wait_for_ledger_requests(&fetcher, 1).await;
    assert!(orch.chunk_requests[&offset].local_cache_miss);
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Requested(_, _)
    ));
    assert!(metrics::test_fetch_by_source_count("local_cache", "not_found") > before);
    assert!(!sm.is_data_write_pending_at(offset));

    let requested = match orch.chunk_requests[&offset].request_state {
        ChunkRequestState::Requested(addr, _) => addr,
        ref other => panic!("expected Requested, got {other:?}"),
    };
    orch.on_chunk_failed(offset, requested, ChunkFetchFailureKind::NotFound)
        .expect("peer failure");
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    ));

    cache_bodies_at(&db, &tx, &[0]);
    assert!(orch.dispatch_next());
    wait_for_ledger_requests(&fetcher, 2).await;
    assert!(
        !sm.is_data_write_pending_at(offset),
        "a memoized miss must not read the cache again"
    );
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Requested(_, _)
    ));
    assert!(orch.chunk_requests[&offset].local_cache_miss);

    let requested = match orch.chunk_requests[&offset].request_state {
        ChunkRequestState::Requested(addr, _) => addr,
        ref other => panic!("expected Requested, got {other:?}"),
    };
    orch.on_chunk_failed(offset, requested, ChunkFetchFailureKind::NotFound)
        .expect("second peer failure");
    let retry_at = match orch.chunk_requests[&offset].request_state {
        ChunkRequestState::Delayed { retry_at } => retry_at,
        ref other => panic!("expected Delayed, got {other:?}"),
    };
    assert!(
        orch.chunk_requests[&offset].local_cache_miss,
        "the backoff itself keeps the memo"
    );

    orch.populate_request_queue_at(retry_at);
    assert!(!orch.chunk_requests[&offset].local_cache_miss);
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    ));
    assert!(orch.dispatch_next());
    assert!(
        sm.is_data_write_pending_at(offset),
        "a body cached during the backoff is written on the next cycle"
    );
    sm.force_sync_pending_chunks().expect("sweep and flush");
    assert!(
        sm.is_data_chunk_durable_at(offset),
        "a memoised miss delays, but does not prevent, the durable write"
    );
}

/// HTTP ingest left a body only in the chunk cache. A restart drops the
/// orchestrator, including its memoised cache miss. A fresh orchestrator
/// over the same module and database fills the hole from the cache.
#[test_log::test(tokio::test)]
async fn restarted_orchestrator_writes_a_cached_body_to_durable_storage() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 1);
    index_and_settle(&sm, &tx, 0);
    let offset = PartitionChunkOffset::from(0);

    let (mut before_restart, fetcher) =
        make_orchestrator_with_db(Arc::clone(&sm), &config, db.clone());
    add_assigned_peer(&mut before_restart, &config, 15, 9115);
    insert_pending(&mut before_restart, offset);
    assert!(before_restart.dispatch_next());
    wait_for_ledger_requests(&fetcher, 1).await;
    assert!(before_restart.chunk_requests[&offset].local_cache_miss);
    drop(before_restart);

    cache_bodies_at(&db, &tx, &[0]);

    let mut after_restart = make_orchestrator_with_ledger_total_and_db(
        Arc::clone(&sm),
        &config,
        DataLedger::Publish,
        1,
        db,
    );
    after_restart.populate_request_queue();
    assert!(after_restart.chunk_requests.contains_key(&offset));
    assert!(!after_restart.chunk_requests[&offset].local_cache_miss);
    assert!(after_restart.dispatch_next());
    assert!(sm.is_data_write_pending_at(offset));

    sm.force_sync_pending_chunks().expect("sweep and flush");
    assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Data));
    assert!(sm.is_data_chunk_durable_at(offset));
}

#[test_log::test(tokio::test)]
async fn local_cache_index_only_row_is_a_miss() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 1);
    index_and_settle(&sm, &tx, 0);
    cache_bodies_at(&db, &tx, &[0]);
    strip_cached_body(&db, &tx);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    add_assigned_peer(&mut orch, &config, 15, 9115);
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    let before = metrics::test_fetch_by_source_count("local_cache", "not_found");
    assert!(orch.dispatch_next());
    wait_for_ledger_requests(&fetcher, 1).await;
    assert!(orch.chunk_requests[&offset].local_cache_miss);
    assert!(!sm.is_data_write_pending_at(offset));
    assert!(metrics::test_fetch_by_source_count("local_cache", "not_found") > before);
}

fn make_real_entropy_submit_sm(config: &Config, num_chunks: u32) -> Arc<StorageModule> {
    let partition_hash = H256::random();
    let submit_sm = Arc::new(
        StorageModule::new(
            &StorageModuleInfo {
                id: 1,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: config.node_config.miner_address(),
                    partition_hash,
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(
                    partition_chunk_offset_ie!(0, num_chunks),
                    "submit_chunks".into(),
                )],
            },
            config,
        )
        .expect("submit storage module"),
    );
    // Pack Submit with real entropy so `read_durable_bodies` unpacks to the original bytes.
    let chunk_size = usize::try_from(config.consensus.chunk_size).expect("chunk size");
    for offset in 0..num_chunks {
        let mut entropy = Vec::with_capacity(chunk_size);
        irys_packing::capacity_single::compute_entropy_chunk(
            config.node_config.miner_address(),
            u64::from(offset),
            partition_hash.0,
            config.consensus.entropy_packing_iterations,
            chunk_size,
            &mut entropy,
            config.consensus.chain_id,
        );
        assert!(submit_sm.write_chunk(
            PartitionChunkOffset::from(offset),
            entropy,
            ChunkType::Entropy
        ));
    }
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit entropy");
    submit_sm
}

async fn recv_local_submit_read(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<irys_types::Traced<DataSyncServiceMessage>>,
) -> (usize, H256, Option<usize>, Vec<LocalSubmitReadResult>) {
    loop {
        let (msg, _span) = rx
            .recv()
            .await
            .expect("expected LocalSubmitReadCompleted message")
            .into_inner();
        if let DataSyncServiceMessage::LocalSubmitReadCompleted {
            storage_module_id,
            expected_partition_hash,
            expected_slot_index,
            results,
        } = msg
        {
            return (
                storage_module_id,
                expected_partition_hash,
                expected_slot_index,
                results,
            );
        }
    }
}

/// When a Publish module misses the main-DB chunk cache, it offloads durable
/// Submit-replica reads to the blocking pool and applies the result via the
/// DataSync mailbox without asking a peer.
#[test_log::test(tokio::test)]
async fn publish_local_cache_miss_falls_back_to_local_submit_replica() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let publish_sm = packed_sm_for_ledger(&config, 4, DataLedger::Publish);
    let submit_sm = make_real_entropy_submit_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 2);
    index_tx(&submit_sm, &tx, 1);
    index_tx(&publish_sm, &tx, 1);

    // Store the tx chunks durably on Submit only (main-DB chunk cache is empty).
    for chunk in tx.data_chunks().expect("chunks") {
        submit_sm.deposit_data_chunk(&chunk).expect("deposit");
    }
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit chunks");

    let (mut orch, fetcher, mut data_sync_rx) =
        make_orchestrator_with_db_and_rx(publish_sm.clone(), &config, db);
    orch.storage_modules = Arc::new(RwLock::new(vec![publish_sm.clone(), submit_sm]));
    add_assigned_peer(&mut orch, &config, 19, 9119);
    for value in 0..2_u32 {
        insert_pending(&mut orch, PartitionChunkOffset::from(value));
    }

    assert!(orch.dispatch_next());
    for value in 0..2_u32 {
        let offset = PartitionChunkOffset::from(value);
        assert!(matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::LocalSubmitRead(_)
        ));
    }

    let (sm_id, partition_hash, slot_index, results) =
        recv_local_submit_read(&mut data_sync_rx).await;
    assert_eq!(sm_id, publish_sm.id);
    orch.on_local_submit_read_completed(partition_hash, slot_index, results);

    assert!(
        fetcher.request_log.read().unwrap().is_empty(),
        "local Submit replica must satisfy Publish misses without peer requests"
    );
    for value in 0..2_u32 {
        let offset = PartitionChunkOffset::from(value);
        assert!(publish_sm.is_data_write_pending_at(offset));
        assert!(matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::AwaitingDurability(_)
        ));
    }
}

/// On a peerless node with a tight hot-request budget (`max_pending_chunk_requests = 1`),
/// an unresolved Publish lookup that misses a Submit write still awaiting
/// durability moves out of the hot budget into `Delayed` while cooling down so
/// later locally available chunks are automatically discovered and written,
/// and retries once Submit durability and the retry deadline elapse.
#[test_log::test(tokio::test)]
async fn peerless_local_miss_frees_hot_slots_and_retries_after_submit_durability() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 4, 1);
    let publish_sm = packed_sm_for_ledger(&config, 4, DataLedger::Publish);
    let submit_sm = make_real_entropy_submit_sm(&config, 4);
    let db = open_test_db(&config);

    let (tx0, _) = signed_tx_with_fill(&config, 1, 0x11);
    let (tx1, _) = signed_tx_with_fill(&config, 1, 0x22);
    index_tx_at(&submit_sm, &tx0, 0, 0);
    index_tx_at(&publish_sm, &tx0, 0, 0);
    index_tx_at(&publish_sm, &tx1, 1, 1);

    // Offset 0 is deposited to Submit but NOT yet fsynced; offset 1 is already in local cache.
    for chunk in tx0.data_chunks().expect("tx0 chunks") {
        submit_sm.deposit_data_chunk(&chunk).expect("deposit tx0");
    }
    cache_bodies_at(&db, &tx1, &[0]);

    let mut genesis = irys_testing_utils::new_mock_signed_header();
    genesis.data_ledgers[DataLedger::Publish].total_chunks = 2;
    irys_testing_utils::IrysBlockHeaderTestExt::test_sign(&mut genesis);
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, mut receivers) = build_test_service_senders();
    let fetcher = Arc::new(MockChunkFetcher::new(DataLedger::Publish as usize));
    let mut orch = ChunkOrchestrator::new(
        publish_sm.clone(),
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        fetcher,
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
    );
    orch.storage_modules = Arc::new(RwLock::new(vec![publish_sm.clone(), submit_sm.clone()]));
    let offset0 = PartitionChunkOffset::from(0);
    let offset1 = PartitionChunkOffset::from(1);

    // Tick 1: automatic discovery fills the single hot slot with offset 0.
    let now = Instant::now();
    orch.populate_request_queue_at(now);
    assert_eq!(tracked_in(&orch, 0..=1), vec![0]);
    assert_eq!(orch.free_hot_slots(), 0);

    assert!(orch.dispatch_next());
    let (_, partition_hash, slot_index, results) =
        recv_local_submit_read(&mut receivers.data_sync).await;
    orch.on_local_submit_read_completed(partition_hash, slot_index, results);

    let retry_at = match orch.chunk_requests[&offset0].request_state {
        ChunkRequestState::Delayed { retry_at } => retry_at,
        ref other => {
            panic!(
                "peerless local miss must move to Delayed to release its hot slot, got {other:?}"
            )
        }
    };
    assert_eq!(orch.free_hot_slots(), 1);
    assert!(!publish_sm.is_data_write_pending_at(offset0));

    // Repeated `IndexesMigrated` notifications must NOT bypass offset 0's
    // local-miss cooldown or consume the last free hot slot.
    orch.on_indexes_migrated();
    orch.on_indexes_migrated();
    assert!(
        matches!(
            orch.chunk_requests[&offset0].request_state,
            ChunkRequestState::Delayed { .. }
        ),
        "repeated IndexesMigrated must not reactivate a cooling peerless miss"
    );
    assert_eq!(orch.free_hot_slots(), 1);

    // Tick 2 (still before offset 0's cooldown expires): automatic discovery
    // must discover and serve offset 1 without manual insertion.
    orch.populate_request_queue_at(now);
    assert!(
        orch.chunk_requests.contains_key(&offset1),
        "later local chunk must be discovered automatically while peerless miss cools"
    );
    assert!(orch.dispatch_next());
    assert!(
        publish_sm.is_data_write_pending_at(offset1),
        "later local cache work must not be starved behind a cooling peerless miss"
    );
    publish_sm
        .force_sync_pending_chunks()
        .expect("sync publish offset1");

    // Flush Submit so offset 0 becomes durable, advance past the recorded
    // `retry_at` deadline, and retry.
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit tx0");
    let after_cooldown = retry_at + Duration::from_millis(1);
    orch.populate_request_queue_at(after_cooldown);
    assert!(matches!(
        orch.chunk_requests[&offset0].request_state,
        ChunkRequestState::Pending
    ));
    assert!(!orch.chunk_requests[&offset0].local_cache_miss);

    assert!(orch.dispatch_next());
    let (_, partition_hash, slot_index, results) =
        recv_local_submit_read(&mut receivers.data_sync).await;
    orch.on_local_submit_read_completed(partition_hash, slot_index, results);

    assert!(
        publish_sm.is_data_write_pending_at(offset0),
        "peerless local miss must retry and succeed once Submit chunk becomes durable"
    );
    assert!(matches!(
        orch.chunk_requests[&offset0].request_state,
        ChunkRequestState::AwaitingDurability(_)
    ));
}

/// When `block_tree` advances past migration depth before `storage_module_service`
/// finishes writing the Publish index, a peerless node sees `placements[index] == None`.
/// It must park the offset in `Blocked(MissingDataRootIndex)` (not `Delayed` with a
/// 2s body-miss cooldown) so `on_indexes_migrated` wakes and serves it from the local
/// cache immediately on the same tick even under a 1-slot hot budget.
#[test_log::test(tokio::test)]
async fn unindexed_peerless_offset_blocks_and_wakes_immediately_on_indexes_migrated() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 4, 1);
    let publish_sm = packed_sm_for_ledger(&config, 4, DataLedger::Publish);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx_with_fill(&config, 1, 0x77);
    cache_bodies_at(&db, &tx, &[0]);

    let mut orch = make_orchestrator_with_ledger_total_and_db(
        publish_sm.clone(),
        &config,
        DataLedger::Publish,
        1,
        db,
    );
    let offset0 = PartitionChunkOffset::from(0);

    // Tick 1: before Publish index is written (`placements[0] == None`).
    orch.populate_request_queue_at(Instant::now());
    assert!(orch.dispatch_next());
    assert!(
        matches!(
            orch.chunk_requests[&offset0].request_state,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
        ),
        "unindexed peerless offset must move to Blocked(MissingDataRootIndex), got {:?}",
        orch.chunk_requests[&offset0].request_state
    );
    assert!(!orch.chunk_requests[&offset0].local_cache_miss);
    assert!(orch.chunk_requests[&offset0].local_miss_retry_at.is_none());
    assert_eq!(orch.free_hot_slots(), 1);

    // Migration writes the index and notifies `on_indexes_migrated` immediately
    // (well within LOCAL_MISS_RETRY_DELAY).
    index_tx_at(&publish_sm, &tx, 0, 0);
    orch.on_indexes_migrated();
    assert!(
        matches!(
            orch.chunk_requests[&offset0].request_state,
            ChunkRequestState::Pending
        ),
        "on_indexes_migrated must wake ready Blocked(MissingDataRootIndex) immediately"
    );

    // Same tick serves the body straight from the local cache without waiting 2s.
    assert!(orch.dispatch_next());
    assert!(publish_sm.is_data_write_pending_at(offset0));
    assert!(matches!(
        orch.chunk_requests[&offset0].request_state,
        ChunkRequestState::AwaitingDurability(_)
    ));
}

/// With a 1-slot hot budget and mixed-readiness `Blocked(MissingDataRootIndex)`
/// entries (unready offset 0 followed by newly indexed offset 1),
/// `on_indexes_migrated` must probe past the unready prefix and wake offset 1.
#[test_log::test(tokio::test)]
async fn on_indexes_migrated_probes_past_unready_blocked_prefix_with_one_free_slot() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 4, 1);
    let publish_sm = packed_sm_for_ledger(&config, 4, DataLedger::Publish);
    let db = open_test_db(&config);
    let (tx1, _) = signed_tx_with_fill(&config, 1, 0x88);
    cache_bodies_at(&db, &tx1, &[0]);

    let mut orch = make_orchestrator_with_ledger_total_and_db(
        publish_sm.clone(),
        &config,
        DataLedger::Publish,
        2,
        db,
    );
    let offset0 = PartitionChunkOffset::from(0);
    let offset1 = PartitionChunkOffset::from(1);
    for offset in [offset0, offset1] {
        orch.chunk_requests.insert(
            offset,
            ChunkRequest {
                excluded: HashSet::new(),
                request_state: ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
                attempt_count: 0,
                retry_round: 0,
                ready_since: Instant::now(),
                local_cache_miss: false,
                local_miss_retry_at: None,
                body_in_ingress: false,
                expected_placement: None,
            },
        );
    }
    assert_eq!(orch.free_hot_slots(), 1);

    // Only offset 1 becomes indexed; offset 0 remains unindexed.
    index_tx_at(&publish_sm, &tx1, 1, 1);
    orch.on_indexes_migrated();

    assert!(
        matches!(
            orch.chunk_requests[&offset0].request_state,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
        ),
        "unready offset 0 must stay Blocked"
    );
    assert!(
        matches!(
            orch.chunk_requests[&offset1].request_state,
            ChunkRequestState::Pending
        ),
        "ready offset 1 must wake even when unready offset 0 sits ahead of it with 1 free slot"
    );
    assert!(orch.dispatch_next());
    assert!(publish_sm.is_data_write_pending_at(offset1));
}

/// Negative peer `Coverage::Unclaimed` hints suppress network peer fetching,
/// but bounded local-source discovery still finds and writes bodies present
/// in the main-DB chunk cache or a durable local Submit replica.
#[test_log::test(tokio::test)]
async fn unclaimed_peer_coverage_still_discovers_local_cache_and_submit() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 32);
    let publish_sm = packed_sm_for_ledger(&config, 32, DataLedger::Publish);
    let submit_sm = make_real_entropy_submit_sm(&config, 32);
    let db = open_test_db(&config);

    // Place tx_cache at offset 12 (in main-DB cache) and tx_submit at offset 13 (durable on Submit).
    let (tx_cache, _) = signed_tx_with_fill(&config, 1, 0x33);
    let (tx_submit, _) = signed_tx_with_fill(&config, 1, 0x44);
    index_tx_at(&publish_sm, &tx_cache, 12, 12);
    cache_bodies_at(&db, &tx_cache, &[0]);

    index_tx_at(&submit_sm, &tx_submit, 13, 13);
    index_tx_at(&publish_sm, &tx_submit, 13, 13);
    for chunk in tx_submit.data_chunks().expect("submit chunks") {
        submit_sm.deposit_data_chunk(&chunk).expect("deposit");
    }
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit chunks");

    let mut genesis = irys_testing_utils::new_mock_signed_header();
    genesis.data_ledgers[DataLedger::Publish].total_chunks = 32;
    irys_testing_utils::IrysBlockHeaderTestExt::test_sign(&mut genesis);
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, mut receivers) = build_test_service_senders();
    let fetcher = Arc::new(MockChunkFetcher::new(DataLedger::Publish as usize));
    let mut orch = ChunkOrchestrator::new(
        publish_sm.clone(),
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        fetcher.clone(),
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
    );
    orch.storage_modules = Arc::new(RwLock::new(vec![publish_sm.clone(), submit_sm]));
    let assignee = add_assigned_peer(&mut orch, &config, 23, 9123);
    // Assignee reports 0..=31 covered, holding only 0..=7; 8..=31 is Coverage::Unclaimed.
    orch.assignee_intervals = AssigneeIntervals::new(0);
    orch.assignee_intervals
        .insert_known(assignee, (0, 31), vec![(0, 7)], Instant::now());

    orch.populate_request_queue_at(Instant::now());

    assert_eq!(tracked_in(&orch, 0..=7), (0..=7).collect::<Vec<_>>());
    assert_eq!(
        tracked_in(&orch, 8..=31),
        vec![12, 13],
        "only locally available unclaimed offsets should be enqueued"
    );

    // Drain offsets 12 and 13 directly from local sources without fetching from any peer.
    // Remove 0..=7 so dispatch exercises only the unclaimed local-source hits.
    for value in 0..=7_u32 {
        orch.chunk_requests
            .remove(&PartitionChunkOffset::from(value));
    }
    assert!(orch.dispatch_next());
    let (_, partition_hash, slot_index, results) =
        recv_local_submit_read(&mut receivers.data_sync).await;
    orch.on_local_submit_read_completed(partition_hash, slot_index, results);

    assert!(fetcher.request_log.read().unwrap().is_empty());
    assert!(publish_sm.is_data_write_pending_at(PartitionChunkOffset::from(12)));
    assert!(publish_sm.is_data_write_pending_at(PartitionChunkOffset::from(13)));
}

/// Even when competing peer-claimed work saturates the normal hot budget and
/// repeated `IndexesMigrated` wakeups fire between ticks, `local_scan_cursor`
/// keeps advancing across `Coverage::Unclaimed` spans and the reserved local
/// discovery slice still discovers and writes distant locally cached bodies.
#[test_log::test(tokio::test)]
async fn unclaimed_local_discovery_progresses_with_competing_claimed_work_and_migrations() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    // Tight hot budget (4) while 16 peer-claimed offsets compete for slots.
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 32, 4);
    let publish_sm = packed_sm_for_ledger(&config, 32, DataLedger::Publish);
    let db = open_test_db(&config);

    // Distant locally cached chunk at offset 29 inside Unclaimed 16..=31.
    let (tx_cache, _) = signed_tx_with_fill(&config, 1, 0x55);
    index_tx_at(&publish_sm, &tx_cache, 29, 29);
    cache_bodies_at(&db, &tx_cache, &[0]);

    let mut genesis = irys_testing_utils::new_mock_signed_header();
    genesis.data_ledgers[DataLedger::Publish].total_chunks = 32;
    irys_testing_utils::IrysBlockHeaderTestExt::test_sign(&mut genesis);
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, _receivers) = build_test_service_senders();
    let fetcher = Arc::new(MockChunkFetcher::new(DataLedger::Publish as usize));
    let mut orch = ChunkOrchestrator::new(
        publish_sm.clone(),
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        fetcher,
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
    );
    let assignee = add_assigned_peer(&mut orch, &config, 24, 9124);
    // 0..=15 Claimed (far more than max_pending_chunk_requests=4), 16..=31 Unclaimed.
    orch.assignee_intervals = AssigneeIntervals::new(0);
    orch.assignee_intervals
        .insert_known(assignee, (0, 31), vec![(0, 15)], Instant::now());

    // Bounded probe per tick (4 unclaimed offsets per tick) + repeated
    // `on_indexes_migrated` calls must still advance `local_scan_cursor` all
    // the way to offset 29 instead of resetting to 0.
    let target = PartitionChunkOffset::from(29);
    let mut found = false;
    for _tick in 0..8 {
        // Free one competing slot each tick to simulate normal churn under load.
        if orch.free_hot_slots() == 0
            && let Some(&claimed_off) = orch.chunk_requests.keys().find(|off| off.0 <= 15)
        {
            orch.chunk_requests.remove(&claimed_off);
        }
        orch.populate_request_queue_at(Instant::now());
        if orch.chunk_requests.contains_key(&target) {
            found = true;
            break;
        }
        // Repeated block migrations must NOT reset `local_scan_cursor`.
        orch.on_indexes_migrated();
    }
    assert!(
        found,
        "distant locally cached chunk inside Coverage::Unclaimed must be discovered despite competing claimed work and repeated IndexesMigrated notifications (local_scan_cursor={}, requests={:?}, placement={:?})",
        orch.local_scan_cursor,
        orch.chunk_requests.keys().collect::<Vec<_>>(),
        publish_sm.data_root_and_tx_offset_span(target, target),
    );

    // Clear competing claimed requests and confirm offset 29 writes directly from local cache.
    orch.chunk_requests.retain(|off, _| *off == target);
    assert!(orch.dispatch_next());
    assert!(publish_sm.is_data_write_pending_at(target));
}

/// Persistent local Submit read errors apply bounded monotonic local-miss
/// cooldown so the request immediately falls back to a healthy peer instead
/// of looping on failing local Submit reads every tick.
#[test_log::test(tokio::test)]
async fn submit_read_error_cools_down_and_falls_back_to_healthy_peer() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let publish_sm = packed_sm_for_ledger(&config, 4, DataLedger::Publish);
    let submit_sm = make_real_entropy_submit_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx_with_fill(&config, 1, 0x66);
    index_tx_at(&submit_sm, &tx, 0, 0);
    index_tx_at(&publish_sm, &tx, 0, 0);
    for chunk in tx.data_chunks().expect("chunks") {
        submit_sm.deposit_data_chunk(&chunk).expect("deposit");
    }
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit chunks");

    // Truncate Submit's chunk file so `read_durable_bodies` fails with an I/O error.
    let chunks_file = tmp.path().join("submit_chunks").join("chunks.dat");
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&chunks_file)
        .expect("truncate submit chunks.dat");

    let (mut orch, fetcher, mut data_sync_rx) =
        make_orchestrator_with_db_and_rx(publish_sm.clone(), &config, db);
    orch.storage_modules = Arc::new(RwLock::new(vec![publish_sm.clone(), submit_sm]));
    add_assigned_peer(&mut orch, &config, 25, 9125);
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    // First dispatch offloads the local Submit read, which encounters the I/O error.
    assert!(orch.dispatch_next());
    let (_, partition_hash, slot_index, results) = recv_local_submit_read(&mut data_sync_rx).await;
    assert!(results[0].chunk.is_none());
    orch.on_local_submit_read_completed(partition_hash, slot_index, results);

    assert!(orch.chunk_requests[&offset].local_cache_miss);
    assert!(orch.chunk_requests[&offset].local_miss_retry_at.is_some());
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    ));

    // Next dispatch must NOT re-spawn a failing local Submit read; it must
    // fall back immediately to the healthy peer.
    assert!(orch.dispatch_next());
    wait_for_ledger_requests(&fetcher, 1).await;
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Requested(..)
    ));
}

/// Offloaded local Submit reads discard stale results if the Publish module's
/// partition assignment or the offset's live placement changed while the
/// blocking read was in flight.
#[test_log::test(tokio::test)]
async fn stale_local_submit_read_discarded_after_reassignment_or_reorg() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let publish_sm = packed_sm_for_ledger(&config, 4, DataLedger::Publish);
    let submit_sm = make_real_entropy_submit_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 1);
    index_tx(&submit_sm, &tx, 0);
    index_tx(&publish_sm, &tx, 0);
    for chunk in tx.data_chunks().expect("chunks") {
        submit_sm.deposit_data_chunk(&chunk).expect("deposit");
    }
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit chunks");

    let (mut orch, _fetcher, mut data_sync_rx) =
        make_orchestrator_with_db_and_rx(publish_sm.clone(), &config, db);
    orch.storage_modules = Arc::new(RwLock::new(vec![publish_sm.clone(), submit_sm]));
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    assert!(orch.dispatch_next());
    let (_, partition_hash, slot_index, mut results) =
        recv_local_submit_read(&mut data_sync_rx).await;

    // 1. Mismatched partition assignment (reassigned while blocking read ran) -> ignored completely.
    orch.on_local_submit_read_completed(H256::repeat_byte(0xFE), slot_index, results.clone());
    assert!(!publish_sm.is_data_write_pending_at(offset));
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::LocalSubmitRead(_)
    ));

    // 2. Live placement changed (reorg replaced tx at offset) -> discarded and requeued Pending.
    results[0].expected_placement.0 = DataCommitment(H256::repeat_byte(0xAA));
    orch.on_local_submit_read_completed(partition_hash, slot_index, results);
    assert!(!publish_sm.is_data_write_pending_at(offset));
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Pending
    ));
    assert!(!orch.chunk_requests[&offset].local_cache_miss);
}

/// One tick does at most the configured number of cache lookups. The next
/// offset is put back and written after the next tick resets the count.
#[test_log::test(tokio::test)]
async fn local_cache_lookups_stop_at_the_per_tick_cap() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let mut node_config = NodeConfig {
        consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: 4,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: irys_types::ReplicaCount::new(1),
            entropy_packing_iterations: 1,
            block_migration_depth: 1,
            chain_id: 1,
            ..ConsensusConfig::testing()
        }),
        base_directory: tmp.path().to_path_buf(),
        ..NodeConfig::testing()
    };
    node_config.data_sync.max_local_cache_hits_per_tick = 1;
    let chunk_size = node_config.consensus_config().chunk_size;
    node_config.storage.entropy_sweep_max_bytes = chunk_size;
    let config = Config::new_with_random_peer_id(node_config);
    let sm = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (tx, _) = signed_tx(&config, 2);
    index_and_settle(&sm, &tx, 1);
    cache_bodies_at(&db, &tx, &[0, 1]);
    let (mut orch, _fetcher) = make_orchestrator_with_db(sm.clone(), &config, db);
    let first = PartitionChunkOffset::from(0);
    let second = PartitionChunkOffset::from(1);
    insert_pending(&mut orch, first);
    insert_pending(&mut orch, second);

    assert!(orch.dispatch_next());
    assert!(sm.is_data_write_pending_at(first));
    assert!(!sm.is_data_write_pending_at(second));
    assert_eq!(orch.cache_lookups_this_tick, 1);

    assert!(!orch.dispatch_next());
    assert!(!sm.is_data_write_pending_at(second));
    assert_eq!(orch.ready_offsets.front(), Some(&second));
    assert!(matches!(
        orch.chunk_requests[&second].request_state,
        ChunkRequestState::Pending
    ));

    orch.prepare_tick();
    assert_eq!(orch.cache_lookups_this_tick, 0);
    assert!(orch.dispatch_next());
    assert!(sm.is_data_write_pending_at(second));
}

fn count_state(orch: &ChunkOrchestrator, state: &ChunkRequestState) -> usize {
    orch.chunk_requests
        .values()
        .filter(|request| &request.request_state == state)
        .count()
}

/// A module with peers never scans its entropy intervals: on a fragmented
/// module that scan dominated every 250 ms tick.
#[test_log::test(tokio::test)]
async fn entropy_peer_check_skips_the_scan_when_peers_exist() {
    super::reset_entropy_fingerprint_calls();
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);
    add_assigned_peer(&mut orch, &config, 7, 19107);

    assert!(!orch.note_new_entropy_without_peers());
    assert!(
        !orch.entropy_peer_checked(),
        "an orchestrator with peers must not scan entropy intervals"
    );
    assert_eq!(
        super::entropy_fingerprint_calls(),
        0,
        "an orchestrator with peers must not walk entropy intervals"
    );
}

/// Without peers, the first check sees the packed interval as new and a
/// repeat inside the interval does not scan again.
#[test_log::test(tokio::test)]
async fn entropy_peer_check_without_peers_is_throttled() {
    super::reset_entropy_fingerprint_calls();
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let mut orch = make_orchestrator(sm, &config);

    assert!(
        orch.note_new_entropy_without_peers(),
        "packed entropy is new"
    );
    assert_eq!(
        super::entropy_fingerprint_calls(),
        1,
        "the first check walks the intervals once"
    );
    assert!(
        !orch.note_new_entropy_without_peers(),
        "a second check inside the throttle window does not resync"
    );
    assert_eq!(
        super::entropy_fingerprint_calls(),
        1,
        "a second check inside the throttle window must not walk again"
    );
}

/// Rebuild of every fragmented interval on a tick is the cost that stalled
/// data sync after a crash. The tick may visit only its probe budget.
#[test_log::test(tokio::test)]
async fn fragmented_entropy_tick_does_not_rebuild_every_interval() {
    const FRAGMENTS: u32 = 100_000;
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = u64::from(FRAGMENTS) * 2;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    // Do not pack. `pack_with_zeros` syncs every chunk in the partition.
    let info = StorageModuleInfo {
        id: 0,
        partition_assignment: Some(PartitionAssignment {
            ledger_id: Some(DataLedger::Publish.into()),
            slot_index: Some(0),
            miner_address: IrysAddress::from([1_u8; 20]),
            partition_hash: H256::random(),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        }),
        submodules: vec![(
            partition_chunk_offset_ie!(0, num_chunks as u32),
            "chunks".into(),
        )],
    };
    let sm = Arc::new(StorageModule::new(&info, &config).expect("storage module"));
    {
        let mut intervals = sm.intervals().write().unwrap();
        let covered: Vec<_> = intervals.iter().map(|(interval, _)| *interval).collect();
        for interval in covered {
            let _ = intervals.cut(interval);
        }
        for index in 0..FRAGMENTS {
            let offset = PartitionChunkOffset::from(index * 2);
            intervals
                .insert_strict(ii(offset, offset), ChunkType::Entropy)
                .expect("disjoint entropy point");
        }
    }
    let mut orch = make_orchestrator_with_ledger_chunks(sm.clone(), &config, num_chunks);

    let _ = sm.get_intervals(ChunkType::Entropy);
    let started = Instant::now();
    let rebuilt = sm.get_intervals(ChunkType::Entropy);
    let rebuild = started.elapsed();
    assert_eq!(rebuilt.len(), usize::try_from(FRAGMENTS).unwrap());

    let started = Instant::now();
    let found_new = orch.note_new_entropy_without_peers();
    let note = started.elapsed();
    assert!(found_new, "the first peerless check must see the fragments");

    let started = Instant::now();
    orch.prepare_tick();
    let tick = started.elapsed();

    eprintln!(
        "scale_intervals fragments={FRAGMENTS} rebuild={rebuild:?} note_new_entropy={note:?} prepare_tick={tick:?} queued={}",
        orch.chunk_requests.len()
    );

    // Timings are printed, not asserted: get_intervals is itself linear now,
    // so a wall-clock ratio against it is noise on a loaded runner. The
    // bounded queue below is the structural check.
    assert!(
        orch.chunk_requests.len() <= 1_000,
        "a tick enqueues at most the pending budget, not every fragment"
    );
}

/// Missing-index blocks are retained so a later re-arm can retry them. The
/// retained set has to stay a small multiple of the pending budget: the
/// interval map is the source of the offsets that did not fit.
#[test_log::test(tokio::test)]
async fn blocked_offsets_stay_within_four_pending_budgets() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 64, 2);
    let sm = packed_sm(&config, 64);
    let mut orch = make_orchestrator_with_ledger_chunks(sm, &config, 64);
    let peer = IrysAddress::from([4_u8; 20]);

    for offset in 0..32_u32 {
        insert_requested(&mut orch, PartitionChunkOffset::from(offset), peer);
        orch.mark_chunk_blocked(
            PartitionChunkOffset::from(offset),
            ChunkBlockReason::MissingDataRootIndex,
        )
        .expect("block");
    }

    let blocked = orch
        .chunk_requests
        .values()
        .filter(|request| {
            matches!(
                request.request_state,
                ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
            )
        })
        .count();
    assert_eq!(blocked, 8, "2 pending slots * 4 blocked budgets");
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(0_u32)),
        "re-arm walks the lowest blocked offsets, so those stay"
    );
    assert!(
        !orch
            .chunk_requests
            .contains_key(&PartitionChunkOffset::from(31_u32)),
        "offsets past the blocked budget are rediscovered from the interval map"
    );
}

/// The term-ledger write head is re-queued every tick while it is Entropy.
/// Dropping it from a full blocked set would fetch it again on the next tick.
#[test_log::test(tokio::test)]
async fn blocked_cap_keeps_the_term_ledger_write_head() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config_with_pending_limit(tmp.path().to_path_buf(), 16, 2);
    let sm = packed_sm_for_ledger(&config, 16, DataLedger::Submit);
    let mut orch = make_orchestrator_with_ledger_total(sm, &config, DataLedger::Submit, 16);
    let peer = IrysAddress::from([5_u8; 20]);
    let frontier = PartitionChunkOffset::from(15_u32);

    for offset in 0..16_u32 {
        insert_requested(&mut orch, PartitionChunkOffset::from(offset), peer);
        orch.mark_chunk_blocked(
            PartitionChunkOffset::from(offset),
            ChunkBlockReason::MissingDataRootIndex,
        )
        .expect("block");
    }

    let blocked = orch
        .chunk_requests
        .values()
        .filter(|request| matches!(request.request_state, ChunkRequestState::Blocked(_)))
        .count();
    assert_eq!(blocked, 8);
    assert!(orch.chunk_requests.contains_key(&frontier));
    assert!(
        orch.chunk_requests
            .contains_key(&PartitionChunkOffset::from(0_u32))
    );
}

/// An assigned module still queues entropy. After the assignment is cleared,
/// the same populate returns without adding requests. The clear can land
/// after `prepare_tick`'s guard and before this read.
#[test_log::test(tokio::test)]
async fn assigned_populate_queues_and_cleared_assignment_returns() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 4;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm_for_ledger(&config, num_chunks, DataLedger::Publish);
    let mut orch =
        make_orchestrator_with_ledger_total(sm.clone(), &config, DataLedger::Publish, num_chunks);

    orch.populate_request_queue_at(Instant::now());
    assert!(
        !orch.chunk_requests.is_empty(),
        "an assigned ledger with entropy still queues chunk requests"
    );
    let queued = orch.chunk_requests.len();

    sm.park_assignment();
    orch.populate_request_queue_at(Instant::now());
    assert_eq!(
        orch.chunk_requests.len(),
        queued,
        "a cleared assignment adds no requests"
    );
}

/// A peer can still look assigned to the captured slot after the local module
/// loses its ledger range. The offset goes back to the ready queue. No fetch
/// is accounted.
#[test_log::test(tokio::test)]
async fn cleared_assignment_requeues_a_ledger_fetch() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm.clone(), &config);

    let live_peer = add_assigned_peer(&mut orch, &config, 41, 9041);
    let live_offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, live_offset);
    orch.ready_offsets.clear();
    assert_eq!(
        orch.dispatch_chunk_request(live_offset, live_peer),
        DispatchStart::Started,
        "a live assignment still starts a ledger fetch"
    );
    assert!(matches!(
        orch.chunk_requests[&live_offset].request_state,
        ChunkRequestState::Requested(..)
    ));

    let stale = PartitionAssignment {
        ledger_id: Some(orch.ledger_id()),
        slot_index: None,
        miner_address: IrysAddress::from([42_u8; 20]),
        partition_hash: H256::repeat_byte(9),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let peer = add_peer_with_assignment(&mut orch, &config, 42, 9042, stale);
    sm.park_assignment();
    let offset = PartitionChunkOffset::from(1);
    insert_pending(&mut orch, offset);
    orch.ready_offsets.clear();

    assert_eq!(
        orch.dispatch_chunk_request(offset, peer),
        DispatchStart::Stop,
        "the offset is not fetched when the local ledger range is gone"
    );
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Pending
        ),
        "the request stays pending for a later assignment"
    );
    assert_eq!(orch.chunk_requests[&offset].attempt_count, 0);
    assert_eq!(orch.ready_offsets.front(), Some(&offset));
    let peers = orch.active_sync_peers.read().unwrap();
    assert_eq!(
        peers.get(&peer).unwrap().stats.active_requests,
        0,
        "a local addressing failure is not a peer request"
    );
}

/// Cache the data root and one ingress proof by `signer` for `chunk_range`.
fn store_proof_range(
    db: &DatabaseProvider,
    config: &Config,
    data_transaction: &DataTransaction,
    signer: IrysAddress,
    chunk_range: std::ops::Range<u32>,
) {
    db.update_cache_eyre(|tx| {
        cache_data_root(
            tx,
            &data_transaction.header,
            None,
            &config.data_tree_geometry(),
        )?;
        let proof = IngressProof::V2(irys_types::ingress::IngressProofV2 {
            signature: Default::default(),
            tx_id: data_transaction.header.id,
            data_root: data_transaction.header.data_root,
            data_size: data_transaction.header.data_size,
            chunk_start: chunk_range.start,
            chunk_end: chunk_range.end,
            ingress_root: irys_types::IngressRoot(H256::random()),
            chain_id: config.consensus.chain_id,
            anchor: H256::zero(),
        });
        store_external_ingress_proof_checked(
            tx,
            &proof,
            signer,
            &config.data_tree_geometry(),
            Some(1),
            0,
            0,
            |_| Ok(Some(0)),
        )?;
        Ok(())
    })
    .expect("store proof range");
}

#[test_log::test(tokio::test)]
async fn dispatch_rejects_a_proof_signer_outside_its_range() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let storage_module = packed_sm(&config, 4);
    let db = open_test_db(&config);
    let (data_transaction, _) = signed_tx(&config, 2);
    index_and_settle(&storage_module, &data_transaction, 1);

    let signer = IrysAddress::from([44_u8; 20]);
    store_proof_range(&db, &config, &data_transaction, signer, 0..1);

    let (mut orchestrator, fetcher) =
        make_orchestrator_with_db(Arc::clone(&storage_module), &config, db);
    let unrelated_assignment = PartitionAssignment {
        ledger_id: Some(DataLedger::Submit.into()),
        slot_index: Some(9),
        miner_address: signer,
        partition_hash: H256::random(),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let signer =
        add_peer_with_assignment(&mut orchestrator, &config, 44, 9044, unrelated_assignment);
    let covered_offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orchestrator, covered_offset);
    orchestrator.ready_offsets.clear();

    assert_eq!(
        orchestrator.dispatch_chunk_request(covered_offset, signer),
        DispatchStart::Started
    );
    wait_for_commitment_requests(&fetcher, 1).await;
    assert_eq!(
        fetcher.commitment_request_log.read().unwrap().as_slice(),
        &[(
            data_transaction
                .header
                .data_commitment(&config.data_tree_geometry()),
            0,
            "127.0.0.1:9044".parse().unwrap(),
        )]
    );

    let uncovered_offset = PartitionChunkOffset::from(1);
    insert_pending(&mut orchestrator, uncovered_offset);
    orchestrator.ready_offsets.clear();

    assert_eq!(
        orchestrator.dispatch_chunk_request(uncovered_offset, signer),
        DispatchStart::Skip
    );
    let request = &orchestrator.chunk_requests[&uncovered_offset];
    assert!(matches!(request.request_state, ChunkRequestState::Pending));
    assert_eq!(request.attempt_count, 0);
    assert!(request.excluded.contains(&signer));
    assert_eq!(orchestrator.ready_offsets.front(), Some(&uncovered_offset));
    assert_eq!(fetcher.commitment_request_log.read().unwrap().len(), 1);
}

/// `dispatch_next` pops the offset it just put back. Stopping the round is
/// required, or this one offset is fetched forever.
#[test_log::test(tokio::test)]
async fn dispatch_does_not_spin_when_ledger_offsets_are_gone() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm.clone(), &config);
    let stale = PartitionAssignment {
        ledger_id: Some(orch.ledger_id()),
        slot_index: None,
        miner_address: IrysAddress::from([43_u8; 20]),
        partition_hash: H256::repeat_byte(10),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let _peer = add_peer_with_assignment(&mut orch, &config, 43, 9043, stale);
    sm.park_assignment();
    let offset = PartitionChunkOffset::from(0);
    insert_pending(&mut orch, offset);

    let progressed = orch.dispatch_next();
    assert!(!progressed, "a missing ledger range must stop this round");
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Pending
        ),
        "the offset stays pending"
    );
    assert!(
        orch.ready_offsets.contains(&offset),
        "the offset is back on the ready queue"
    );
}

fn assert_placement_read_failure_yields_to_next_offset(use_assignee: bool) {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let (tx, _) = signed_tx(&config, 2);
    index_and_settle(&sm, &tx, 1);
    let db = open_test_db(&config);
    // A peer with no assignment for this slot serves only the chunks its proof covers.
    store_proof_range(&db, &config, &tx, IrysAddress::from([45_u8; 20]), 0..2);
    let (mut orch, _fetcher) = make_orchestrator_with_db(Arc::clone(&sm), &config, db);
    let peer = if use_assignee {
        add_assigned_peer(&mut orch, &config, 44, 9044)
    } else {
        let other_slot = PartitionAssignment {
            ledger_id: Some(DataLedger::Publish.into()),
            slot_index: Some(9),
            miner_address: IrysAddress::from([45_u8; 20]),
            partition_hash: H256::random(),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        add_peer_with_assignment(&mut orch, &config, 45, 9045, other_slot)
    };
    let failing = PartitionChunkOffset::from(0);
    let next = PartitionChunkOffset::from(1);
    insert_request(&mut orch, failing, ChunkRequestState::Pending, true);
    insert_request(&mut orch, next, ChunkRequestState::Pending, true);
    orch.fail_dispatch_placement_read = Some(failing);
    let before = Instant::now();

    assert!(
        orch.dispatch_next(),
        "a placement read failure must not stop the dispatch round"
    );
    let request = &orch.chunk_requests[&failing];
    assert!(
        matches!(
            request.request_state,
            ChunkRequestState::Delayed { retry_at } if retry_at > before
        ),
        "the failed offset must wait for the retry backoff"
    );
    assert!(
        request.excluded.is_empty(),
        "the local error blames no peer"
    );
    assert!(!orch.ready_offsets.contains(&failing));
    assert!(matches!(
        orch.chunk_requests[&next].request_state,
        ChunkRequestState::Requested(requested_peer, _) if requested_peer == peer
    ));
}

#[test_log::test(tokio::test)]
async fn placement_read_failure_delays_offset_and_continues_round() {
    assert_placement_read_failure_yields_to_next_offset(true);
    assert_placement_read_failure_yields_to_next_offset(false);
}

/// A placement-read delay is a local fault, so the exhaustion counter stays
/// put. The counter moves when every current peer is already excluded, or
/// when every current peer is absent for this offset. It breaks if the
/// record moves into `delay_request`: the placement path would count too.
#[test_log::test(tokio::test)]
async fn peers_exhausted_count_skips_a_placement_delay() {
    let count = Arc::new(AtomicU64::new(0));
    metrics::PEERS_EXHAUSTED_OBSERVER
        .scope(Arc::clone(&count), async {
            let before_placement = count.load(Ordering::Relaxed);
            assert_placement_read_failure_yields_to_next_offset(true);
            assert_eq!(
                count.load(Ordering::Relaxed),
                before_placement,
                "a placement-read delay is not peer exhaustion"
            );

            let before_excluded = count.load(Ordering::Relaxed);
            dispatch_with_every_peer_excluded();
            assert_eq!(
                count.load(Ordering::Relaxed),
                before_excluded + 1,
                "every current peer excluded counts once"
            );

            let before_absent = count.load(Ordering::Relaxed);
            dispatch_with_every_peer_absent();
            assert_eq!(
                count.load(Ordering::Relaxed),
                before_absent + 1,
                "every current peer absent counts once"
            );
        })
        .await;
}

fn dispatch_with_every_peer_excluded() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 70, 9070);
    let offset = PartitionChunkOffset::from(0);
    insert_request(&mut orch, offset, ChunkRequestState::Pending, true);
    orch.chunk_requests
        .get_mut(&offset)
        .expect("request")
        .excluded
        .insert(peer);

    assert!(
        !orch.dispatch_next(),
        "no peer remains, so the round does not start a fetch"
    );
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Delayed { .. }
        ),
        "the offset waits instead of being fetched"
    );
}

fn dispatch_with_every_peer_absent() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 71, 9071);
    let offset = PartitionChunkOffset::from(0);
    insert_request(&mut orch, offset, ChunkRequestState::Pending, true);
    orch.assignee_intervals = AssigneeIntervals::new(0);
    orch.assignee_intervals
        .insert_known(peer, (0, 3), Vec::new(), Instant::now());
    assert!(
        orch.chunk_requests[&offset].excluded.is_empty(),
        "absence is not an exclusion entry"
    );

    assert!(
        !orch.dispatch_next(),
        "an absent peer set does not start a fetch"
    );
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Delayed { .. }
        ),
        "the offset waits instead of being fetched"
    );
}

/// The fetcher is created for one ledger, then the assignment is read again.
/// A match builds. A clear, or a different live ledger, aborts the build.
#[test_log::test(tokio::test)]
async fn cleared_assignment_does_not_panic_orchestrator_construction() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let publish = u32::from(DataLedger::Publish);

    let orch = try_make_orchestrator(sm.clone(), &config, publish)
        .expect("an assigned module builds for its ledger");
    assert_eq!(orch.ledger_id(), publish);
    drop(orch);

    sm.park_assignment();
    assert!(
        try_make_orchestrator(Arc::clone(&sm), &config, publish).is_none(),
        "a cleared assignment aborts the build"
    );

    let submit = u32::from(DataLedger::Submit);
    sm.assign_partition(
        PartitionAssignment {
            ledger_id: Some(submit),
            slot_index: Some(0),
            miner_address: IrysAddress::from([1_u8; 20]),
            partition_hash: H256::repeat_byte(3),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        },
        0,
    )
    .expect("assign");
    assert!(
        try_make_orchestrator(sm, &config, publish).is_none(),
        "a live ledger that differs from the fetcher ledger aborts the build"
    );
}

fn peer_accounting(orch: &ChunkOrchestrator, peer: IrysAddress) -> (usize, u32, u32, u64) {
    let managers = orch.active_sync_peers.read().unwrap();
    let manager = managers.get(&peer).expect("peer manager");
    (
        manager.stats.active_requests,
        manager.stats.available_concurrency(),
        manager.stats.consecutive_failures,
        manager.stats.total_failures,
    )
}

fn start_request(orch: &ChunkOrchestrator, peer: IrysAddress) {
    orch.active_sync_peers
        .write()
        .unwrap()
        .get_mut(&peer)
        .unwrap()
        .stats
        .record_request_started();
}

/// Releasing `Requested` slots makes the peer selectable again. Rows that do
/// not hold a slot stay put. A slot count of zero does not underflow. A
/// delivered chunk still clears the failure streak and is not released again.
#[test_log::test(tokio::test)]
async fn release_in_flight_slots_restores_peer_selection() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let sm = packed_sm(&config, 64);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 0xA8, 19080);
    let unknown = IrysAddress::from([0xA9; 20]);

    let (_, allowance, _, _) = peer_accounting(&orch, peer);
    assert!(allowance > 1, "baseline allowance, got {allowance}");
    for offset in 0..allowance {
        insert_requested(&mut orch, PartitionChunkOffset::from(offset), peer);
        start_request(&orch, peer);
    }
    assert_eq!(peer_accounting(&orch, peer).1, 0, "the peer is saturated");
    assert!(
        orch.find_best_peer(|_| true).is_none(),
        "a saturated peer is not selected"
    );

    insert_pending(&mut orch, PartitionChunkOffset::from(1_000));
    orch.chunk_requests.insert(
        PartitionChunkOffset::from(1_001),
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::Completed,
            attempt_count: 1,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );
    orch.chunk_requests.insert(
        PartitionChunkOffset::from(1_002),
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::AwaitingDurability(Instant::now()),
            attempt_count: 1,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );
    orch.chunk_requests.insert(
        PartitionChunkOffset::from(1_003),
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::Delayed {
                retry_at: Instant::now(),
            },
            attempt_count: 1,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );
    orch.chunk_requests.insert(
        PartitionChunkOffset::from(1_004),
        ChunkRequest {
            excluded: HashSet::new(),
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            request_state: ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
            attempt_count: 1,
            retry_round: 0,
            ready_since: Instant::now(),
        },
    );
    // No manager for this address. The release must skip it.
    insert_requested(&mut orch, PartitionChunkOffset::from(1_006), unknown);
    // One extra start has no row. It belongs to another module.
    start_request(&orch, peer);

    orch.release_in_flight_peer_slots();
    assert_eq!(
        peer_accounting(&orch, peer),
        (1, allowance - 1, 0, 0),
        "only Requested rows release, and the sibling slot stays"
    );
    assert_eq!(
        orch.find_best_peer(|_| true),
        Some(peer),
        "the peer is selectable after the slots are released"
    );
    assert!(
        matches!(
            orch.chunk_requests[&PartitionChunkOffset::from(0)].request_state,
            ChunkRequestState::Requested(_, _)
        ),
        "the release does not rewrite request state"
    );

    // A Requested row with no matching start must not underflow.
    let fresh_tmp = TempDirBuilder::new().build();
    let fresh_config = test_config(fresh_tmp.path().to_path_buf(), 64);
    let mut fresh = make_orchestrator(packed_sm(&fresh_config, 64), &fresh_config);
    let fresh_peer = add_assigned_peer(&mut fresh, &fresh_config, 0xAA, 19081);
    insert_requested(&mut fresh, PartitionChunkOffset::from(0), fresh_peer);
    fresh.release_in_flight_peer_slots();
    assert_eq!(
        peer_accounting(&fresh, fresh_peer).0,
        0,
        "releasing with no active request stays at zero"
    );
    assert_eq!(fresh.find_best_peer(|_| true), Some(fresh_peer));

    // A live failure penalizes. A later delivery releases once; only its
    // acceptance clears the streak. The drop then ignores the row that left
    // Requested.
    let lived_tmp = TempDirBuilder::new().build();
    let lived_config = test_config(lived_tmp.path().to_path_buf(), 64);
    let mut lived = make_orchestrator(packed_sm(&lived_config, 64), &lived_config);
    let lived_peer = add_assigned_peer(&mut lived, &lived_config, 0xAB, 19082);
    insert_requested(&mut lived, PartitionChunkOffset::from(0), lived_peer);
    start_request(&lived, lived_peer);
    lived
        .on_chunk_failed(
            PartitionChunkOffset::from(0),
            lived_peer,
            ChunkFetchFailureKind::Timeout,
        )
        .expect("live failure");
    assert_eq!(peer_accounting(&lived, lived_peer).2, 1);
    insert_requested(&mut lived, PartitionChunkOffset::from(1), lived_peer);
    start_request(&lived, lived_peer);
    lived
        .on_chunk_fetched(PartitionChunkOffset::from(1), lived_peer)
        .expect("live delivery");
    assert_eq!(
        peer_accounting(&lived, lived_peer).0,
        0,
        "a delivery releases its slot once"
    );
    assert_eq!(
        peer_accounting(&lived, lived_peer).2,
        1,
        "an unchecked delivery does not clear the failure streak"
    );
    lived.credit_accepted_delivery(lived_peer);
    assert_eq!(
        peer_accounting(&lived, lived_peer).2,
        0,
        "an accepted delivery clears the failure streak"
    );
    lived
        .mark_chunk_awaiting_durability(PartitionChunkOffset::from(1))
        .expect("leave Requested");
    let after_delivery = peer_accounting(&lived, lived_peer);
    lived.release_in_flight_peer_slots();
    assert_eq!(
        peer_accounting(&lived, lived_peer),
        after_delivery,
        "a row that already left Requested is not released again"
    );
}

fn peer_active(orch: &ChunkOrchestrator, peer: IrysAddress) -> usize {
    orch.active_sync_peers.read().unwrap()[&peer]
        .stats
        .active_requests
}

fn start_slot(orch: &ChunkOrchestrator, peer: IrysAddress) {
    orch.active_sync_peers
        .write()
        .unwrap()
        .get_mut(&peer)
        .unwrap()
        .stats
        .record_request_started();
}

/// A delivered body frees its slot once. It stays `Requested` with the body
/// in ingress, so it is not dispatched again, and a second delivery for it
/// releases nothing.
#[test_log::test(tokio::test)]
async fn delivered_body_releases_its_slot_once_and_is_not_dispatched_again() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let num_chunks = 64;
    let config = test_config(tmp.path().to_path_buf(), num_chunks);
    let sm = packed_sm(&config, num_chunks);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm, &config, open_test_db(&config));
    let peer = add_assigned_peer(&mut orch, &config, 61, 9161);
    for value in 0..u32::try_from(num_chunks).expect("chunks") {
        insert_pending(&mut orch, PartitionChunkOffset::from(value));
    }

    let mut started = 0;
    while orch.dispatch_next() {
        started += 1;
    }
    assert_eq!(started, 20, "a fresh peer takes 20 fetches");
    assert_eq!(peer_active(&orch, peer), 20);
    wait_for_ledger_requests(&fetcher, 20).await;

    let delivered = PartitionChunkOffset::from(0);
    assert!(matches!(
        orch.chunk_requests[&delivered].request_state,
        ChunkRequestState::Requested(..)
    ));
    let attempt = orch
        .on_chunk_fetched(delivered, peer)
        .expect("delivery")
        .start_time;
    assert_eq!(peer_active(&orch, peer), 19);
    assert!(orch.body_awaiting_ingress(delivered, peer, attempt));
    assert!(
        !orch.body_awaiting_ingress(delivered, peer, Instant::now()),
        "a result for another attempt does not match"
    );
    assert!(
        orch.on_chunk_fetched(delivered, peer).is_err(),
        "a second delivery for the same body is rejected"
    );
    assert_eq!(peer_active(&orch, peer), 19, "and releases nothing");

    assert!(orch.dispatch_next(), "the released slot is used at once");
    assert_eq!(peer_active(&orch, peer), 20);
    assert!(orch.body_awaiting_ingress(delivered, peer, attempt));
    wait_for_ledger_requests(&fetcher, 21).await;
    let delivered_ledger = LedgerChunkOffset::from(0);
    let fetches = fetcher
        .request_log
        .read()
        .unwrap()
        .iter()
        .filter(|(offset, _)| *offset == delivered_ledger)
        .count();
    assert_eq!(fetches, 1, "the delivered offset is not fetched again");

    // The success path moves the offset on without touching the slot.
    orch.note_body_buffered(delivered).expect("buffered");
    assert!(matches!(
        orch.chunk_requests[&delivered].request_state,
        ChunkRequestState::AwaitingDurability(_)
    ));
    assert_eq!(peer_active(&orch, peer), 20);
}

/// A rejected body counts one peer failure and excludes the peer for that
/// offset. A local requeue blames nobody. Neither releases a slot.
#[test_log::test(tokio::test)]
async fn ingress_outcomes_do_not_release_the_slot_again() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer_a = add_assigned_peer(&mut orch, &config, 62, 9162);
    let peer_b = add_assigned_peer(&mut orch, &config, 63, 9163);
    let rejected = PartitionChunkOffset::from(0);
    let requeued = PartitionChunkOffset::from(1);
    let sibling = PartitionChunkOffset::from(2);
    for offset in [rejected, requeued, sibling] {
        insert_requested(&mut orch, offset, peer_a);
        start_slot(&orch, peer_a);
    }
    orch.on_chunk_fetched(rejected, peer_a).expect("delivery");
    orch.on_chunk_fetched(requeued, peer_a).expect("delivery");
    assert_eq!(peer_active(&orch, peer_a), 1);

    assert!(
        orch.on_chunk_failed(rejected, peer_a, ChunkFetchFailureKind::Timeout)
            .is_err(),
        "a fetch failure cannot arrive for a delivered body"
    );
    orch.on_ingressed_chunk_rejected(rejected, peer_a)
        .expect("rejected");
    let request = &orch.chunk_requests[&rejected];
    assert!(matches!(request.request_state, ChunkRequestState::Pending));
    assert!(request.excluded.contains(&peer_a));
    assert_eq!(
        orch.find_best_peer(|p| !request.excluded.contains(p)),
        Some(peer_b)
    );

    orch.requeue_after_local_write_failure(requeued)
        .expect("requeued");
    let request = &orch.chunk_requests[&requeued];
    assert!(matches!(request.request_state, ChunkRequestState::Pending));
    assert!(!request.excluded.contains(&peer_a));

    let peers = orch.active_sync_peers.read().unwrap();
    assert_eq!(
        peers[&peer_a].stats.active_requests, 1,
        "only the sibling holds a slot"
    );
    assert_eq!(peers[&peer_a].stats.consecutive_failures, 1);
    assert_eq!(peers[&peer_a].stats.total_failures, 1);
}

/// A peer disconnect and an orchestrator drop leave a body in ingress alone.
/// Its slot is already free and its ingress result still decides the offset.
#[test_log::test(tokio::test)]
async fn body_in_ingress_survives_peer_removal_and_slot_sweep() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 64, 9164);
    let delivered = PartitionChunkOffset::from(0);
    let in_flight = PartitionChunkOffset::from(1);
    for offset in [delivered, in_flight] {
        insert_requested(&mut orch, offset, peer);
        start_slot(&orch, peer);
    }
    let attempt = orch
        .on_chunk_fetched(delivered, peer)
        .expect("delivery")
        .start_time;
    // Another storage module holds one more slot on this peer.
    start_slot(&orch, peer);
    assert_eq!(peer_active(&orch, peer), 2);

    orch.remove_peer(peer);
    assert_eq!(
        peer_active(&orch, peer),
        1,
        "only the fetch still on the network is released"
    );
    assert!(orch.body_awaiting_ingress(delivered, peer, attempt));
    assert!(matches!(
        orch.chunk_requests[&in_flight].request_state,
        ChunkRequestState::Pending
    ));

    orch.release_in_flight_peer_slots();
    assert_eq!(
        peer_active(&orch, peer),
        1,
        "a requeued fetch is not released a second time"
    );
}

/// The miner can rejoin before its manager is dropped, so the manager stays.
/// Removal must give back the slots of the fetches it requeues, and a late
/// result from such a fetch must not take a slot back.
#[test_log::test(tokio::test)]
async fn peer_removal_releases_requeued_slots_on_a_kept_manager() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 4);
    let sm = packed_sm(&config, 4);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 65, 9165);
    let offsets = [PartitionChunkOffset::from(0), PartitionChunkOffset::from(1)];
    for offset in offsets {
        insert_requested(&mut orch, offset, peer);
        start_slot(&orch, peer);
    }
    assert_eq!(peer_active(&orch, peer), 2);

    orch.remove_peer(peer);
    orch.add_peer(peer);
    assert_eq!(peer_active(&orch, peer), 0, "requeued fetches hold no slot");

    for offset in offsets {
        assert!(orch.on_chunk_fetched(offset, peer).is_err());
    }
    assert_eq!(
        peer_active(&orch, peer),
        0,
        "a late result releases nothing"
    );
}

// === Assignee interval hints ===

fn submit_orchestrator_with_hint(
    config: &Config,
    covers: (u32, u32),
    data: Vec<(u32, u32)>,
) -> (ChunkOrchestrator, IrysAddress) {
    let sm = packed_sm_for_ledger(config, 64, DataLedger::Submit);
    let mut orch = make_orchestrator_with_ledger_total(sm, config, DataLedger::Submit, 64);
    let assignee = add_assigned_peer(&mut orch, config, 21, 9121);
    orch.assignee_intervals = AssigneeIntervals::new(4);
    orch.assignee_intervals
        .insert_known(assignee, covers, data, Instant::now());
    (orch, assignee)
}

fn tracked_in(orch: &ChunkOrchestrator, range: std::ops::RangeInclusive<u32>) -> Vec<u32> {
    let mut tracked: Vec<u32> = range
        .filter(|value| {
            orch.chunk_requests
                .contains_key(&PartitionChunkOffset::from(*value))
        })
        .collect();
    tracked.sort_unstable();
    tracked
}

/// The assignee answered for 0..=59 and holds only 0..=7. The scan queues the
/// unanswered frontier band and the claimed run, and jumps over 8..=59.
#[test_log::test(tokio::test)]
async fn the_scan_skips_entropy_no_assignee_holds() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let (mut orch, _) = submit_orchestrator_with_hint(&config, (0, 59), vec![(0, 7)]);
    let before = metrics::test_hint_skipped_count();

    orch.populate_request_queue_at(Instant::now());

    assert_eq!(tracked_in(&orch, 60..=63), vec![60, 61, 62, 63]);
    assert_eq!(tracked_in(&orch, 0..=7), (0..=7).collect::<Vec<_>>());
    assert!(
        tracked_in(&orch, 8..=59).is_empty(),
        "no assignee holds 8..=59 and no signer is in the peer set"
    );
    assert_eq!(orch.scan_cursor, u32::MAX, "the scan reached the bottom");
    assert!(metrics::test_hint_skipped_count() >= before + 52);
}

/// Without an answer from every assignee nothing is skipped.
#[test_log::test(tokio::test)]
async fn one_silent_assignee_means_every_offset_is_probed() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let (mut orch, _) = submit_orchestrator_with_hint(&config, (0, 59), vec![(0, 7)]);
    add_assigned_peer(&mut orch, &config, 22, 9122);

    orch.populate_request_queue_at(Instant::now());

    assert_eq!(tracked_in(&orch, 0..=63).len(), 64);
}

/// Dispatch picks another peer over an assignee that answered without the
/// offset, and never asks that assignee once it is the only one left.
#[test_log::test(tokio::test)]
async fn dispatch_does_not_ask_an_assignee_that_answered_without_the_offset() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let sm = packed_sm(&config, 64);
    let db = open_test_db(&config);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm, &config, db);
    let absent = add_assigned_peer(&mut orch, &config, 23, 9123);
    orch.assignee_intervals = AssigneeIntervals::new(0);
    orch.assignee_intervals
        .insert_known(absent, (0, 63), vec![(40, 63)], Instant::now());
    let other = add_assigned_peer(&mut orch, &config, 24, 9124);
    let offset = PartitionChunkOffset::from(5);
    insert_pending(&mut orch, offset);

    assert!(orch.dispatch_next());
    wait_for_ledger_requests(&fetcher, 1).await;
    let asked: Vec<u16> = fetcher
        .request_log
        .read()
        .unwrap()
        .iter()
        .map(|(_, api)| api.port())
        .collect();
    assert_eq!(asked, vec![9124]);
    assert!(matches!(
        orch.chunk_requests[&offset].request_state,
        ChunkRequestState::Requested(peer, _) if peer == other
    ));

    orch.remove_peer(other);
    orch.chunk_requests.get_mut(&offset).unwrap().request_state = ChunkRequestState::Pending;
    orch.chunk_requests
        .get_mut(&offset)
        .unwrap()
        .excluded
        .clear();
    orch.ready_offsets.push_back(offset);
    assert!(!orch.dispatch_next());
    assert!(
        matches!(
            orch.chunk_requests[&offset].request_state,
            ChunkRequestState::Delayed { .. }
        ),
        "the only peer left answered without it: delay, do not ask"
    );
    assert_eq!(fetcher.request_log.read().unwrap().len(), 1);
}

/// With an ingress-proof signer in the peer set, the scan skips nothing: the
/// signer may hold what no assignee does. Dispatch still keeps those offsets
/// away from the assignee that answered without them.
#[test_log::test(tokio::test)]
async fn with_a_signer_unclaimed_offsets_are_queued_for_it() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let (mut orch, assignee) = submit_orchestrator_with_hint(&config, (0, 59), vec![(0, 7)]);
    let other_slot = PartitionAssignment {
        ledger_id: Some(DataLedger::Submit.into()),
        slot_index: Some(9),
        miner_address: IrysAddress::from([25_u8; 20]),
        partition_hash: H256::random(),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    add_peer_with_assignment(&mut orch, &config, 25, 9125, other_slot);

    orch.populate_request_queue_at(Instant::now());

    assert_eq!(tracked_in(&orch, 8..=59), (8..=59).collect::<Vec<_>>());
    assert!(orch.assignee_intervals.excludes(&assignee, 30));
}

fn fill_peer(orch: &ChunkOrchestrator, peer: IrysAddress) {
    while peer_accounting(orch, peer).1 > 0 {
        start_request(orch, peer);
    }
}

/// With no free slot on any peer, the offset at the head keeps its place:
/// dispatch stops without reordering the queue.
#[test_log::test(tokio::test)]
async fn with_no_free_slot_the_head_offset_keeps_its_place() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 8);
    let sm = packed_sm(&config, 8);
    let mut orch = make_orchestrator(sm, &config);
    let peer = add_assigned_peer(&mut orch, &config, 71, 9171);
    fill_peer(&orch, peer);
    for value in [2_u32, 3, 4] {
        insert_request(
            &mut orch,
            PartitionChunkOffset::from(value),
            ChunkRequestState::Pending,
            true,
        );
    }

    assert!(!orch.dispatch_next());
    let queued: Vec<u32> = orch.ready_offsets.iter().map(|offset| offset.0).collect();
    assert_eq!(queued, vec![2, 3, 4]);
}

/// An offset only a busy signer may serve does not hold up the next offset an
/// idle assignee can serve. It waits at the tail.
#[test_log::test(tokio::test)]
async fn an_offset_only_a_busy_signer_can_serve_does_not_block_the_queue() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 8);
    let sm = packed_sm(&config, 8);
    let db = open_test_db(&config);
    let (mut orch, fetcher) = make_orchestrator_with_db(sm, &config, db);
    let assignee = add_assigned_peer(&mut orch, &config, 72, 9172);
    let other_slot = PartitionAssignment {
        ledger_id: Some(DataLedger::Publish.into()),
        slot_index: Some(9),
        miner_address: IrysAddress::from([73_u8; 20]),
        partition_hash: H256::random(),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let signer = add_peer_with_assignment(&mut orch, &config, 73, 9173, other_slot);
    fill_peer(&orch, signer);
    orch.assignee_intervals = AssigneeIntervals::new(0);
    orch.assignee_intervals
        .insert_known(assignee, (0, 7), vec![(3, 3)], Instant::now());
    let (only_signer, claimed) = (PartitionChunkOffset::from(2), PartitionChunkOffset::from(3));
    insert_request(&mut orch, only_signer, ChunkRequestState::Pending, true);
    insert_request(&mut orch, claimed, ChunkRequestState::Pending, true);

    assert!(
        orch.dispatch_next(),
        "the claimed offset goes to the assignee"
    );
    wait_for_ledger_requests(&fetcher, 1).await;
    assert!(matches!(
        orch.chunk_requests[&claimed].request_state,
        ChunkRequestState::Requested(peer, _) if peer == assignee
    ));
    assert_eq!(
        orch.ready_offsets.iter().copied().collect::<Vec<_>>(),
        vec![only_signer]
    );
}

/// Hints answer for one slot. A module moved to another slot starts again.
#[test_log::test(tokio::test)]
async fn a_slot_change_drops_the_old_slots_hints() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let (mut orch, assignee) = submit_orchestrator_with_hint(&config, (0, 59), vec![(0, 7)]);
    assert!(orch.assignee_intervals.excludes(&assignee, 30));
    orch.hint_slot = Some(9);

    orch.populate_request_queue_at(Instant::now());

    assert_eq!(orch.hint_slot, Some(0));
    assert!(
        !orch.assignee_intervals.excludes(&assignee, 30),
        "the old slot's answer no longer applies"
    );
}

/// A slot change resets hints before the scan even while hints are idle, so
/// the new slot's Entropy is not skipped on the old slot's answers.
#[test_log::test(tokio::test)]
async fn a_slot_change_resets_hints_even_while_idle() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 64);
    let (mut orch, assignee) = submit_orchestrator_with_hint(&config, (0, 59), vec![(0, 7)]);
    orch.hint_slot = Some(9);
    orch.hints_idle = true;

    orch.populate_request_queue_at(Instant::now());

    assert!(!orch.assignee_intervals.excludes(&assignee, 30));
    assert_eq!(
        tracked_in(&orch, 8..=59),
        (8..=59).collect::<Vec<_>>(),
        "nothing was skipped on the old slot's answers"
    );
}

/// The frontier margin applies only while the ledger's head is inside this
/// partition. A partition the ledger has filled is hinted to its last offset.
#[test_log::test(tokio::test)]
async fn a_full_partition_has_no_frontier_margin() {
    for (total, full) in [(32_u64, false), (200, true)] {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path().to_path_buf(), 64);
        let sm = packed_sm_for_ledger(&config, 64, DataLedger::Submit);
        let orch = make_orchestrator_with_ledger_total(sm, &config, DataLedger::Submit, total);
        let (max_offset, ledger_head) = orch.get_max_chunk_offset().expect("max offset");
        let expected = if full {
            max_offset.0 + HINT_FRONTIER_MARGIN
        } else {
            max_offset.0
        };
        assert_eq!(
            orch.hint_head(max_offset.0, ledger_head),
            expected,
            "total {total}"
        );
    }
}

/// A module with no Entropy left stops fetching hints. New Entropy starts it
/// again.
#[test_log::test(tokio::test)]
async fn hints_go_idle_once_the_partition_has_no_entropy() {
    let tmp = TempDirBuilder::new().with_tracing().build();
    let config = test_config(tmp.path().to_path_buf(), 8);
    let chunk_size = usize::try_from(config.consensus.chunk_size).expect("chunk size");
    let sm = packed_sm_for_ledger(&config, 8, DataLedger::Submit);
    for offset in 0..8_u32 {
        write_synced_chunk(&sm, offset, chunk_size, ChunkType::Data);
    }
    let mut orch = make_orchestrator_with_ledger_total(sm.clone(), &config, DataLedger::Submit, 8);
    add_assigned_peer(&mut orch, &config, 74, 9174);

    orch.populate_request_queue_at(Instant::now());
    assert!(orch.hints_idle, "a full pass found no Entropy");

    write_synced_chunk(&sm, 5, chunk_size, ChunkType::Entropy);
    orch.populate_request_queue_at(Instant::now());
    assert!(!orch.hints_idle, "new Entropy resumes the hints");
}

/// Regression: a migrated block whose header predates a term ledger's
/// activation has no entry for that ledger. get_max_chunk_offset must treat
/// that as "no migrated chunks yet" (None), not panic.
/// Devnet incident 2026-06-11: chunk_orchestrator.rs:273 .expect() aborted
/// the genesis node 34 times when the migration depth reached a genesis
/// header that lacked the OneYear/ThirtyDay ledgers.
#[test_log::test(tokio::test)]
async fn term_ledger_orchestrator_handles_block_without_ledger_entry() {
    let tmp_dir = TempDirBuilder::new().with_tracing().build();

    let chunk_size: u64 = 256 * 1024;
    let num_chunks: u64 = 5;
    let node_config = NodeConfig {
        consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
            chunk_size,
            num_chunks_in_partition: num_chunks,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: irys_types::ReplicaCount::new(1),
            entropy_packing_iterations: 1,
            // Canonical chain holds only the mock genesis (length 1), so a
            // depth of 1 makes genesis the most recently migrated block.
            block_migration_depth: 1,
            chain_id: 1,
            ..ConsensusConfig::testing()
        }),
        base_directory: tmp_dir.path().to_path_buf(),
        ..NodeConfig::testing()
    };
    let config = Config::new_with_random_peer_id(node_config);

    // Storage module assigned to the OneYear term ledger, slot 0.
    let pa = PartitionAssignment {
        ledger_id: Some(DataLedger::OneYear.into()),
        slot_index: Some(0),
        miner_address: IrysAddress::from([9_u8; 20]),
        partition_hash: H256::random(),
        packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
    };
    let storage_module_info = StorageModuleInfo {
        id: 0,
        partition_assignment: Some(pa),
        submodules: vec![(
            partition_chunk_offset_ie!(0, num_chunks as u32),
            "chunks".into(),
        )],
    };
    let storage_module =
        Arc::new(StorageModule::new(&storage_module_info, &config).expect("storage module"));

    // Mock genesis carries only Publish + Submit — no OneYear entry, exactly
    // like a block that predates Cascade activation.
    let fake_genesis = irys_testing_utils::new_mock_signed_header();
    assert!(
        fake_genesis
            .data_ledgers
            .iter()
            .all(|dl| dl.ledger_id != u32::from(DataLedger::OneYear)),
        "precondition: mock genesis must not contain a OneYear ledger entry"
    );

    // Configure Cascade so it activates strictly *after* the genesis timestamp.
    // The genesis block then genuinely predates activation, so its missing
    // OneYear ledger is an expected pre-activation gap — the realistic case
    // (not merely "Cascade unconfigured").
    let pre_activation_consensus = {
        let mut consensus = config.consensus.clone();
        consensus.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(
                fake_genesis.timestamp_secs().as_secs() + 1_000_000,
            ),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
        consensus
    };

    let block_tree = BlockTree::new(&fake_genesis, pre_activation_consensus);
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));

    let (service_senders, _receivers) = build_test_service_senders();
    let mock_fetcher = Arc::new(MockChunkFetcher::new(
        u32::from(DataLedger::OneYear) as usize
    ));

    let db = open_test_db(&config);
    let orchestrator = ChunkOrchestrator::new(
        storage_module.clone(),
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard.clone(),
        &service_senders,
        mock_fetcher,
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db.clone(),
    );

    // Before the fix this panics: "should be able to look up data_ledger by id".
    // With Cascade configured but not yet active, the absent OneYear ledger is an
    // expected pre-activation gap, so the orchestrator degrades to None.
    assert_eq!(orchestrator.get_max_chunk_offset(), None);

    // Same scenario through the second lookup site: a block height whose header
    // predates the ledger must yield None, not panic (the mock genesis sits at
    // height 42).
    assert_eq!(
        block_tree_guard.get_total_chunks(fake_genesis.height, DataLedger::OneYear.into()),
        None
    );

    // Defense-in-depth: if Cascade *is* active at the block's timestamp yet the
    // block still lacks the term ledger (a structurally invalid block that block
    // validation would reject), both lookup sites must surface the anomaly in the
    // logs but still degrade to None rather than aborting. Reuse the same mock
    // genesis — which carries no OneYear entry — under a Cascade-active config.
    let cascade = Cascade {
        activation_timestamp: UnixTimestamp::from_secs(1),
        one_year_epoch_length: 365,
        thirty_day_epoch_length: 30,
        annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
    };
    assert!(
        fake_genesis.timestamp_secs() >= cascade.activation_timestamp,
        "precondition: Cascade must be active at the mock genesis timestamp so the \
         anomaly branch (not the pre-activation branch) is exercised"
    );
    let mut cascade_consensus = config.consensus.clone();
    cascade_consensus.hardforks.cascade = Some(cascade.clone());
    let cascade_tree = BlockTree::new(&fake_genesis, cascade_consensus);
    let cascade_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(cascade_tree)));

    // Lookup site 1: block_tree_guard.
    assert_eq!(
        cascade_guard.get_total_chunks(fake_genesis.height, DataLedger::OneYear.into()),
        None
    );

    // Lookup site 2: the orchestrator's get_max_chunk_offset hot path (the
    // original panic site) — must also degrade to None, not abort.
    let cascade_node_config = config
        .node_config
        .clone()
        .with_consensus(|c| c.hardforks.cascade = Some(cascade));
    let anomaly_orchestrator = ChunkOrchestrator::new(
        storage_module,
        Arc::new(RwLock::new(HashMap::new())),
        cascade_guard,
        &service_senders,
        Arc::new(MockChunkFetcher::new(
            u32::from(DataLedger::OneYear) as usize
        )),
        cascade_node_config,
        tokio::runtime::Handle::current(),
        db,
    );
    assert_eq!(anomaly_orchestrator.get_max_chunk_offset(), None);
}
