use super::{DispatchStart, *};
use crate::{
    chunk_fetcher::{ChunkFetchFailureKind, MockChunkFetcher},
    metrics,
    test_helpers::build_test_service_senders,
};
use irys_database::{
    DatabaseProvider, DatabaseProviderTestExt as _, cache_chunk, cache_data_root,
    store_external_ingress_proof_checked,
};
use irys_domain::{BlockTree, ChunkType, StorageModuleInfo};
use irys_testing_utils::{IrysBlockHeaderTestExt as _, TempDirBuilder, utils::tempfile::TempDir};
use irys_types::{
    Config, ConsensusConfig, DataLedger, DataTransaction, DataTransactionLedger, H256,
    IngressProof, IrysAddress, LedgerChunkOffset, LedgerChunkRange, NodeConfig, PeerAddress,
    PeerListItem, TxChunkOffset, UnixTimestamp, hardfork_config::Cascade, irys::IrysSigner,
    ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ie,
    partition_packing::PartitionPacking,
};
use nodit::interval::ii;
use std::sync::atomic::{AtomicU64, Ordering};

const CHUNK_SIZE: usize = 32;

fn off(n: u32) -> PartitionChunkOffset {
    PartitionChunkOffset::from(n)
}

fn addr(byte: u8) -> IrysAddress {
    IrysAddress::from([byte; 20])
}

fn make_pa(
    config: &Config,
    ledger: DataLedger,
    slot: Option<usize>,
    miner: IrysAddress,
) -> PartitionAssignment {
    PartitionAssignment {
        ledger_id: Some(ledger.into()),
        slot_index: slot,
        miner_address: miner,
        partition_hash: H256::random(),
        packing: PartitionPacking::legacy(&config.consensus),
    }
}

fn test_node_config(
    base_directory: std::path::PathBuf,
    num_chunks: u64,
    max_pending_chunk_requests: u64,
) -> NodeConfig {
    let mut node_config = NodeConfig {
        consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: CHUNK_SIZE as u64,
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
    node_config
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

type SubmoduleSpec = Vec<(
    irys_types::Interval<PartitionChunkOffset>,
    std::path::PathBuf,
)>;

fn make_sm(
    config: &Config,
    num_chunks: u64,
    ledger: DataLedger,
    packed: bool,
    submodules: Option<SubmoduleSpec>,
) -> Arc<StorageModule> {
    let info = StorageModuleInfo {
        id: 0,
        partition_assignment: Some(make_pa(config, ledger, Some(0), addr(1))),
        submodules: submodules.unwrap_or_else(|| {
            vec![(
                partition_chunk_offset_ie!(0, num_chunks as u32),
                "chunks".into(),
            )]
        }),
    };
    let sm = Arc::new(StorageModule::new(&info, config).expect("storage module"));
    if packed {
        sm.pack_with_zeros();
    }
    sm
}

fn build_orchestrator(
    sm: Arc<StorageModule>,
    config: &Config,
    ledger: DataLedger,
    total_chunks: Option<u64>,
    db: DatabaseProvider,
) -> (
    ChunkOrchestrator,
    Arc<MockChunkFetcher>,
    tokio::sync::mpsc::UnboundedReceiver<irys_types::Traced<DataSyncServiceMessage>>,
) {
    let mut genesis = irys_testing_utils::new_mock_signed_header();
    if let Some(total) = total_chunks {
        genesis.data_ledgers[ledger].total_chunks = total;
        genesis.test_sign();
    }
    let block_tree = BlockTree::new(&genesis, config.consensus.clone());
    let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
    let (service_senders, receivers) = build_test_service_senders();
    let fetcher = Arc::new(MockChunkFetcher::new(ledger as usize));
    let orch = ChunkOrchestrator::new(
        sm,
        Arc::new(RwLock::new(HashMap::new())),
        block_tree_guard,
        &service_senders,
        fetcher.clone(),
        config.node_config.clone(),
        tokio::runtime::Handle::current(),
        db,
    );
    (orch, fetcher, receivers.data_sync)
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

struct FixtureBuilder {
    num_chunks: u64,
    pending_limit: u64,
    ledger: DataLedger,
    total_chunks: Option<u64>,
    packed: bool,
    submodules: Option<SubmoduleSpec>,
    customize: Option<Box<dyn FnOnce(&mut NodeConfig)>>,
}

impl FixtureBuilder {
    fn new(num_chunks: u64) -> Self {
        Self {
            num_chunks,
            pending_limit: 1_000,
            ledger: DataLedger::Publish,
            total_chunks: None,
            packed: true,
            submodules: None,
            customize: None,
        }
    }

    fn pending_limit(mut self, limit: u64) -> Self {
        self.pending_limit = limit;
        self
    }

    fn ledger(mut self, ledger: DataLedger) -> Self {
        self.ledger = ledger;
        self
    }

    fn total_chunks(mut self, total: u64) -> Self {
        self.total_chunks = Some(total);
        self
    }

    fn unpacked(mut self) -> Self {
        self.packed = false;
        self
    }

    fn submodules(mut self, submodules: SubmoduleSpec) -> Self {
        self.submodules = Some(submodules);
        self
    }

    fn customize_config(mut self, f: impl FnOnce(&mut NodeConfig) + 'static) -> Self {
        self.customize = Some(Box::new(f));
        self
    }

    fn build(self) -> Fixture {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let mut node_config = test_node_config(
            tmp.path().to_path_buf(),
            self.num_chunks,
            self.pending_limit,
        );
        if let Some(f) = self.customize {
            f(&mut node_config);
        }
        let config = Config::new_with_random_peer_id(node_config);
        let sm = make_sm(
            &config,
            self.num_chunks,
            self.ledger,
            self.packed,
            self.submodules,
        );
        let db = open_test_db(&config);
        let (orch, fetcher, rx) = build_orchestrator(
            Arc::clone(&sm),
            &config,
            self.ledger,
            self.total_chunks,
            db.clone(),
        );
        Fixture {
            tmp,
            config,
            sm,
            db,
            orch,
            fetcher,
            rx,
            ledger: self.ledger,
        }
    }
}

struct Fixture {
    tmp: TempDir,
    config: Config,
    sm: Arc<StorageModule>,
    db: DatabaseProvider,
    orch: ChunkOrchestrator,
    fetcher: Arc<MockChunkFetcher>,
    rx: tokio::sync::mpsc::UnboundedReceiver<irys_types::Traced<DataSyncServiceMessage>>,
    ledger: DataLedger,
}

impl Fixture {
    fn new(num_chunks: u64) -> Self {
        FixtureBuilder::new(num_chunks).build()
    }

    fn builder(num_chunks: u64) -> FixtureBuilder {
        FixtureBuilder::new(num_chunks)
    }

    fn restart(&mut self, total_chunks: Option<u64>) {
        let (orch, fetcher, rx) = build_orchestrator(
            Arc::clone(&self.sm),
            &self.config,
            self.ledger,
            total_chunks,
            self.db.clone(),
        );
        self.orch = orch;
        self.fetcher = fetcher;
        self.rx = rx;
    }

    fn add_peer(&mut self, byte: u8, port: u16) -> IrysAddress {
        let assignment = self
            .orch
            .storage_module
            .partition_assignment()
            .expect("assigned storage module");
        self.add_peer_with_assignment(byte, port, assignment)
    }

    fn add_peer_with_assignment(
        &mut self,
        byte: u8,
        port: u16,
        assignment: PartitionAssignment,
    ) -> IrysAddress {
        let address = addr(byte);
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
        let mut manager = PeerBandwidthManager::new(&address, &item, &self.config);
        manager.partition_assignments.push(assignment);
        self.orch
            .active_sync_peers
            .write()
            .unwrap()
            .insert(address, manager);
        self.orch.add_peer(address);
        address
    }

    fn add_other_slot_peer(
        &mut self,
        byte: u8,
        port: u16,
        ledger: DataLedger,
        slot: Option<usize>,
    ) -> IrysAddress {
        let pa = make_pa(&self.config, ledger, slot, addr(byte));
        self.add_peer_with_assignment(byte, port, pa)
    }

    fn attach_real_submit_sm(&mut self, num_chunks: u32) -> Arc<StorageModule> {
        let partition_hash = H256::random();
        let submit_sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 1,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Submit.into()),
                        slot_index: Some(0),
                        miner_address: self.config.node_config.miner_address(),
                        partition_hash,
                        packing: PartitionPacking::legacy(&self.config.consensus),
                    }),
                    submodules: vec![(
                        partition_chunk_offset_ie!(0, num_chunks),
                        "submit_chunks".into(),
                    )],
                },
                &self.config,
            )
            .expect("submit storage module"),
        );
        // Pack Submit with real entropy so `read_durable_bodies` unpacks to the original bytes.
        for offset in 0..num_chunks {
            let mut entropy = Vec::with_capacity(CHUNK_SIZE);
            irys_packing::capacity_single::compute_entropy_chunk(
                self.config.node_config.miner_address(),
                u64::from(offset),
                partition_hash.0,
                self.config.consensus.entropy_packing_iterations,
                CHUNK_SIZE,
                &mut entropy,
                self.config.consensus.chain_id,
            );
            assert!(submit_sm.write_chunk(off(offset), entropy, ChunkType::Entropy));
        }
        submit_sm
            .force_sync_pending_chunks()
            .expect("sync submit entropy");
        self.orch.storage_modules = Arc::new(RwLock::new(vec![
            Arc::clone(&self.sm),
            Arc::clone(&submit_sm),
        ]));
        submit_sm
    }

    /// Track `offset` in `request_state`. A Pending offset also joins the FIFO tail.
    fn insert_request(
        &mut self,
        offset: u32,
        request_state: ChunkRequestState,
        local_cache_miss: bool,
    ) {
        let o = off(offset);
        let pending = matches!(request_state, ChunkRequestState::Pending);
        let delayed = matches!(request_state, ChunkRequestState::Delayed { .. });
        self.orch.chunk_requests.insert(
            o,
            ChunkRequest {
                excluded: HashSet::new(),
                local_cache_miss,
                local_miss_retry_at: None,
                body_in_ingress: false,
                expected_placement: None,
                deferred_peer_retry_at: None,
                request_state,
                attempt_count: u32::from(!pending),
                retry_round: u32::from(delayed),
                ready_since: Instant::now(),
            },
        );
        if pending {
            self.orch.ready_offsets.push_back(o);
        }
    }

    fn insert_pending(&mut self, offset: u32) {
        self.insert_request(offset, ChunkRequestState::Pending, false);
    }

    fn insert_requested(&mut self, offset: u32, peer: IrysAddress) {
        self.insert_request(
            offset,
            ChunkRequestState::Requested(peer, Instant::now()),
            false,
        );
    }

    fn insert_blocked(&mut self, offset: u32, peer: IrysAddress) {
        self.insert_requested(offset, peer);
        self.orch
            .mark_chunk_blocked(off(offset), ChunkBlockReason::MissingDataRootIndex)
            .expect("block");
    }

    /// A retry whose deadline is `now`. The memo is set so the test can see the
    /// new attempt cycle clear it.
    fn insert_due(&mut self, offset: u32, now: Instant) {
        self.insert_request(offset, ChunkRequestState::Delayed { retry_at: now }, true);
    }

    fn fail_offset(&mut self, offset: u32, peer: IrysAddress, kind: ChunkFetchFailureKind) {
        let o = off(offset);
        self.orch.chunk_requests.get_mut(&o).unwrap().request_state =
            ChunkRequestState::Requested(peer, Instant::now());
        self.orch.on_chunk_failed(o, peer, kind).unwrap();
    }

    fn state(&self, offset: u32) -> &ChunkRequestState {
        &self.orch.chunk_requests[&off(offset)].request_state
    }

    fn req(&self, offset: u32) -> &ChunkRequest {
        &self.orch.chunk_requests[&off(offset)]
    }

    fn ready_u32s(&self) -> Vec<u32> {
        self.orch.ready_offsets.iter().map(|o| o.0).collect()
    }

    fn tracked_in(&self, range: std::ops::RangeInclusive<u32>) -> Vec<u32> {
        let mut tracked: Vec<u32> = range
            .filter(|&v| self.orch.chunk_requests.contains_key(&off(v)))
            .collect();
        tracked.sort_unstable();
        tracked
    }

    fn count_state(&self, state: &ChunkRequestState) -> usize {
        self.orch
            .chunk_requests
            .values()
            .filter(|r| &r.request_state == state)
            .count()
    }

    fn peer_accounting(&self, peer: IrysAddress) -> (usize, u32, u32, u64) {
        let managers = self.orch.active_sync_peers.read().unwrap();
        let manager = managers.get(&peer).expect("peer manager");
        (
            manager.stats.active_requests,
            manager.stats.available_concurrency(),
            manager.stats.consecutive_failures,
            manager.stats.total_failures,
        )
    }

    fn start_slot(&self, peer: IrysAddress) {
        self.orch
            .active_sync_peers
            .write()
            .unwrap()
            .get_mut(&peer)
            .unwrap()
            .stats
            .record_request_started();
    }

    fn fill_peer(&self, peer: IrysAddress) {
        while self.peer_accounting(peer).1 > 0 {
            self.start_slot(peer);
        }
    }

    fn set_hint(
        &mut self,
        margin: u32,
        peer: IrysAddress,
        covers: (u32, u32),
        data: Vec<(u32, u32)>,
    ) {
        self.orch.assignee_intervals = AssigneeIntervals::new(margin);
        self.orch
            .assignee_intervals
            .insert_known(peer, covers, data, Instant::now());
    }

    fn signed_tx(&self, num_chunks: u64, fill: u8) -> DataTransaction {
        let data = vec![fill; CHUNK_SIZE * usize::try_from(num_chunks).expect("chunk count")];
        let signer = IrysSigner::random_signer(&self.config.consensus);
        let tx = signer
            .create_transaction(data, H256::zero())
            .expect("transaction");
        signer.sign_transaction(tx).expect("signed transaction")
    }

    async fn recv_local_submit_read(
        &mut self,
    ) -> (usize, H256, Option<usize>, Vec<LocalSubmitReadResult>) {
        loop {
            let (msg, _span) = self
                .rx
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
}

/// Makes `offset` durably `Data` the way the write path does: buffer, then
/// flush + fsync. `is_data_chunk_durable_at` only becomes true after the fsync.
fn store_durable_data(sm: &StorageModule, offset: u32) {
    let o = off(offset);
    assert!(
        !sm.is_data_chunk_durable_at(o),
        "offset must start non-durable"
    );
    sm.write_chunk(o, vec![9_u8; CHUNK_SIZE], ChunkType::Data);
    assert!(
        !sm.is_data_chunk_durable_at(o),
        "a buffered write must not be reported as durable"
    );
    sm.force_sync_pending_chunks().expect("flush");
    assert!(
        sm.is_data_chunk_durable_at(o),
        "an fsynced write must be reported as durable"
    );
}

fn write_synced_chunk(sm: &StorageModule, offset: u32, kind: ChunkType) {
    assert!(
        sm.write_chunk(off(offset), vec![0xD4; CHUNK_SIZE], kind),
        "write at {offset}"
    );
    sm.force_sync_pending_chunks().expect("sync");
}

fn interval_count(sm: &StorageModule) -> usize {
    sm.intervals().read().unwrap().iter().count()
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
    use irys_database::{db_cache::CachedChunk, tables::CachedChunks};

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

fn deposit_tx_to_sm(sm: &StorageModule, tx: &DataTransaction, sync: bool) {
    for chunk in tx.data_chunks().expect("chunks") {
        sm.deposit_data_chunk(&chunk).expect("deposit");
    }
    if sync {
        sm.force_sync_pending_chunks().expect("sync chunks");
    }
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

async fn yield_tasks() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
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

// === Request state transitions & durability lifecycle ===

#[test_log::test(tokio::test)]
async fn request_state_transitions_and_fetch_outcomes() {
    let mut fx = Fixture::new(4);
    let peer = addr(2);

    // Unknown and Pending offsets must reject every Requested-only mark helper.
    for setup_pending in [false, true] {
        if setup_pending {
            fx.insert_pending(0);
        }
        assert!(fx.orch.mark_chunk_awaiting_durability(off(0)).is_err());
        assert!(fx.orch.mark_chunk_already_durable(off(0)).is_err());
        assert!(
            fx.orch
                .mark_chunk_blocked(off(0), ChunkBlockReason::MissingDataRootIndex)
                .is_err()
        );
        assert!(fx.orch.requeue_after_local_write_failure(off(0)).is_err());
    }

    // Fetch success does not imply durable storage (stays Requested).
    fx.insert_requested(1, addr(3));
    fx.orch.on_chunk_fetched(off(1), addr(3)).expect("fetched");
    assert!(
        matches!(fx.state(1), ChunkRequestState::Requested(..)),
        "fetch success must not imply durable store (Completed)"
    );
    fx.orch.chunk_requests.remove(&off(1));

    // Requested accepts each initial local outcome.
    fx.insert_requested(0, peer);
    fx.orch
        .mark_chunk_awaiting_durability(off(0))
        .expect("buffer");
    assert!(
        matches!(fx.state(0), ChunkRequestState::AwaitingDurability(..)),
        "buffered write must wait for durability"
    );
    let m = fx.orch.get_metrics();
    assert_eq!((m.awaiting_durability_requests, m.active_requests), (1, 0));
    store_durable_data(&fx.sm, 0);
    fx.orch
        .reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert_eq!(*fx.state(0), ChunkRequestState::Completed);

    fx.insert_requested(0, peer);
    fx.orch
        .mark_chunk_blocked(off(0), ChunkBlockReason::MissingDataRootIndex)
        .expect("block");
    assert_eq!(
        *fx.state(0),
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );

    fx.insert_requested(0, peer);
    fx.orch
        .requeue_after_local_write_failure(off(0))
        .expect("requeue");
    assert_eq!(*fx.state(0), ChunkRequestState::Pending);
    assert!(
        fx.req(0).excluded.is_empty(),
        "requeue must not blame the delivering peer"
    );
}

#[test_log::test(tokio::test)]
async fn durability_reconcile_promotes_fsynced_respects_pending_writes_and_times_out_stalled() {
    // 1. Durability credit does not leak across offsets; fsync promotes to Completed; re-poll is a no-op.
    let mut fx = Fixture::new(4);
    let peer = addr(8);
    fx.insert_requested(1, peer);
    fx.orch.mark_chunk_awaiting_durability(off(1)).unwrap();

    store_durable_data(&fx.sm, 2);
    fx.orch
        .reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert!(
        matches!(fx.state(1), ChunkRequestState::AwaitingDurability(..)),
        "durability credit must not leak across offsets"
    );

    store_durable_data(&fx.sm, 1);
    fx.orch
        .reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert_eq!(*fx.state(1), ChunkRequestState::Completed);
    fx.orch
        .reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    assert_eq!(*fx.state(1), ChunkRequestState::Completed);

    // 2. Durable storage wins over a zero-timeout stale wait state.
    fx.insert_requested(3, addr(10));
    fx.orch.mark_chunk_awaiting_durability(off(3)).unwrap();
    fx.sm
        .write_chunk(off(3), vec![0xab; CHUNK_SIZE], ChunkType::Data);
    fx.sm.sync_pending_chunks().unwrap();
    assert!(fx.sm.is_data_chunk_durable_at(off(3)));
    fx.orch
        .reconcile_awaiting_durability(Instant::now(), Duration::ZERO);
    assert_eq!(
        *fx.state(3),
        ChunkRequestState::Completed,
        "durable storage must win over a stale wait state"
    );

    // 3. A stalled wait without a pending write stays waiting before timeout, then returns to Pending without peer blame.
    let mut stalled = Fixture::new(4);
    stalled.insert_requested(1, peer);
    stalled.orch.mark_chunk_awaiting_durability(off(1)).unwrap();
    let started = Instant::now();
    stalled
        .orch
        .reconcile_awaiting_durability(started, DURABILITY_WAIT_TIMEOUT);
    assert!(matches!(
        stalled.state(1),
        ChunkRequestState::AwaitingDurability(..)
    ));
    stalled.orch.reconcile_awaiting_durability(
        started + DURABILITY_WAIT_TIMEOUT + Duration::from_secs(1),
        DURABILITY_WAIT_TIMEOUT,
    );
    assert_eq!(
        *stalled.state(1),
        ChunkRequestState::Pending,
        "a write that never became durable must be re-fetchable"
    );
    assert!(
        stalled.req(1).excluded.is_empty(),
        "a stalled local write must not blame the delivering peer"
    );
    assert_eq!(stalled.orch.get_metrics().awaiting_durability_requests, 0);

    // Zero timeout also returns an unbuffered wait to Pending immediately.
    stalled.insert_requested(2, addr(9));
    stalled.orch.mark_chunk_awaiting_durability(off(2)).unwrap();
    assert_eq!(stalled.orch.get_metrics().awaiting_durability_requests, 1);
    stalled
        .orch
        .reconcile_awaiting_durability(Instant::now(), Duration::ZERO);
    assert_eq!(
        *stalled.state(2),
        ChunkRequestState::Pending,
        "a stalled durability wait must not park data sync forever"
    );
    assert_eq!(stalled.orch.get_metrics().awaiting_durability_requests, 0);

    // 4. Slow flush: while the module still holds the buffered write, wait past
    // DURABILITY_WAIT_TIMEOUT until DURABILITY_PENDING_LIMIT elapses.
    let mut slow = Fixture::new(4);
    slow.insert_requested(1, peer);
    slow.orch.mark_chunk_awaiting_durability(off(1)).unwrap();
    slow.sm
        .write_chunk(off(1), vec![9_u8; CHUNK_SIZE], ChunkType::Data);
    assert!(
        slow.sm.is_data_write_pending_at(off(1)),
        "buffered, not flushed"
    );
    let started = Instant::now();
    slow.orch.reconcile_awaiting_durability(
        started + DURABILITY_WAIT_TIMEOUT + Duration::from_secs(1),
        DURABILITY_WAIT_TIMEOUT,
    );
    assert!(
        matches!(slow.state(1), ChunkRequestState::AwaitingDurability(..)),
        "the write is still pending: fetching again would add nothing"
    );
    assert!(!slow.orch.ready_offsets.contains(&off(1)));
    slow.orch.reconcile_awaiting_durability(
        started + DURABILITY_PENDING_LIMIT + Duration::from_secs(1),
        DURABILITY_WAIT_TIMEOUT,
    );
    assert_eq!(
        *slow.state(1),
        ChunkRequestState::Pending,
        "past the pending limit the chunk is fetched again"
    );
}

// === Blocked state, unblock policies, probe cursor rotation & blocked caps ===

#[test_log::test(tokio::test)]
async fn blocked_lifecycle_budget_and_metric_label() {
    assert_eq!(
        ChunkBlockReason::MissingDataRootIndex.as_metric_label(),
        "missing_data_root_index"
    );

    // 1. Blocked retained while Entropy, dropped once Data.
    let mut fx = Fixture::new(4);
    fx.insert_blocked(0, addr(4));
    fx.orch.populate_request_queue();
    assert_eq!(
        *fx.state(0),
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
        "Blocked must stay while offset is Entropy"
    );
    write_synced_chunk(&fx.sm, 0, ChunkType::Data);
    assert!(matches!(
        fx.sm.get_chunk_type(&off(0)),
        Some(ChunkType::Data)
    ));
    fx.orch.populate_request_queue();
    assert!(
        !fx.orch.chunk_requests.contains_key(&off(0)),
        "Blocked must drop once offset is Data"
    );

    // 2. Blocked offsets are excluded from pending budget and dispatch selection.
    let mut budget = Fixture::new(4);
    for i in 0..3_u32 {
        budget.insert_blocked(i, addr(5));
    }
    let m = budget.orch.get_metrics();
    assert_eq!(
        (m.blocked_requests, m.pending_requests, m.active_requests),
        (3, 0, 0)
    );
    assert_eq!(budget.count_state(&ChunkRequestState::Pending), 0);
    budget.insert_pending(3);
    let m = budget.orch.get_metrics();
    assert_eq!((m.pending_requests, m.blocked_requests), (1, 3));

    // 3. Unblock requeues only MissingDataRootIndex Blocked (leaving Pending/Completed/Requested intact) and is idempotent.
    let mut selective = Fixture::new(4);
    let peer = addr(6);
    selective.insert_blocked(0, peer);
    selective.insert_pending(1);
    selective.insert_requested(2, peer);
    selective
        .orch
        .mark_chunk_awaiting_durability(off(2))
        .unwrap();
    store_durable_data(&selective.sm, 2);
    selective
        .orch
        .reconcile_awaiting_durability(Instant::now(), DURABILITY_WAIT_TIMEOUT);
    selective.insert_requested(3, peer);

    assert_eq!(
        selective.orch.unblock_missing_data_root_index(usize::MAX),
        1,
        "only MissingDataRootIndex Blocked should unblock"
    );
    assert_eq!(*selective.state(0), ChunkRequestState::Pending);
    assert_eq!(*selective.state(1), ChunkRequestState::Pending);
    assert_eq!(*selective.state(2), ChunkRequestState::Completed);
    assert!(matches!(
        selective.state(3),
        ChunkRequestState::Requested(..)
    ));
    assert_eq!(
        selective.orch.unblock_missing_data_root_index(usize::MAX),
        0
    );
}

#[test_log::test(tokio::test)]
async fn unblock_ordering_caps_readiness_and_probe_cursor_rotation() {
    let blocked = ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex);
    let peer = addr(7);

    // 1. Cap=0 leaves all Blocked; cap=2 on {5, 1, 3} picks lowest offsets (1, 3), leaving 5 Blocked.
    let mut fx = Fixture::new(8);
    for i in [5_u32, 1, 3] {
        fx.insert_blocked(i, peer);
    }
    assert_eq!(fx.orch.unblock_missing_data_root_index(0), 0);
    assert_eq!(fx.count_state(&blocked), 3);
    assert_eq!(fx.orch.unblock_missing_data_root_index(2), 2);
    assert_eq!(*fx.state(1), ChunkRequestState::Pending);
    assert_eq!(*fx.state(3), ChunkRequestState::Pending);
    assert_eq!(*fx.state(5), blocked);
    assert_eq!(fx.count_state(&ChunkRequestState::Pending), 2);
    assert_eq!(fx.count_state(&blocked), 1);

    // 2. `unblock_where` skips unready offsets (even ready out of 0..4).
    let mut ready_gate = Fixture::new(8);
    for i in 0..4_u32 {
        ready_gate.insert_blocked(i, peer);
    }
    assert_eq!(
        ready_gate
            .orch
            .unblock_missing_data_root_index_where(10, 10, |o| *o % 2 == 0),
        2
    );
    assert_eq!(*ready_gate.state(0), ChunkRequestState::Pending);
    assert_eq!(*ready_gate.state(1), blocked);
    assert_eq!(*ready_gate.state(2), ChunkRequestState::Pending);
    assert_eq!(*ready_gate.state(3), blocked);

    // 3. Cap applies only to ready offsets: max=1 with ready={0, 2} unblocks only 0.
    let mut ready_cap = Fixture::new(8);
    for i in 0..3_u32 {
        ready_cap.insert_blocked(i, peer);
    }
    assert_eq!(
        ready_cap
            .orch
            .unblock_missing_data_root_index_where(1, 10, |o| *o != 1),
        1
    );
    assert_eq!(*ready_cap.state(0), ChunkRequestState::Pending);
    assert_eq!(*ready_cap.state(1), blocked);
    assert_eq!(*ready_cap.state(2), blocked);

    // 4. Probe budget stops after `max_probes` even with free slots remaining.
    let mut probe_cap = Fixture::new(16);
    for i in 0..10_u32 {
        probe_cap.insert_blocked(i, peer);
    }
    assert_eq!(
        probe_cap
            .orch
            .unblock_missing_data_root_index_where(3, 3, |o| *o == 5),
        0,
        "probe budget exhausted before the ready offset"
    );
    assert_eq!(probe_cap.count_state(&blocked), 10);
    assert_eq!(
        probe_cap
            .orch
            .unblock_missing_data_root_index_where(3, 6, |o| *o == 5),
        1
    );
    assert_eq!(*probe_cap.state(5), ChunkRequestState::Pending);

    // 5. Rotating `rearm_probe_cursor` advances past an unready prefix across ticks and wraps.
    let mut rotate = Fixture::new(16);
    for i in 0..10_u32 {
        rotate.insert_blocked(i, peer);
    }
    // Ticks 1..3 probe 0..3, 3..6, 6..9 -> unblocks 7 on tick 3.
    assert_eq!(
        rotate
            .orch
            .unblock_missing_data_root_index_where(3, 3, |o| *o == 7),
        0
    );
    assert_eq!(
        rotate
            .orch
            .unblock_missing_data_root_index_where(3, 3, |o| *o == 7),
        0
    );
    assert_eq!(
        rotate
            .orch
            .unblock_missing_data_root_index_where(3, 3, |o| *o == 7),
        1
    );
    assert_eq!(*rotate.state(7), ChunkRequestState::Pending);
    // Tick 4 wraps 9 -> 0 -> 1 and unblocks offset 1 once ready.
    assert_eq!(
        rotate
            .orch
            .unblock_missing_data_root_index_where(3, 3, |o| *o == 1),
        1
    );
    assert_eq!(*rotate.state(1), ChunkRequestState::Pending);
}

/// Missing-index blocks stay bounded to 4 pending budgets; term ledgers also retain the write head.
#[rstest::rstest]
#[case::publish(DataLedger::Publish, 64, 32, 0, None, Some(31))]
#[case::submit_keeps_frontier(DataLedger::Submit, 16, 16, 0, Some(15), None)]
#[tokio::test]
async fn blocked_cap_bounds_retained_set_and_preserves_term_write_head(
    #[case] ledger: DataLedger,
    #[case] num_chunks: u64,
    #[case] count: u32,
    #[case] must_keep_low: u32,
    #[case] must_keep_frontier: Option<u32>,
    #[case] must_drop_high: Option<u32>,
) {
    let mut fx = Fixture::builder(num_chunks)
        .ledger(ledger)
        .pending_limit(2)
        .total_chunks(num_chunks)
        .build();
    let peer = addr(4);
    for offset in 0..count {
        fx.insert_blocked(offset, peer);
    }

    assert_eq!(
        fx.count_state(&ChunkRequestState::Blocked(
            ChunkBlockReason::MissingDataRootIndex
        )),
        8,
        "2 pending slots * 4 blocked budgets"
    );
    assert!(fx.orch.chunk_requests.contains_key(&off(must_keep_low)));
    if let Some(frontier) = must_keep_frontier {
        assert!(fx.orch.chunk_requests.contains_key(&off(frontier)));
    }
    if let Some(dropped) = must_drop_high {
        assert!(
            !fx.orch.chunk_requests.contains_key(&off(dropped)),
            "offsets past the blocked budget are rediscovered from the interval map"
        );
    }
}

// === Failure handling, peer rotation, delayed backoff & queue ordering ===

#[test_log::test(tokio::test)]
async fn failure_modes_peer_rotation_and_delayed_rearm() {
    // 1. NotFound rotates peer without global health penalty and yields to already-ready FIFO work.
    let mut fx = Fixture::new(8);
    let peer_a = fx.add_peer(21, 9021);
    let peer_b = fx.add_peer(22, 9022);
    fx.insert_pending(6);
    fx.insert_pending(7);
    fx.insert_requested(0, peer_a);
    fx.start_slot(peer_a);

    fx.orch
        .on_chunk_failed(off(0), peer_a, ChunkFetchFailureKind::NotFound)
        .unwrap();
    assert_eq!(
        fx.ready_u32s(),
        vec![6, 7, 0],
        "a failed sparse-prefix offset must yield to every offset already ready"
    );
    assert_eq!(*fx.state(0), ChunkRequestState::Pending);
    assert!(fx.req(0).excluded.contains(&peer_a));
    assert!(!fx.req(0).excluded.contains(&peer_b));
    assert_eq!(
        fx.orch.find_best_peer(|p| !fx.req(0).excluded.contains(p)),
        Some(peer_b)
    );
    let (active, _, _, total_failures) = fx.peer_accounting(peer_a);
    assert_eq!((active, total_failures), (0, 0));

    // 2. Exhausting all peers moves the offset to Delayed, holds until retry_at, then rearms at tail.
    fx.fail_offset(0, peer_b, ChunkFetchFailureKind::NotFound);
    let retry_at = match *fx.state(0) {
        ChunkRequestState::Delayed { retry_at } => retry_at,
        ref state => panic!("expected first delayed retry, got {state:?}"),
    };
    assert_eq!(fx.req(0).retry_round, 1);
    assert_eq!(fx.req(0).excluded.len(), 2);
    fx.orch.populate_request_queue_at(
        retry_at
            .checked_sub(Duration::from_millis(1))
            .expect("retry deadline is at least one second in the future"),
    );
    assert!(matches!(fx.state(0), ChunkRequestState::Delayed { .. }));
    fx.orch.populate_request_queue_at(retry_at);
    assert_eq!(*fx.state(0), ChunkRequestState::Pending);
    assert!(fx.req(0).excluded.is_empty());
    assert_eq!(fx.orch.ready_offsets.back(), Some(&off(0)));

    // 3. Transport failure releases concurrency and penalizes peer health.
    let mut transport = Fixture::new(4);
    let peer = transport.add_peer(33, 9033);
    transport.insert_requested(0, peer);
    transport.start_slot(peer);
    transport
        .orch
        .on_chunk_failed(off(0), peer, ChunkFetchFailureKind::Transport)
        .unwrap();
    let (active, _, _, total_failures) = transport.peer_accounting(peer);
    assert_eq!((active, total_failures), (0, 1));

    // 4. Production-shaped Submit sparse prefix yields to large transaction range.
    let mut sparse = Fixture::builder(8).ledger(DataLedger::Submit).build();
    let peer = sparse.add_peer(61, 9061);
    for v in 0..11_u32 {
        sparse.insert_requested(v, peer);
        sparse
            .orch
            .on_chunk_failed(off(v), peer, ChunkFetchFailureKind::NotFound)
            .unwrap();
    }
    for v in 168_586..=174_797_u32 {
        sparse.insert_pending(v);
    }
    assert_eq!(sparse.orch.ready_offsets.front(), Some(&off(168_586)));
    assert_eq!(sparse.orch.ready_offsets.back(), Some(&off(174_797)));
    assert_eq!(sparse.orch.ready_offsets.len(), 6_212);
    assert_eq!(sparse.orch.get_metrics().delayed_requests, 11);
}

#[test_log::test(tokio::test)]
async fn delayed_budget_trimming_discovery_and_restart_recovery() {
    // 1. Trimming delayed retry metadata drops the soonest deadline and retains the longest backoff.
    let mut trim = Fixture::builder(8).pending_limit(2).build();
    let now = Instant::now();
    for v in 0..3_u32 {
        trim.insert_request(
            v,
            ChunkRequestState::Delayed {
                retry_at: now + Duration::from_secs(u64::from(v) + 1),
            },
            false,
        );
    }
    trim.orch.trim_delayed_requests();
    assert_eq!(
        trim.orch
            .chunk_requests
            .values()
            .filter(|r| matches!(r.request_state, ChunkRequestState::Delayed { .. }))
            .count(),
        2
    );
    assert!(
        !trim.orch.chunk_requests.contains_key(&off(0)),
        "the soonest retry has the least suppression left and returns to Entropy reconciliation"
    );
    assert!(
        trim.orch.chunk_requests.contains_key(&off(2)),
        "the longest remaining backoff must be retained"
    );

    // 2. Delayed prefix frees hot discovery budget for later entropy.
    let mut disc = Fixture::builder(8).pending_limit(2).total_chunks(8).build();
    let peer = disc.add_peer(71, 9071);
    disc.orch.populate_request_queue();
    assert_eq!(disc.tracked_in(0..=1), vec![0, 1]);
    for v in 0..2_u32 {
        disc.fail_offset(v, peer, ChunkFetchFailureKind::NotFound);
    }
    disc.orch.populate_request_queue();
    assert_eq!(
        disc.tracked_in(2..=3),
        vec![2, 3],
        "delayed sparse-prefix work must not consume the hot discovery budget"
    );
    assert_eq!(disc.orch.scan_cursor, 4);

    // 3. Restart drops scheduler metadata and recovers from durable storage + entropy intervals.
    let mut fx = Fixture::builder(8).pending_limit(2).total_chunks(8).build();
    let peer = fx.add_peer(81, 9081);
    fx.orch.populate_request_queue();
    store_durable_data(&fx.sm, 0);
    fx.fail_offset(1, peer, ChunkFetchFailureKind::NotFound);
    assert!(matches!(fx.state(1), ChunkRequestState::Delayed { .. }));

    fx.restart(Some(8));
    fx.orch.populate_request_queue();
    assert!(
        !fx.orch.chunk_requests.contains_key(&off(0)),
        "durably stored data must remain complete without scheduler metadata"
    );
    assert_eq!(fx.tracked_in(1..=2), vec![1, 2]);
}

/// Retry backoff is exponential, jittered, capped, spreads distinct runs, and keeps each run together.
#[test]
fn retry_backoff_exponential_jittered_capped_and_run_grouped() {
    const BUCKET: u32 = 16;
    let delay = |value: u32, round: u32| {
        ChunkOrchestrator::retry_delay(off(value), round, u64::from(BUCKET))
    };

    let delays: Vec<_> = (1..=8).map(|r| delay(17, r)).collect();
    assert!(delays.windows(2).all(|p| p[1] >= p[0]));
    assert!(delays[0] >= RETRY_BACKOFF_INITIAL);
    let capped = *delays.last().unwrap();
    assert!(
        capped >= RETRY_BACKOFF_MAX * 3 / 4 && capped <= RETRY_BACKOFF_MAX,
        "the backoff reaches the capped tier: {capped:?}"
    );

    let per_run: HashSet<_> = (0..64_u32).map(|run| delay(run * BUCKET, 8)).collect();
    assert!(per_run.iter().all(|d| *d <= RETRY_BACKOFF_MAX));
    assert!(per_run.iter().all(|d| *d >= RETRY_BACKOFF_MAX * 3 / 4));
    assert!(
        per_run.len() > 32,
        "capped runs must not share one deadline: {per_run:?}"
    );
    for round in 1..=8 {
        let run: HashSet<_> = (BUCKET * 5..BUCKET * 6).map(|v| delay(v, round)).collect();
        assert_eq!(run.len(), 1, "round {round}: one run, one deadline");
    }
}

/// Due retries queue in scan order, clear `local_cache_miss`, and take at most half of free hot slots.
#[rstest::rstest]
#[case::publish(DataLedger::Publish, vec![1, 2, 3, 4, 5])]
#[case::term_ledger(DataLedger::Submit, vec![5, 4, 3, 2, 1])]
#[tokio::test]
async fn due_retries_scan_order_and_half_budget_wave(
    #[case] ledger: DataLedger,
    #[case] expected: Vec<u32>,
) {
    // 1. No migrated chunks -> promotes due retries in scan order without scanning.
    let mut fx = Fixture::builder(8).ledger(ledger).total_chunks(0).build();
    let now = Instant::now();
    for v in [3_u32, 1, 5, 2, 4] {
        fx.insert_due(v, now);
    }
    fx.orch.populate_request_queue_at(now);
    assert_eq!(fx.ready_u32s(), expected);
    assert!(
        fx.orch.chunk_requests.values().all(|r| !r.local_cache_miss),
        "a new attempt cycle reads the cache again"
    );

    // 2. Half-budget wave cap (Publish): 10 due retries take 4 of 8 slots, scan fills the other 4.
    if ledger == DataLedger::Publish {
        let mut wave = Fixture::builder(32)
            .pending_limit(8)
            .total_chunks(32)
            .build();
        let now = Instant::now();
        for v in 0..10_u32 {
            wave.insert_due(v, now);
        }
        wave.orch.populate_request_queue_at(now);
        let retried: Vec<u32> = (0..10_u32)
            .filter(|&v| matches!(wave.state(v), ChunkRequestState::Pending))
            .collect();
        assert_eq!(
            retried,
            vec![0, 1, 2, 3],
            "half of 8 free slots, in scan order"
        );
        assert_eq!(wave.count_state(&ChunkRequestState::Pending), 8);
        assert!(
            !wave.tracked_in(10..=31).is_empty(),
            "the scan queued entropy past the retry wave"
        );
        assert!(matches!(wave.state(4), ChunkRequestState::Delayed { .. }));
    }
}

#[test_log::test(tokio::test)]
async fn peer_disconnect_and_disappearance_requeue_order() {
    // 1. Disconnected peer's in-flight offsets requeue in scan order.
    let mut fx = Fixture::new(16);
    let gone = fx.add_peer(61, 9161);
    fx.add_peer(62, 9162);
    for v in [9_u32, 3, 12, 5, 7, 4] {
        fx.insert_requested(v, gone);
    }
    fx.orch.remove_peer(gone);
    assert_eq!(
        fx.ready_u32s(),
        vec![3, 4, 5, 7, 9, 12],
        "Publish scans low to high"
    );

    // 2. Selected peer disappearing before dispatch restores offset to ready front.
    let mut vanish = Fixture::new(4);
    let peer = vanish.add_peer(52, 9052);
    vanish.insert_pending(0);
    vanish.orch.ready_offsets.clear();
    vanish.orch.active_sync_peers.write().unwrap().remove(&peer);
    assert_eq!(
        vanish.orch.dispatch_chunk_request(off(0), peer),
        DispatchStart::Skip
    );
    assert_eq!(*vanish.state(0), ChunkRequestState::Pending);
    assert_eq!(vanish.orch.ready_offsets.front(), Some(&off(0)));
}

// === Scan direction, interval budgets & fragmentation ===

#[test_log::test(tokio::test)]
async fn scan_direction_publish_forward_and_term_reverse_from_frontier() {
    // Forward scan_ranges visits offset 0 once.
    assert_eq!(scan_ranges(0, 7, false), [(0, 7), (1, 0)]);
    assert_eq!(scan_ranges(1, 7, false), [(1, 7), (0, 0)]);
    assert_eq!(scan_ranges(5, 7, false), [(5, 7), (0, 4)]);

    // Publish 1-slot hot budget walks from slot start (0), not write head (7).
    let mut publish = Fixture::builder(8).pending_limit(1).total_chunks(8).build();
    publish.orch.populate_request_queue();
    assert_eq!(publish.orch.ready_offsets.front(), Some(&off(0)));
    assert!(!publish.orch.chunk_requests.contains_key(&off(7)));

    // Term ledger 1-slot hot budget with durable prefix queues write head (7) before frontier-1 (6).
    let mut head_first = Fixture::builder(8)
        .ledger(DataLedger::Submit)
        .pending_limit(1)
        .total_chunks(8)
        .build();
    for v in 0..6_u32 {
        store_durable_data(&head_first.sm, v);
    }
    head_first.orch.populate_request_queue();
    assert_eq!(head_first.orch.ready_offsets.front(), Some(&off(7)));
    assert!(head_first.orch.chunk_requests.contains_key(&off(7)));
    assert!(!head_first.orch.chunk_requests.contains_key(&off(6)));

    // Term ledger 2-slot reverse walk scans 7,6 first, then after delaying them continues to 5,4 (not 0).
    let mut reverse = Fixture::builder(8)
        .ledger(DataLedger::Submit)
        .pending_limit(2)
        .total_chunks(8)
        .build();
    let peer = reverse.add_peer(91, 9091);
    reverse.orch.populate_request_queue();
    assert_eq!(reverse.ready_u32s(), vec![7, 6]);
    assert!(!reverse.orch.chunk_requests.contains_key(&off(0)));
    for v in [7_u32, 6] {
        reverse.fail_offset(v, peer, ChunkFetchFailureKind::NotFound);
    }
    reverse.orch.populate_request_queue();
    assert_eq!(reverse.tracked_in(4..=5), vec![4, 5]);
    assert!(!reverse.orch.chunk_requests.contains_key(&off(0)));
}

#[test_log::test(tokio::test)]
async fn entropy_scan_interval_budgets_fragmentation_and_clipping() {
    // 1. Interval budget is the visit budget in both directions.
    let fx = Fixture::builder(32).pending_limit(1).unpacked().build();
    {
        let mut intervals = fx.sm.intervals().write().unwrap();
        for offset in 0..32_u32 {
            let kind = if offset % 2 == 0 {
                ChunkType::Data
            } else {
                ChunkType::Uninitialized
            };
            StorageModule::cut_then_insert_interval_if_touching(&mut intervals, off(offset), kind);
        }
    }
    assert!(interval_count(&fx.sm) > 2);
    for reverse in [false, true] {
        let before = fx.sm.interval_visit_count();
        let scan = entropy_scan_runs(&fx.sm, 0, 31, reverse, 2);
        assert!(scan.interval_budget_spent);
        assert_eq!(fx.sm.interval_visit_count() - before, 2);
    }

    // 2. Publish scan bounds non-entropy fragments, advances cursor, and reaches tail across ticks.
    let mut pub_frag = Fixture::builder(24)
        .pending_limit(1)
        .total_chunks(24)
        .unpacked()
        .build();
    for offset in (0..23_u32).step_by(2) {
        write_synced_chunk(&pub_frag.sm, offset, ChunkType::Data);
    }
    write_synced_chunk(&pub_frag.sm, 23, ChunkType::Entropy);
    assert!(interval_count(&pub_frag.sm) > 4);
    pub_frag.orch.populate_request_queue();
    assert!(!pub_frag.orch.chunk_requests.contains_key(&off(23)));
    assert_eq!(pub_frag.orch.scan_cursor, 4);
    for tick in 1..30_u32 {
        let before = pub_frag.orch.scan_cursor;
        pub_frag.orch.populate_request_queue();
        if pub_frag.orch.chunk_requests.contains_key(&off(23)) {
            break;
        }
        assert_ne!(pub_frag.orch.scan_cursor, before);
        assert!(tick < 29, "publish scan did not reach offset 23");
    }

    // 3. One Uninitialized span is one visit; entropy past it fits in the same tick.
    let mut one_span = Fixture::builder(24)
        .pending_limit(1)
        .total_chunks(24)
        .unpacked()
        .build();
    write_synced_chunk(&one_span.sm, 23, ChunkType::Entropy);
    assert!(interval_count(&one_span.sm) <= 4);
    one_span.orch.populate_request_queue();
    assert!(one_span.orch.chunk_requests.contains_key(&off(23)));

    // 4. Chunk-budget clip inside one Entropy interval leaves cursor at next offset.
    let mut clipped = Fixture::builder(24)
        .pending_limit(1)
        .total_chunks(24)
        .build();
    let entropy = clipped.sm.get_intervals(ChunkType::Entropy);
    assert_eq!(entropy.len(), 1);
    let far_end = entropy[0].end().0;
    assert!(far_end > 4);
    let scan = entropy_scan_runs(&clipped.sm, 0, far_end, false, 4);
    assert_eq!(scan.runs, vec![(0, 3)]);
    assert_eq!(scan.visited_edge, Some(far_end));
    assert!(!scan.interval_budget_spent);
    let (mut probes, mut to_add, mut found) = (0_usize, 100_usize, false);
    assert!(!clipped.orch.consume_entropy_scan(
        &[],
        0,
        far_end,
        false,
        4,
        far_end,
        Instant::now(),
        &mut probes,
        100,
        &mut to_add,
        &mut found,
    ));
    assert_eq!(clipped.orch.scan_cursor, 4);
    assert_eq!(clipped.tracked_in(0..=4), vec![0, 1, 2, 3]);

    // 5. Term ledger reverse scan bounds high fragments, advancing downward to offset 0.
    let mut term_frag = Fixture::builder(24)
        .ledger(DataLedger::Submit)
        .pending_limit(1)
        .total_chunks(24)
        .unpacked()
        .build();
    write_synced_chunk(&term_frag.sm, 0, ChunkType::Entropy);
    for offset in [16_u32, 18, 20, 22] {
        write_synced_chunk(&term_frag.sm, offset, ChunkType::Data);
    }
    assert_ne!(
        term_frag.sm.get_chunk_type(&off(23)),
        Some(ChunkType::Entropy)
    );
    assert!(interval_count(&term_frag.sm) > 4);
    term_frag.orch.populate_request_queue();
    assert!(!term_frag.orch.chunk_requests.contains_key(&off(0)));
    assert_eq!(term_frag.orch.scan_cursor, 19);
    for tick in 1..30_u32 {
        let before = term_frag.orch.scan_cursor;
        term_frag.orch.populate_request_queue();
        if term_frag.orch.chunk_requests.contains_key(&off(0)) {
            break;
        }
        assert_ne!(term_frag.orch.scan_cursor, before);
        assert!(tick < 29, "reverse scan did not reach offset 0");
    }
}

/// A module with peers never scans entropy intervals; without peers, checks are throttled.
#[test_log::test(tokio::test)]
async fn entropy_peer_check_skips_with_peers_and_throttles_without() {
    super::reset_entropy_fingerprint_calls();
    let mut with_peers = Fixture::new(4);
    with_peers.add_peer(7, 19107);
    assert!(!with_peers.orch.note_new_entropy_without_peers());
    assert!(!with_peers.orch.entropy_peer_checked());
    assert_eq!(super::entropy_fingerprint_calls(), 0);

    let mut peerless = Fixture::new(4);
    assert!(
        peerless.orch.note_new_entropy_without_peers(),
        "packed entropy is new"
    );
    assert_eq!(super::entropy_fingerprint_calls(), 1);
    assert!(
        !peerless.orch.note_new_entropy_without_peers(),
        "a second check inside the throttle window does not resync"
    );
    assert_eq!(super::entropy_fingerprint_calls(), 1);
}

/// Rebuild of every fragmented interval on a tick is the cost that stalled
/// data sync after a crash. The tick may visit only its probe budget.
#[test_log::test(tokio::test)]
async fn fragmented_entropy_tick_does_not_rebuild_every_interval() {
    const FRAGMENTS: u32 = 100_000;
    let num_chunks = u64::from(FRAGMENTS) * 2;
    // Do not pack: `pack_with_zeros` syncs every chunk in the partition.
    let mut fx = Fixture::builder(num_chunks)
        .total_chunks(num_chunks)
        .unpacked()
        .build();
    {
        let mut intervals = fx.sm.intervals().write().unwrap();
        let covered: Vec<_> = intervals.iter().map(|(interval, _)| *interval).collect();
        for interval in covered {
            let _ = intervals.cut(interval);
        }
        for index in 0..FRAGMENTS {
            let o = off(index * 2);
            intervals
                .insert_strict(ii(o, o), ChunkType::Entropy)
                .expect("disjoint entropy point");
        }
    }

    let _ = fx.sm.get_intervals(ChunkType::Entropy);
    let started = Instant::now();
    let rebuilt = fx.sm.get_intervals(ChunkType::Entropy);
    let rebuild = started.elapsed();
    assert_eq!(rebuilt.len(), usize::try_from(FRAGMENTS).unwrap());

    let started = Instant::now();
    assert!(
        fx.orch.note_new_entropy_without_peers(),
        "the first peerless check must see the fragments"
    );
    let note = started.elapsed();

    let started = Instant::now();
    fx.orch.prepare_tick();
    let tick = started.elapsed();

    eprintln!(
        "scale_intervals fragments={FRAGMENTS} rebuild={rebuild:?} note_new_entropy={note:?} prepare_tick={tick:?} queued={}",
        fx.orch.chunk_requests.len()
    );
    assert!(
        fx.orch.chunk_requests.len() <= 1_000,
        "a tick enqueues at most the pending budget, not every fragment"
    );
}

// === Local cache hits, runs, misses, restart, tick caps & Submit replica fallback ===

#[test_log::test(tokio::test)]
async fn local_cache_hits_and_batched_runs() {
    // 1. Single hit with peer writes without a peer or commitment request.
    let mut hit = Fixture::new(4);
    let tx = hit.signed_tx(1, 7);
    index_tx_at(&hit.sm, &tx, 0, 0);
    cache_bodies_at(&hit.db, &tx, &[0]);
    hit.add_peer(11, 9111);
    hit.insert_pending(0);
    let before = metrics::test_fetch_by_source_count("local_cache", "success");
    assert!(hit.orch.dispatch_next());
    yield_tasks().await;
    assert!(hit.fetcher.request_log.read().unwrap().is_empty());
    assert!(
        hit.fetcher
            .commitment_request_log
            .read()
            .unwrap()
            .is_empty()
    );
    assert!(hit.sm.is_data_write_pending_at(off(0)));
    assert!(matches!(
        hit.state(0),
        ChunkRequestState::AwaitingDurability(_)
    ));
    assert!(!hit.req(0).local_cache_miss);
    assert!(metrics::test_fetch_by_source_count("local_cache", "success") > before);

    // 2. Single hit with no peer connected reaches durable storage.
    let mut peerless = Fixture::new(4);
    let tx = peerless.signed_tx(1, 7);
    index_tx_at(&peerless.sm, &tx, 0, 0);
    cache_bodies_at(&peerless.db, &tx, &[0]);
    peerless.insert_pending(0);
    assert!(peerless.orch.dispatch_next());
    assert!(peerless.fetcher.request_log.read().unwrap().is_empty());
    assert!(peerless.sm.is_data_write_pending_at(off(0)));
    peerless.sm.force_sync_pending_chunks().expect("flush");
    assert_eq!(peerless.sm.get_chunk_type(&off(0)), Some(ChunkType::Data));
    assert!(peerless.sm.is_data_chunk_durable_at(off(0)));

    // 3. Ascending contiguous run writes hits around a middle hole.
    let mut asc = Fixture::new(4);
    let tx = asc.signed_tx(3, 7);
    index_tx_at(&asc.sm, &tx, 0, 2);
    cache_bodies_at(&asc.db, &tx, &[0, 2]);
    asc.add_peer(12, 9112);
    for v in 0..3_u32 {
        asc.insert_pending(v);
    }
    let before = metrics::test_fetch_by_source_count("local_cache", "success");
    assert!(asc.orch.dispatch_next());
    yield_tasks().await;
    assert!(asc.fetcher.request_log.read().unwrap().is_empty());
    assert!(asc.sm.is_data_write_pending_at(off(0)));
    assert!(!asc.sm.is_data_write_pending_at(off(1)));
    assert!(asc.sm.is_data_write_pending_at(off(2)));
    assert!(asc.req(1).local_cache_miss);
    assert_eq!(asc.orch.ready_offsets.front(), Some(&off(1)));
    assert!(metrics::test_fetch_by_source_count("local_cache", "success") >= before + 2);

    // 4. Descending run (high to low) forms one cache lookup and preserves per-offset placement.
    let mut desc = Fixture::new(4);
    let tx = desc.signed_tx(3, 7);
    index_tx_at(&desc.sm, &tx, 0, 2);
    cache_bodies_at(&desc.db, &tx, &[1, 2]);
    desc.add_peer(13, 9113);
    for v in [2_u32, 1, 0] {
        desc.insert_pending(v);
    }
    assert!(desc.orch.dispatch_next());
    yield_tasks().await;
    assert_eq!(desc.orch.cache_lookups_this_tick, 1);
    assert!(desc.fetcher.request_log.read().unwrap().is_empty());
    assert!(desc.sm.is_data_write_pending_at(off(2)));
    assert!(desc.sm.is_data_write_pending_at(off(1)));
    assert!(!desc.sm.is_data_write_pending_at(off(0)));
    assert!(desc.req(0).local_cache_miss);
    assert_eq!(desc.orch.ready_offsets.front(), Some(&off(0)));

    // 5. Term-ledger tick queues [3, 2, 1, 0] and writes the entire frontier run in one lookup.
    let mut term = Fixture::builder(4)
        .ledger(DataLedger::Submit)
        .total_chunks(4)
        .build();
    let tx = term.signed_tx(4, 7);
    index_tx_at(&term.sm, &tx, 0, 3);
    cache_bodies_at(&term.db, &tx, &[0, 1, 2, 3]);
    term.add_peer(14, 9114);
    term.orch.populate_request_queue_at(Instant::now());
    assert_eq!(term.ready_u32s(), vec![3, 2, 1, 0]);
    assert!(term.orch.dispatch_next());
    assert_eq!(term.orch.cache_lookups_this_tick, 1);
    for v in 0..4_u32 {
        assert!(term.sm.is_data_write_pending_at(off(v)), "offset {v}");
    }

    // 6. Descending run crossing a two-submodule boundary still completes in one lookup.
    let mut split = Fixture::builder(4)
        .submodules(vec![
            (partition_chunk_offset_ie!(0, 2), "chunks_low".into()),
            (partition_chunk_offset_ie!(2, 4), "chunks_high".into()),
        ])
        .build();
    let tx = split.signed_tx(4, 7);
    index_tx_at(&split.sm, &tx, 0, 3);
    cache_bodies_at(&split.db, &tx, &[1, 2, 3]);
    split.add_peer(15, 9115);
    for v in [3_u32, 2, 1, 0] {
        split.insert_pending(v);
    }
    assert!(split.orch.dispatch_next());
    yield_tasks().await;
    assert_eq!(split.orch.cache_lookups_this_tick, 1);
    assert!(split.fetcher.request_log.read().unwrap().is_empty());
    for v in 1..4_u32 {
        assert!(split.sm.is_data_write_pending_at(off(v)), "offset {v}");
    }
    assert!(!split.sm.is_data_write_pending_at(off(0)));
    assert!(split.req(0).local_cache_miss);
}

#[test_log::test(tokio::test)]
async fn local_cache_miss_lifecycle_restart_index_only_and_tick_cap() {
    // 1. Index-only cached row (body stripped) counts as a cache miss and falls back to peer.
    let mut idx_only = Fixture::new(4);
    let tx = idx_only.signed_tx(1, 7);
    index_tx_at(&idx_only.sm, &tx, 0, 0);
    cache_bodies_at(&idx_only.db, &tx, &[0]);
    strip_cached_body(&idx_only.db, &tx);
    idx_only.add_peer(15, 9115);
    idx_only.insert_pending(0);
    let before = metrics::test_fetch_by_source_count("local_cache", "not_found");
    assert!(idx_only.orch.dispatch_next());
    wait_for_ledger_requests(&idx_only.fetcher, 1).await;
    assert!(idx_only.req(0).local_cache_miss);
    assert!(!idx_only.sm.is_data_write_pending_at(off(0)));
    assert!(metrics::test_fetch_by_source_count("local_cache", "not_found") > before);

    // 2. Miss sticks across one full peer cycle, persists during backoff, then retries cache on rearm.
    let mut cycle = Fixture::new(4);
    let tx = cycle.signed_tx(1, 7);
    index_tx_at(&cycle.sm, &tx, 0, 0);
    cycle.add_peer(13, 9113);
    cycle.add_peer(14, 9114);
    cycle.insert_pending(0);

    let before = metrics::test_fetch_by_source_count("local_cache", "not_found");
    assert!(cycle.orch.dispatch_next());
    wait_for_ledger_requests(&cycle.fetcher, 1).await;
    assert!(cycle.req(0).local_cache_miss);
    assert!(metrics::test_fetch_by_source_count("local_cache", "not_found") > before);
    assert!(!cycle.sm.is_data_write_pending_at(off(0)));

    let first_peer = match *cycle.state(0) {
        ChunkRequestState::Requested(a, _) => a,
        ref other => panic!("expected Requested, got {other:?}"),
    };
    cycle
        .orch
        .on_chunk_failed(off(0), first_peer, ChunkFetchFailureKind::NotFound)
        .expect("peer failure");
    assert_eq!(*cycle.state(0), ChunkRequestState::Pending);

    // Caching the body mid-cycle must not be read until the memoized miss resets.
    cache_bodies_at(&cycle.db, &tx, &[0]);
    assert!(cycle.orch.dispatch_next());
    wait_for_ledger_requests(&cycle.fetcher, 2).await;
    assert!(
        !cycle.sm.is_data_write_pending_at(off(0)),
        "a memoized miss must not read the cache again"
    );
    assert!(cycle.req(0).local_cache_miss);

    let second_peer = match *cycle.state(0) {
        ChunkRequestState::Requested(a, _) => a,
        ref other => panic!("expected Requested, got {other:?}"),
    };
    cycle
        .orch
        .on_chunk_failed(off(0), second_peer, ChunkFetchFailureKind::NotFound)
        .expect("second peer failure");
    let retry_at = match *cycle.state(0) {
        ChunkRequestState::Delayed { retry_at } => retry_at,
        ref other => panic!("expected Delayed, got {other:?}"),
    };
    assert!(
        cycle.req(0).local_cache_miss,
        "the backoff itself keeps the memo"
    );

    cycle.orch.populate_request_queue_at(retry_at);
    assert!(!cycle.req(0).local_cache_miss);
    assert_eq!(*cycle.state(0), ChunkRequestState::Pending);
    assert!(cycle.orch.dispatch_next());
    assert!(cycle.sm.is_data_write_pending_at(off(0)));
    cycle.sm.force_sync_pending_chunks().expect("flush");
    assert!(cycle.sm.is_data_chunk_durable_at(off(0)));

    // 3. Restart drops memoized cache miss and writes the cached body to durable storage.
    let mut restart = Fixture::new(4);
    let tx = restart.signed_tx(1, 7);
    index_tx_at(&restart.sm, &tx, 0, 0);
    restart.add_peer(15, 9115);
    restart.insert_pending(0);
    assert!(restart.orch.dispatch_next());
    wait_for_ledger_requests(&restart.fetcher, 1).await;
    assert!(restart.req(0).local_cache_miss);

    cache_bodies_at(&restart.db, &tx, &[0]);
    restart.restart(Some(1));
    restart.orch.populate_request_queue();
    assert!(!restart.req(0).local_cache_miss);
    assert!(restart.orch.dispatch_next());
    assert!(restart.sm.is_data_write_pending_at(off(0)));
    restart.sm.force_sync_pending_chunks().expect("flush");
    assert_eq!(restart.sm.get_chunk_type(&off(0)), Some(ChunkType::Data));
    assert!(restart.sm.is_data_chunk_durable_at(off(0)));

    // 4. Per-tick local-cache lookup cap stops and resumes after `prepare_tick`.
    let mut capped = Fixture::builder(4)
        .customize_config(|nc| {
            nc.data_sync.max_local_cache_hits_per_tick = 1;
            nc.storage.entropy_sweep_max_bytes = nc.consensus_config().chunk_size;
        })
        .build();
    let tx = capped.signed_tx(2, 7);
    index_tx_at(&capped.sm, &tx, 0, 1);
    cache_bodies_at(&capped.db, &tx, &[0, 1]);
    capped.insert_pending(0);
    capped.insert_pending(1);

    assert!(capped.orch.dispatch_next());
    assert!(capped.sm.is_data_write_pending_at(off(0)));
    assert!(!capped.sm.is_data_write_pending_at(off(1)));
    assert_eq!(capped.orch.cache_lookups_this_tick, 1);

    assert!(!capped.orch.dispatch_next());
    assert_eq!(capped.orch.ready_offsets.front(), Some(&off(1)));
    assert_eq!(*capped.state(1), ChunkRequestState::Pending);

    capped.orch.prepare_tick();
    assert_eq!(capped.orch.cache_lookups_this_tick, 0);
    assert!(capped.orch.dispatch_next());
    assert!(capped.sm.is_data_write_pending_at(off(1)));
}

#[test_log::test(tokio::test)]
async fn local_submit_replica_fallback_errors_and_stale_discard() {
    // 1. Publish cache miss offloads durable Submit-replica read without asking any peer.
    let mut fx = Fixture::new(4);
    let submit_sm = fx.attach_real_submit_sm(4);
    let tx = fx.signed_tx(2, 7);
    index_tx_at(&submit_sm, &tx, 0, 1);
    index_tx_at(&fx.sm, &tx, 0, 1);
    deposit_tx_to_sm(&submit_sm, &tx, true);
    fx.add_peer(19, 9119);
    for v in 0..2_u32 {
        fx.insert_pending(v);
    }

    assert!(fx.orch.dispatch_next());
    for v in 0..2_u32 {
        assert!(matches!(
            fx.state(v),
            ChunkRequestState::LocalSubmitRead { .. }
        ));
    }
    let (sm_id, partition_hash, slot_index, results) = fx.recv_local_submit_read().await;
    assert_eq!(sm_id, fx.sm.id);
    fx.orch
        .on_local_submit_read_completed(partition_hash, slot_index, results);
    assert!(fx.fetcher.request_log.read().unwrap().is_empty());
    for v in 0..2_u32 {
        assert!(fx.sm.is_data_write_pending_at(off(v)));
        assert!(matches!(
            fx.state(v),
            ChunkRequestState::AwaitingDurability(_)
        ));
    }

    // 2. Persistent Submit read I/O error applies local-miss cooldown and falls back to healthy peer.
    let mut io_err = Fixture::new(4);
    let submit_sm = io_err.attach_real_submit_sm(4);
    let tx = io_err.signed_tx(1, 0x66);
    index_tx_at(&submit_sm, &tx, 0, 0);
    index_tx_at(&io_err.sm, &tx, 0, 0);
    deposit_tx_to_sm(&submit_sm, &tx, true);
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(io_err.tmp.path().join("submit_chunks").join("chunks.dat"))
        .expect("truncate submit chunks.dat");
    io_err.add_peer(25, 9125);
    io_err.insert_pending(0);

    assert!(io_err.orch.dispatch_next());
    let (_, partition_hash, slot_index, results) = io_err.recv_local_submit_read().await;
    assert!(results[0].chunk.is_none());
    io_err
        .orch
        .on_local_submit_read_completed(partition_hash, slot_index, results);
    assert!(io_err.req(0).local_cache_miss);
    assert!(io_err.req(0).local_miss_retry_at.is_some());
    assert_eq!(*io_err.state(0), ChunkRequestState::Pending);

    assert!(io_err.orch.dispatch_next());
    wait_for_ledger_requests(&io_err.fetcher, 1).await;
    assert!(matches!(io_err.state(0), ChunkRequestState::Requested(..)));

    // 3. Stale local Submit reads are discarded on partition reassignment or live placement reorg.
    let mut stale = Fixture::new(4);
    let submit_sm = stale.attach_real_submit_sm(4);
    let tx = stale.signed_tx(1, 7);
    index_tx_at(&submit_sm, &tx, 0, 0);
    index_tx_at(&stale.sm, &tx, 0, 0);
    deposit_tx_to_sm(&submit_sm, &tx, true);
    stale.insert_pending(0);

    assert!(stale.orch.dispatch_next());
    let (_, partition_hash, slot_index, mut results) = stale.recv_local_submit_read().await;

    // Reassigned while read ran -> ignored completely.
    stale
        .orch
        .on_local_submit_read_completed(H256::repeat_byte(0xFE), slot_index, results.clone());
    assert!(!stale.sm.is_data_write_pending_at(off(0)));
    assert!(matches!(
        stale.state(0),
        ChunkRequestState::LocalSubmitRead { .. }
    ));

    // Stale attempt_id (e.g., timed-out attempt 1 returning a miss after attempt 2
    // started on the same assignment) -> ignored so attempt 2 stays in flight.
    let mut stale_attempt_miss = results.clone();
    stale_attempt_miss[0].attempt_id = stale_attempt_miss[0].attempt_id.wrapping_sub(1);
    stale_attempt_miss[0].chunk = None;
    stale
        .orch
        .on_local_submit_read_completed(partition_hash, slot_index, stale_attempt_miss);
    assert!(matches!(
        stale.state(0),
        ChunkRequestState::LocalSubmitRead { .. }
    ));
    assert!(!stale.req(0).local_cache_miss);

    // Reorg changed live placement -> discarded and requeued Pending without local_cache_miss.
    results[0].expected_placement.0 = DataCommitment(H256::repeat_byte(0xAA));
    stale
        .orch
        .on_local_submit_read_completed(partition_hash, slot_index, results);
    assert!(!stale.sm.is_data_write_pending_at(off(0)));
    assert_eq!(*stale.state(0), ChunkRequestState::Pending);
    assert!(!stale.req(0).local_cache_miss);
}

#[test_log::test(tokio::test)]
async fn peerless_local_miss_and_unindexed_migration_wakeups() {
    // 1. Peerless 1-slot hot budget: un-fsynced Submit miss cools in Delayed (not woken by
    // IndexesMigrated), lets offset 1 proceed from cache, then succeeds once Submit flushes.
    let mut fx = Fixture::builder(4).pending_limit(1).total_chunks(2).build();
    let submit_sm = fx.attach_real_submit_sm(4);
    let tx0 = fx.signed_tx(1, 0x11);
    let tx1 = fx.signed_tx(1, 0x22);
    index_tx_at(&submit_sm, &tx0, 0, 0);
    index_tx_at(&fx.sm, &tx0, 0, 0);
    index_tx_at(&fx.sm, &tx1, 1, 1);
    deposit_tx_to_sm(&submit_sm, &tx0, false); // buffered on Submit, NOT yet durable
    cache_bodies_at(&fx.db, &tx1, &[0]);

    let now = Instant::now();
    fx.orch.populate_request_queue_at(now);
    assert_eq!(fx.tracked_in(0..=1), vec![0]);
    assert_eq!(fx.orch.free_hot_slots(), 0);
    assert!(fx.orch.dispatch_next());
    let (_, partition_hash, slot_index, results) = fx.recv_local_submit_read().await;
    fx.orch
        .on_local_submit_read_completed(partition_hash, slot_index, results);

    let retry_at = match *fx.state(0) {
        ChunkRequestState::Delayed { retry_at } => retry_at,
        ref other => panic!("peerless local miss must move to Delayed, got {other:?}"),
    };
    assert_eq!(fx.orch.free_hot_slots(), 1);
    assert!(!fx.sm.is_data_write_pending_at(off(0)));

    // Repeated IndexesMigrated must NOT bypass the body-miss cooldown.
    fx.orch.on_indexes_migrated();
    fx.orch.on_indexes_migrated();
    assert!(matches!(fx.state(0), ChunkRequestState::Delayed { .. }));
    assert_eq!(fx.orch.free_hot_slots(), 1);

    // Tick 2 discovers and writes cached offset 1 while offset 0 cools.
    fx.orch.populate_request_queue_at(now);
    assert!(fx.orch.chunk_requests.contains_key(&off(1)));
    assert!(fx.orch.dispatch_next());
    assert!(fx.sm.is_data_write_pending_at(off(1)));
    fx.sm.force_sync_pending_chunks().expect("sync publish 1");

    // Flush Submit and advance past cooldown -> offset 0 retries and succeeds.
    submit_sm
        .force_sync_pending_chunks()
        .expect("sync submit 0");
    fx.orch
        .populate_request_queue_at(retry_at + Duration::from_millis(1));
    assert_eq!(*fx.state(0), ChunkRequestState::Pending);
    assert!(!fx.req(0).local_cache_miss);
    assert!(fx.orch.dispatch_next());
    let (_, partition_hash, slot_index, results) = fx.recv_local_submit_read().await;
    fx.orch
        .on_local_submit_read_completed(partition_hash, slot_index, results);
    assert!(fx.sm.is_data_write_pending_at(off(0)));
    assert!(matches!(
        fx.state(0),
        ChunkRequestState::AwaitingDurability(_)
    ));

    // 2. Unindexed peerless offset parks in Blocked(MissingDataRootIndex) (not Delayed)
    // and wakes immediately on `on_indexes_migrated` to serve from cache on the same tick.
    let mut unidx = Fixture::builder(4).pending_limit(1).total_chunks(1).build();
    let tx = unidx.signed_tx(1, 0x77);
    cache_bodies_at(&unidx.db, &tx, &[0]);
    unidx.orch.populate_request_queue_at(Instant::now());
    assert!(unidx.orch.dispatch_next());
    assert_eq!(
        *unidx.state(0),
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );
    assert!(!unidx.req(0).local_cache_miss);
    assert!(unidx.req(0).local_miss_retry_at.is_none());
    assert_eq!(unidx.orch.free_hot_slots(), 1);

    index_tx_at(&unidx.sm, &tx, 0, 0);
    unidx.orch.on_indexes_migrated();
    assert_eq!(*unidx.state(0), ChunkRequestState::Pending);
    assert!(unidx.orch.dispatch_next());
    assert!(unidx.sm.is_data_write_pending_at(off(0)));
    assert!(matches!(
        unidx.state(0),
        ChunkRequestState::AwaitingDurability(_)
    ));

    // 3. With 1 free slot, `on_indexes_migrated` probes past an unready Blocked offset 0 to wake offset 1.
    let mut mixed = Fixture::builder(4).pending_limit(1).total_chunks(2).build();
    let tx1 = mixed.signed_tx(1, 0x88);
    cache_bodies_at(&mixed.db, &tx1, &[0]);
    for o in [0_u32, 1] {
        mixed.insert_request(
            o,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
            false,
        );
    }
    assert_eq!(mixed.orch.free_hot_slots(), 1);
    index_tx_at(&mixed.sm, &tx1, 1, 1);
    mixed.orch.on_indexes_migrated();
    assert_eq!(
        *mixed.state(0),
        ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
    );
    assert_eq!(*mixed.state(1), ChunkRequestState::Pending);
    assert!(mixed.orch.dispatch_next());
    assert!(mixed.sm.is_data_write_pending_at(off(1)));
}

#[test_log::test(tokio::test)]
async fn unclaimed_peer_coverage_discovers_local_sources_under_load() {
    // 1. Negative Coverage::Unclaimed still discovers local cache (12) and durable Submit (13).
    let mut fx = Fixture::builder(32).total_chunks(32).build();
    let submit_sm = fx.attach_real_submit_sm(32);
    let tx_cache = fx.signed_tx(1, 0x33);
    let tx_submit = fx.signed_tx(1, 0x44);
    index_tx_at(&fx.sm, &tx_cache, 12, 12);
    cache_bodies_at(&fx.db, &tx_cache, &[0]);
    index_tx_at(&submit_sm, &tx_submit, 13, 13);
    index_tx_at(&fx.sm, &tx_submit, 13, 13);
    deposit_tx_to_sm(&submit_sm, &tx_submit, true);

    let assignee = fx.add_peer(23, 9123);
    fx.set_hint(0, assignee, (0, 31), vec![(0, 7)]);
    fx.orch.populate_request_queue_at(Instant::now());
    assert_eq!(fx.tracked_in(0..=7), (0..=7).collect::<Vec<_>>());
    assert_eq!(fx.tracked_in(8..=31), vec![12, 13]);

    for v in 0..=7_u32 {
        fx.orch.chunk_requests.remove(&off(v));
    }
    assert!(fx.orch.dispatch_next());
    let (_, partition_hash, slot_index, results) = fx.recv_local_submit_read().await;
    fx.orch
        .on_local_submit_read_completed(partition_hash, slot_index, results);
    assert!(fx.fetcher.request_log.read().unwrap().is_empty());
    assert!(fx.sm.is_data_write_pending_at(off(12)));
    assert!(fx.sm.is_data_write_pending_at(off(13)));

    // 2. Under saturated competing claimed work + repeated IndexesMigrated, `local_scan_cursor`
    // keeps advancing (never resets) and discovers distant cached offset 29 inside Unclaimed 16..=31.
    let mut load = Fixture::builder(32)
        .pending_limit(4)
        .total_chunks(32)
        .build();
    let tx = load.signed_tx(1, 0x55);
    index_tx_at(&load.sm, &tx, 29, 29);
    cache_bodies_at(&load.db, &tx, &[0]);
    let assignee = load.add_peer(24, 9124);
    load.set_hint(0, assignee, (0, 31), vec![(0, 15)]);

    let mut found = false;
    for _ in 0..8 {
        if load.orch.free_hot_slots() == 0
            && let Some(&claimed_off) = load.orch.chunk_requests.keys().find(|o| o.0 <= 15)
        {
            load.orch.chunk_requests.remove(&claimed_off);
        }
        load.orch.populate_request_queue_at(Instant::now());
        if load.orch.chunk_requests.contains_key(&off(29)) {
            found = true;
            break;
        }
        load.orch.on_indexes_migrated();
    }
    assert!(
        found,
        "distant cached chunk inside Coverage::Unclaimed must be discovered (local_scan_cursor={})",
        load.orch.local_scan_cursor
    );
    load.orch.chunk_requests.retain(|o, _| *o == off(29));
    assert!(load.orch.dispatch_next());
    assert!(load.sm.is_data_write_pending_at(off(29)));
}

// === Assignment clearing, proof signers, placement-read failures & peer slot accounting ===

#[test_log::test(tokio::test)]
async fn assignment_clear_and_construction_guards() {
    // 1. Construction matches live ledger, aborts on cleared assignment or ledger mismatch.
    let fx = Fixture::new(4);
    let publish = u32::from(DataLedger::Publish);
    let orch = try_make_orchestrator(Arc::clone(&fx.sm), &fx.config, publish)
        .expect("an assigned module builds for its ledger");
    assert_eq!(orch.ledger_id(), publish);
    drop(orch);

    fx.sm.park_assignment();
    assert!(try_make_orchestrator(Arc::clone(&fx.sm), &fx.config, publish).is_none());
    fx.sm
        .assign_partition(make_pa(&fx.config, DataLedger::Submit, Some(0), addr(1)), 0)
        .expect("assign");
    assert!(try_make_orchestrator(Arc::clone(&fx.sm), &fx.config, publish).is_none());

    // 2. Populate queues while assigned, adds no requests once assignment is cleared.
    let mut pop = Fixture::builder(4).total_chunks(4).build();
    pop.orch.populate_request_queue_at(Instant::now());
    let queued = pop.orch.chunk_requests.len();
    assert!(queued > 0);
    pop.sm.park_assignment();
    pop.orch.populate_request_queue_at(Instant::now());
    assert_eq!(pop.orch.chunk_requests.len(), queued);

    // 3. Dispatch starts a fetch while live, stops and requeues without accounting after clear,
    // and `dispatch_next` stops the round instead of spinning.
    let mut disp = Fixture::new(4);
    let live_peer = disp.add_peer(41, 9041);
    disp.insert_pending(0);
    disp.orch.ready_offsets.clear();
    assert_eq!(
        disp.orch.dispatch_chunk_request(off(0), live_peer),
        DispatchStart::Started
    );
    assert!(matches!(disp.state(0), ChunkRequestState::Requested(..)));

    let stale_peer = disp.add_other_slot_peer(42, 9042, DataLedger::Publish, None);
    disp.sm.park_assignment();
    disp.insert_pending(1);
    disp.orch.ready_offsets.clear();
    assert_eq!(
        disp.orch.dispatch_chunk_request(off(1), stale_peer),
        DispatchStart::Stop
    );
    assert_eq!(*disp.state(1), ChunkRequestState::Pending);
    assert_eq!(disp.req(1).attempt_count, 0);
    assert_eq!(disp.orch.ready_offsets.front(), Some(&off(1)));
    assert_eq!(disp.peer_accounting(stale_peer).0, 0);

    let mut no_spin = Fixture::new(4);
    no_spin.add_other_slot_peer(43, 9043, DataLedger::Publish, None);
    no_spin.sm.park_assignment();
    no_spin.insert_pending(0);
    assert!(
        !no_spin.orch.dispatch_next(),
        "missing ledger range must stop this round"
    );
    assert_eq!(*no_spin.state(0), ChunkRequestState::Pending);
    assert!(no_spin.orch.ready_offsets.contains(&off(0)));
}

fn assert_placement_read_failure_yields_to_next_offset(use_assignee: bool) {
    let mut fx = Fixture::new(4);
    let tx = fx.signed_tx(2, 7);
    index_tx_at(&fx.sm, &tx, 0, 1);
    // A peer with no assignment for this slot serves only the chunks its proof covers.
    store_proof_range(&fx.db, &fx.config, &tx, addr(45), 0..2);
    let peer = if use_assignee {
        fx.add_peer(44, 9044)
    } else {
        fx.add_other_slot_peer(45, 9045, DataLedger::Publish, Some(9))
    };
    fx.insert_request(0, ChunkRequestState::Pending, true);
    fx.insert_request(1, ChunkRequestState::Pending, true);
    fx.orch.fail_dispatch_placement_read = Some(off(0));
    let before = Instant::now();

    assert!(
        fx.orch.dispatch_next(),
        "a placement read failure must not stop the dispatch round"
    );
    assert!(matches!(
        *fx.state(0),
        ChunkRequestState::Delayed { retry_at } if retry_at > before
    ));
    assert!(fx.req(0).excluded.is_empty(), "local error blames no peer");
    assert!(!fx.orch.ready_offsets.contains(&off(0)));
    assert!(matches!(
        *fx.state(1),
        ChunkRequestState::Requested(p, _) if p == peer
    ));
}

#[test_log::test(tokio::test)]
async fn proof_signer_range_and_placement_read_failures() {
    // 1. Proof signer serves covered offsets by commitment and is rejected/excluded outside its range.
    let mut fx = Fixture::new(4);
    let tx = fx.signed_tx(2, 7);
    index_tx_at(&fx.sm, &tx, 0, 1);
    store_proof_range(&fx.db, &fx.config, &tx, addr(44), 0..1);
    let signer = fx.add_other_slot_peer(44, 9044, DataLedger::Submit, Some(9));

    fx.insert_pending(0);
    fx.orch.ready_offsets.clear();
    assert_eq!(
        fx.orch.dispatch_chunk_request(off(0), signer),
        DispatchStart::Started
    );
    wait_for_commitment_requests(&fx.fetcher, 1).await;
    assert_eq!(
        fx.fetcher.commitment_request_log.read().unwrap().as_slice(),
        &[(
            tx.header.data_commitment(&fx.config.data_tree_geometry()),
            0,
            "127.0.0.1:9044".parse().unwrap(),
        )]
    );

    fx.insert_pending(1);
    fx.orch.ready_offsets.clear();
    assert_eq!(
        fx.orch.dispatch_chunk_request(off(1), signer),
        DispatchStart::Skip
    );
    assert_eq!(*fx.state(1), ChunkRequestState::Pending);
    assert_eq!(fx.req(1).attempt_count, 0);
    assert!(fx.req(1).excluded.contains(&signer));
    assert_eq!(fx.orch.ready_offsets.front(), Some(&off(1)));
    assert_eq!(fx.fetcher.commitment_request_log.read().unwrap().len(), 1);

    // 2. Placement-read failure delays offset and continues round (assignee & signer paths),
    // and does NOT increment PEERS_EXHAUSTED_OBSERVER (unlike all-excluded and all-absent).
    let count = Arc::new(AtomicU64::new(0));
    metrics::PEERS_EXHAUSTED_OBSERVER
        .scope(Arc::clone(&count), async {
            assert_placement_read_failure_yields_to_next_offset(true);
            assert_placement_read_failure_yields_to_next_offset(false);
            assert_eq!(
                count.load(Ordering::Relaxed),
                0,
                "a placement-read delay is not peer exhaustion"
            );

            // Every current peer excluded -> counts once.
            let mut excl = Fixture::new(4);
            let peer = excl.add_peer(70, 9070);
            excl.insert_request(0, ChunkRequestState::Pending, true);
            excl.orch
                .chunk_requests
                .get_mut(&off(0))
                .unwrap()
                .excluded
                .insert(peer);
            assert!(!excl.orch.dispatch_next());
            assert!(matches!(excl.state(0), ChunkRequestState::Delayed { .. }));
            assert_eq!(count.load(Ordering::Relaxed), 1);

            // Every current peer absent via hint -> counts once without touching `excluded`.
            let mut abs = Fixture::new(4);
            let peer = abs.add_peer(71, 9071);
            abs.insert_request(0, ChunkRequestState::Pending, true);
            abs.set_hint(0, peer, (0, 3), Vec::new());
            assert!(abs.req(0).excluded.is_empty());
            assert!(!abs.orch.dispatch_next());
            assert!(matches!(abs.state(0), ChunkRequestState::Delayed { .. }));
            assert_eq!(count.load(Ordering::Relaxed), 2);
        })
        .await;
}

#[test_log::test(tokio::test)]
async fn peer_slot_accounting_release_delivery_and_removal() {
    // 1. `release_in_flight_peer_slots` frees only Requested slots, preserves sibling module slots,
    // skips unknown peers, avoids underflow, and does not double-release post-delivery rows.
    let mut rel = Fixture::new(64);
    let peer = rel.add_peer(0xA8, 19080);
    let allowance = rel.peer_accounting(peer).1;
    assert!(allowance > 1);
    for o in 0..allowance {
        rel.insert_requested(o, peer);
        rel.start_slot(peer);
    }
    assert_eq!(rel.peer_accounting(peer).1, 0);
    assert!(rel.orch.find_best_peer(|_| true).is_none());

    rel.insert_pending(1_000);
    for (o, st) in [
        (1_001, ChunkRequestState::Completed),
        (1_002, ChunkRequestState::AwaitingDurability(Instant::now())),
        (
            1_003,
            ChunkRequestState::Delayed {
                retry_at: Instant::now(),
            },
        ),
        (
            1_004,
            ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
        ),
    ] {
        rel.insert_request(o, st, false);
    }
    rel.insert_requested(1_006, addr(0xA9)); // no manager -> skipped
    rel.start_slot(peer); // sibling module slot

    rel.orch.release_in_flight_peer_slots();
    assert_eq!(rel.peer_accounting(peer), (1, allowance - 1, 0, 0));
    assert_eq!(rel.orch.find_best_peer(|_| true), Some(peer));
    assert!(matches!(rel.state(0), ChunkRequestState::Requested(_, _)));

    // Underflow check: Requested row with 0 active slots stays at 0.
    let mut fresh = Fixture::new(64);
    let fresh_peer = fresh.add_peer(0xAA, 19081);
    fresh.insert_requested(0, fresh_peer);
    fresh.orch.release_in_flight_peer_slots();
    assert_eq!(fresh.peer_accounting(fresh_peer).0, 0);
    assert_eq!(fresh.orch.find_best_peer(|_| true), Some(fresh_peer));

    // Delivery releases slot once; only `credit_accepted_delivery` clears failure streak; drop skips left row.
    let mut lived = Fixture::new(64);
    let lp = lived.add_peer(0xAB, 19082);
    lived.insert_requested(0, lp);
    lived.start_slot(lp);
    lived
        .orch
        .on_chunk_failed(off(0), lp, ChunkFetchFailureKind::Timeout)
        .expect("live failure");
    assert_eq!(lived.peer_accounting(lp).2, 1);
    lived.insert_requested(1, lp);
    lived.start_slot(lp);
    lived.orch.on_chunk_fetched(off(1), lp).expect("delivery");
    assert_eq!(lived.peer_accounting(lp).0, 0);
    assert_eq!(
        lived.peer_accounting(lp).2,
        1,
        "unchecked delivery keeps failure streak"
    );
    lived.orch.credit_accepted_delivery(lp);
    assert_eq!(lived.peer_accounting(lp).2, 0);
    lived
        .orch
        .mark_chunk_awaiting_durability(off(1))
        .expect("leave Requested");
    let after = lived.peer_accounting(lp);
    lived.orch.release_in_flight_peer_slots();
    assert_eq!(lived.peer_accounting(lp), after);

    // 2. Delivered body frees its slot once, stays in ingress (not re-dispatched), rejects duplicate delivery.
    let mut deliv = Fixture::new(64);
    let peer = deliv.add_peer(61, 9161);
    for v in 0..64_u32 {
        deliv.insert_pending(v);
    }
    let mut started = 0;
    while deliv.orch.dispatch_next() {
        started += 1;
    }
    assert_eq!(started, 20, "a fresh peer takes 20 fetches");
    assert_eq!(deliv.peer_accounting(peer).0, 20);
    wait_for_ledger_requests(&deliv.fetcher, 20).await;

    let attempt = deliv
        .orch
        .on_chunk_fetched(off(0), peer)
        .expect("delivery")
        .start_time;
    assert_eq!(deliv.peer_accounting(peer).0, 19);
    assert!(deliv.orch.body_awaiting_ingress(off(0), peer, attempt));
    assert!(
        !deliv
            .orch
            .body_awaiting_ingress(off(0), peer, Instant::now())
    );
    assert!(deliv.orch.on_chunk_fetched(off(0), peer).is_err());
    assert_eq!(deliv.peer_accounting(peer).0, 19);

    assert!(deliv.orch.dispatch_next());
    assert_eq!(deliv.peer_accounting(peer).0, 20);
    wait_for_ledger_requests(&deliv.fetcher, 21).await;
    let fetches_of_0 = deliv
        .fetcher
        .request_log
        .read()
        .unwrap()
        .iter()
        .filter(|(o, _)| *o == LedgerChunkOffset::from(0))
        .count();
    assert_eq!(fetches_of_0, 1, "the delivered offset is not fetched again");
    deliv.orch.note_body_buffered(off(0)).expect("buffered");
    assert!(matches!(
        deliv.state(0),
        ChunkRequestState::AwaitingDurability(_)
    ));
    assert_eq!(deliv.peer_accounting(peer).0, 20);

    // 3. Ingress outcomes (rejected vs local write failure) do not double-release slots.
    let mut ing = Fixture::new(4);
    let peer_a = ing.add_peer(62, 9162);
    let peer_b = ing.add_peer(63, 9163);
    for o in [0_u32, 1, 2] {
        ing.insert_requested(o, peer_a);
        ing.start_slot(peer_a);
    }
    ing.orch.on_chunk_fetched(off(0), peer_a).expect("delivery");
    ing.orch.on_chunk_fetched(off(1), peer_a).expect("delivery");
    assert_eq!(ing.peer_accounting(peer_a).0, 1);
    assert!(
        ing.orch
            .on_chunk_failed(off(0), peer_a, ChunkFetchFailureKind::Timeout)
            .is_err()
    );
    ing.orch
        .on_ingressed_chunk_rejected(off(0), peer_a)
        .expect("rejected");
    assert_eq!(*ing.state(0), ChunkRequestState::Pending);
    assert!(ing.req(0).excluded.contains(&peer_a));
    assert_eq!(
        ing.orch
            .find_best_peer(|p| !ing.req(0).excluded.contains(p)),
        Some(peer_b)
    );
    ing.orch
        .requeue_after_local_write_failure(off(1))
        .expect("requeued");
    assert_eq!(*ing.state(1), ChunkRequestState::Pending);
    assert!(!ing.req(1).excluded.contains(&peer_a));
    let (active, _, consecutive, total) = ing.peer_accounting(peer_a);
    assert_eq!((active, consecutive, total), (1, 1, 1));

    // 4. Body in ingress survives peer removal and slot sweep; kept manager releases requeued slots once.
    let mut rem = Fixture::new(4);
    let peer = rem.add_peer(64, 9164);
    for o in [0_u32, 1] {
        rem.insert_requested(o, peer);
        rem.start_slot(peer);
    }
    let attempt = rem
        .orch
        .on_chunk_fetched(off(0), peer)
        .expect("delivery")
        .start_time;
    rem.start_slot(peer); // sibling module slot
    assert_eq!(rem.peer_accounting(peer).0, 2);
    rem.orch.remove_peer(peer);
    assert_eq!(rem.peer_accounting(peer).0, 1);
    assert!(rem.orch.body_awaiting_ingress(off(0), peer, attempt));
    assert_eq!(*rem.state(1), ChunkRequestState::Pending);
    rem.orch.release_in_flight_peer_slots();
    assert_eq!(rem.peer_accounting(peer).0, 1);

    // Rejoin on a kept manager: requeued fetches hold no slot and late deliveries release nothing.
    let mut rejoin = Fixture::new(4);
    let peer = rejoin.add_peer(65, 9165);
    for o in [0_u32, 1] {
        rejoin.insert_requested(o, peer);
        rejoin.start_slot(peer);
    }
    rejoin.orch.remove_peer(peer);
    rejoin.orch.add_peer(peer);
    assert_eq!(rejoin.peer_accounting(peer).0, 0);
    for o in [0_u32, 1] {
        assert!(rejoin.orch.on_chunk_fetched(off(o), peer).is_err());
    }
    assert_eq!(rejoin.peer_accounting(peer).0, 0);
}

// === Assignee interval hints ===

fn submit_fixture_with_hint(covers: (u32, u32), data: Vec<(u32, u32)>) -> (Fixture, IrysAddress) {
    let mut fx = Fixture::builder(64)
        .ledger(DataLedger::Submit)
        .total_chunks(64)
        .build();
    let assignee = fx.add_peer(21, 9121);
    fx.set_hint(4, assignee, covers, data);
    (fx, assignee)
}

#[test_log::test(tokio::test)]
async fn assignee_interval_hints_scanning_dispatch_and_busy_peers() {
    // 1. Scan skips entropy no assignee holds, queues frontier + claimed, increments hint_skipped metric.
    let (mut fx, _) = submit_fixture_with_hint((0, 59), vec![(0, 7)]);
    let before = metrics::test_hint_skipped_count();
    fx.orch.populate_request_queue_at(Instant::now());
    assert_eq!(fx.tracked_in(60..=63), vec![60, 61, 62, 63]);
    assert_eq!(fx.tracked_in(0..=7), (0..=7).collect::<Vec<_>>());
    assert!(fx.tracked_in(8..=59).is_empty());
    assert_eq!(fx.orch.scan_cursor, u32::MAX);
    assert!(metrics::test_hint_skipped_count() >= before + 52);

    // 2. One silent assignee -> every offset is probed.
    let (mut silent, _) = submit_fixture_with_hint((0, 59), vec![(0, 7)]);
    silent.add_peer(22, 9122);
    silent.orch.populate_request_queue_at(Instant::now());
    assert_eq!(silent.tracked_in(0..=63).len(), 64);

    // 3. With a proof signer peer present, unclaimed offsets are still queued while assignee stays excluded.
    let (mut with_signer, assignee) = submit_fixture_with_hint((0, 59), vec![(0, 7)]);
    with_signer.add_other_slot_peer(25, 9125, DataLedger::Submit, Some(9));
    with_signer.orch.populate_request_queue_at(Instant::now());
    assert_eq!(with_signer.tracked_in(8..=59), (8..=59).collect::<Vec<_>>());
    assert!(with_signer.orch.assignee_intervals.excludes(&assignee, 30));

    // 4. Dispatch picks another peer over an absent assignee, and delays instead of asking the absent one alone.
    let mut disp = Fixture::new(64);
    let absent = disp.add_peer(23, 9123);
    disp.set_hint(0, absent, (0, 63), vec![(40, 63)]);
    let other = disp.add_peer(24, 9124);
    disp.insert_pending(5);
    assert!(disp.orch.dispatch_next());
    wait_for_ledger_requests(&disp.fetcher, 1).await;
    let ports: Vec<u16> = disp
        .fetcher
        .request_log
        .read()
        .unwrap()
        .iter()
        .map(|(_, api)| api.port())
        .collect();
    assert_eq!(ports, vec![9124]);
    assert!(matches!(*disp.state(5), ChunkRequestState::Requested(p, _) if p == other));

    disp.orch.remove_peer(other);
    let req = disp.orch.chunk_requests.get_mut(&off(5)).unwrap();
    req.request_state = ChunkRequestState::Pending;
    req.excluded.clear();
    disp.orch.ready_offsets.push_back(off(5));
    assert!(!disp.orch.dispatch_next());
    assert!(matches!(disp.state(5), ChunkRequestState::Delayed { .. }));
    assert_eq!(disp.fetcher.request_log.read().unwrap().len(), 1);

    // 5. With no free slot on any peer, the queue head keeps its place.
    let mut full = Fixture::new(8);
    let peer = full.add_peer(71, 9171);
    full.fill_peer(peer);
    for v in [2_u32, 3, 4] {
        full.insert_request(v, ChunkRequestState::Pending, true);
    }
    assert!(!full.orch.dispatch_next());
    assert_eq!(full.ready_u32s(), vec![2, 3, 4]);

    // 6. An offset only a busy signer can serve yields to a later offset an idle assignee claims.
    let mut busy = Fixture::new(8);
    let assignee = busy.add_peer(72, 9172);
    let signer = busy.add_other_slot_peer(73, 9173, DataLedger::Publish, Some(9));
    busy.fill_peer(signer);
    busy.set_hint(0, assignee, (0, 7), vec![(3, 3)]);
    busy.insert_request(2, ChunkRequestState::Pending, true);
    busy.insert_request(3, ChunkRequestState::Pending, true);
    assert!(busy.orch.dispatch_next());
    wait_for_ledger_requests(&busy.fetcher, 1).await;
    assert!(matches!(*busy.state(3), ChunkRequestState::Requested(p, _) if p == assignee));
    assert_eq!(busy.ready_u32s(), vec![2]);
}

#[test_log::test(tokio::test)]
async fn assignee_hint_slot_resets_frontier_margin_and_idle_lifecycle() {
    // 1. Slot change drops old slot's hints, both when active and when hints are idle.
    for idle in [false, true] {
        let (mut fx, assignee) = submit_fixture_with_hint((0, 59), vec![(0, 7)]);
        assert!(fx.orch.assignee_intervals.excludes(&assignee, 30));
        fx.orch.hint_slot = Some(9);
        fx.orch.hints_idle = idle;

        fx.orch.populate_request_queue_at(Instant::now());
        assert_eq!(fx.orch.hint_slot, Some(0));
        assert!(!fx.orch.assignee_intervals.excludes(&assignee, 30));
        if idle {
            assert_eq!(fx.tracked_in(8..=59), (8..=59).collect::<Vec<_>>());
        }
    }

    // 2. Frontier margin applies only while the ledger head is inside the partition.
    for (total, full) in [(32_u64, false), (200, true)] {
        let fx = Fixture::builder(64)
            .ledger(DataLedger::Submit)
            .total_chunks(total)
            .build();
        let (max_offset, ledger_head) = fx.orch.get_max_chunk_offset().expect("max offset");
        let expected = if full {
            max_offset.0 + HINT_FRONTIER_MARGIN
        } else {
            max_offset.0
        };
        assert_eq!(
            fx.orch.hint_head(max_offset.0, ledger_head),
            expected,
            "total {total}"
        );
    }

    // 3. Hints go idle once no Entropy remains, and resume on new Entropy.
    let mut idle_fx = Fixture::builder(8)
        .ledger(DataLedger::Submit)
        .total_chunks(8)
        .build();
    for offset in 0..8_u32 {
        write_synced_chunk(&idle_fx.sm, offset, ChunkType::Data);
    }
    idle_fx.add_peer(74, 9174);
    idle_fx.orch.populate_request_queue_at(Instant::now());
    assert!(idle_fx.orch.hints_idle, "a full pass found no Entropy");

    write_synced_chunk(&idle_fx.sm, 5, ChunkType::Entropy);
    idle_fx.orch.populate_request_queue_at(Instant::now());
    assert!(!idle_fx.orch.hints_idle, "new Entropy resumes the hints");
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
    let num_chunks: u64 = 5;
    let mut node_config = test_node_config(tmp_dir.path().to_path_buf(), num_chunks, 1_000);
    node_config.consensus.get_mut().chunk_size = 256 * 1024;
    let config = Config::new_with_random_peer_id(node_config);
    let storage_module = make_sm(&config, num_chunks, DataLedger::OneYear, false, None);

    // Mock genesis carries only Publish + Submit — no OneYear entry, like a block predating Cascade.
    let fake_genesis = irys_testing_utils::new_mock_signed_header();
    assert!(
        fake_genesis
            .data_ledgers
            .iter()
            .all(|dl| dl.ledger_id != u32::from(DataLedger::OneYear)),
        "precondition: mock genesis must not contain a OneYear ledger entry"
    );

    let (service_senders, _receivers) = build_test_service_senders();
    let db = open_test_db(&config);
    let mk_cascade = |activation_secs: u64| Cascade {
        activation_timestamp: UnixTimestamp::from_secs(activation_secs),
        one_year_epoch_length: 365,
        thirty_day_epoch_length: 30,
        annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
    };

    // Case 1: Cascade activates strictly after genesis (expected pre-activation gap).
    // Case 2: Defense-in-depth — Cascade active at genesis yet OneYear missing (anomaly branch).
    for (activation_secs, expect_active) in [
        (fake_genesis.timestamp_secs().as_secs() + 1_000_000, false),
        (1, true),
    ] {
        let cascade = mk_cascade(activation_secs);
        assert_eq!(
            fake_genesis.timestamp_secs() >= cascade.activation_timestamp,
            expect_active
        );
        let mut consensus = config.consensus.clone();
        consensus.hardforks.cascade = Some(cascade.clone());
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &fake_genesis,
            consensus,
        ))));
        let node_cfg = config
            .node_config
            .clone()
            .with_consensus(|c| c.hardforks.cascade = Some(cascade));
        let orch = ChunkOrchestrator::new(
            Arc::clone(&storage_module),
            Arc::new(RwLock::new(HashMap::new())),
            guard.clone(),
            &service_senders,
            Arc::new(MockChunkFetcher::new(
                u32::from(DataLedger::OneYear) as usize
            )),
            node_cfg,
            tokio::runtime::Handle::current(),
            db.clone(),
        );
        assert_eq!(orch.get_max_chunk_offset(), None);
        assert_eq!(
            guard.get_total_chunks(fake_genesis.height, DataLedger::OneYear.into()),
            None
        );
    }
}

#[test_log::test(tokio::test)]
async fn submit_local_cache_drain_not_starved_by_orphaned_frontier_holes() {
    // Reproduce the Submit write-frontier starvation deadlock:
    // - Submit SM (`prioritizes_write_frontier() == true`) with 256 migrated
    //   offsets and a tight hot-work budget (`pending_limit = 4`).
    // - A 4-chunk tx is indexed far behind the frontier at offsets 10..=13 with
    //   all 4 chunk bodies sitting in local `irys_cache_data`.
    // - Offsets 14..=255 are un-uploaded `Entropy` holes, and due `Delayed`
    //   peer retries sit at the write frontier 252..=255.
    let mut fx = Fixture::builder(256)
        .ledger(DataLedger::Submit)
        .total_chunks(256)
        .pending_limit(4)
        .build();
    let tx = fx.signed_tx(4, 0x77);
    index_tx_at(&fx.sm, &tx, 10, 13);
    cache_bodies_at(&fx.db, &tx, &[0, 1, 2, 3]);

    let now = Instant::now();
    // Seed due Delayed frontier holes that would otherwise compete for wake_delayed slots.
    for frontier in 252..=255_u32 {
        fx.orch.chunk_requests.insert(
            off(frontier),
            ChunkRequest {
                excluded: HashSet::new(),
                request_state: ChunkRequestState::Delayed { retry_at: now },
                attempt_count: 1,
                retry_round: 1,
                ready_since: now,
                local_cache_miss: true,
                local_miss_retry_at: None,
                body_in_ingress: false,
                expected_placement: None,
                deferred_peer_retry_at: None,
            },
        );
    }

    // Tick 1: half of the 4 hot slots (2) drain directly from CachedChunksIndex
    // ahead of delayed retries and the write frontier, and dispatch immediately
    // into the storage module's pending write buffer without touching any peer.
    fx.orch.populate_request_queue_at(now);
    assert!(fx.orch.dispatch_next());
    assert!(
        fx.fetcher.request_log.read().unwrap().is_empty(),
        "local cache drain must not issue network requests"
    );
    let written_tick_1: Vec<u32> = (10..=13_u32)
        .filter(|&o| fx.sm.is_data_write_pending_at(off(o)))
        .collect();
    assert_eq!(
        written_tick_1.len(),
        2,
        "first tick should drain cache_drain_budget (2) cached offsets immediately"
    );

    // Flush each batch so completed offsets free hot slots; subsequent ticks
    // must drain the remaining cached offsets even while frontier retries stay
    // due and undispatched frontier holes hold the other half of the hot budget.
    fx.sm.force_sync_pending_chunks().expect("sync tick 1");
    for _ in 0..3 {
        fx.orch.populate_request_queue_at(now);
        assert!(fx.orch.dispatch_next());
        fx.sm.force_sync_pending_chunks().expect("sync next tick");
        if (10..=13_u32).all(|o| fx.sm.is_data_chunk_durable_at(off(o))) {
            break;
        }
    }
    for o in 10..=13_u32 {
        assert!(
            fx.sm.is_data_chunk_durable_at(off(o)),
            "cached Submit offset {o} must drain to durable Data without frontier starvation"
        );
    }

    // Also verify a previously-Delayed offset whose body later lands in
    // `irys_cache_data` is woken directly without waiting for its 60s backoff.
    let late_tx = fx.signed_tx(1, 0x88);
    index_tx_at(&fx.sm, &late_tx, 50, 50);
    fx.orch.chunk_requests.insert(
        off(50),
        ChunkRequest {
            excluded: HashSet::new(),
            request_state: ChunkRequestState::Delayed {
                retry_at: now + Duration::from_secs(60),
            },
            attempt_count: 3,
            retry_round: 3,
            ready_since: now,
            local_cache_miss: true,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            deferred_peer_retry_at: None,
        },
    );
    cache_bodies_at(&fx.db, &late_tx, &[0]);
    fx.orch.populate_request_queue_at(now);
    assert_eq!(*fx.state(50), ChunkRequestState::Pending);
    assert!(fx.orch.dispatch_next());
    assert!(fx.sm.is_data_write_pending_at(off(50)));

    // Also verify saturated peers + an un-uploaded write frontier (max_offset)
    // cannot head-of-line block locally cached offsets in `ready_offsets`.
    let mut sat = Fixture::builder(64)
        .ledger(DataLedger::Submit)
        .total_chunks(64)
        .pending_limit(4)
        .build();
    let busy_peer = sat.add_peer(42, 9142);
    // Exhaust all concurrency slots on the only peer.
    {
        let mut peers = sat.orch.active_sync_peers.write().unwrap();
        let pm = peers.get_mut(&busy_peer).unwrap();
        while pm.stats.available_concurrency() > 0 {
            pm.stats.record_request_started();
        }
    }
    let cached_tx = sat.signed_tx(2, 0x99);
    index_tx_at(&sat.sm, &cached_tx, 5, 6);
    cache_bodies_at(&sat.db, &cached_tx, &[0, 1]);
    // Frontier offset 63 is un-uploaded Entropy and gets enqueued with `at_front = true`,
    // yet cached offsets 5..=6 must still sit ahead of it and flush on the first dispatch.
    sat.orch.populate_request_queue_at(now);
    assert!(
        sat.orch.dispatch_next(),
        "locally cached offsets must not be head-of-line blocked by an un-uploaded frontier when peers are saturated"
    );
    assert!(sat.sm.is_data_write_pending_at(off(5)));
    assert!(sat.sm.is_data_write_pending_at(off(6)));

    // Also verify a prefilled saturated hot queue (`free_hot_slots() == 0`,
    // all 4 slots filled with peer-blocked `Pending` frontier holes) still
    // discovers and flushes a locally cached commitment even when >64
    // unrelated commitments precede it in `CachedChunksIndex`.
    let mut full = Fixture::builder(64)
        .ledger(DataLedger::Submit)
        .total_chunks(64)
        .pending_limit(4)
        .build();
    let busy_peer = full.add_peer(43, 9143);
    {
        let mut peers = full.orch.active_sync_peers.write().unwrap();
        let pm = peers.get_mut(&busy_peer).unwrap();
        while pm.stats.available_concurrency() > 0 {
            pm.stats.record_request_started();
        }
    }
    // Prefill all 4 hot slots with peer-blocked Pending frontier holes.
    for frontier in 60..=63_u32 {
        full.orch.chunk_requests.insert(
            off(frontier),
            ChunkRequest {
                excluded: HashSet::new(),
                request_state: ChunkRequestState::Pending,
                attempt_count: 0,
                retry_round: 0,
                ready_since: now,
                local_cache_miss: true,
                local_miss_retry_at: None,
                body_in_ingress: false,
                expected_placement: None,
                deferred_peer_retry_at: None,
            },
        );
        full.orch.ready_offsets.push_back(off(frontier));
    }
    assert_eq!(full.orch.free_hot_slots(), 0);

    // Seed 70 unrelated cached commitments (> MAX_CACHE_DRAIN_ROOTS_PER_TICK)
    // plus one placed commitment at offset 8.
    for seed in 0..70_u8 {
        let unrelated = full.signed_tx(1, seed.wrapping_add(100));
        cache_bodies_at(&full.db, &unrelated, &[0]);
    }
    let target_tx = full.signed_tx(1, 0xFE);
    index_tx_at(&full.sm, &target_tx, 8, 8);
    cache_bodies_at(&full.db, &target_tx, &[0]);

    // Over 3 ticks the drain cursor advances past the first 64-root page,
    // displaces one peer-blocked frontier hole (preserving hot limit <= 4),
    // and flushes offset 8 to disk.
    for _ in 0..3 {
        full.orch.populate_request_queue_at(now);
        assert!(
            full.orch.hot_request_count() <= 4,
            "displacement must preserve max_pending_chunk_requests"
        );
        let _ = full.orch.dispatch_next();
        if full.sm.is_data_write_pending_at(off(8)) {
            break;
        }
    }
    assert!(
        full.sm.is_data_write_pending_at(off(8)),
        "full peer-blocked hot queue must still discover and flush cached offset 8 across scan pages"
    );

    // Verify repeated ticks without dispatch (e.g. under throttling) do not
    // accumulate duplicate entries in `ready_offsets` on PromotePending.
    let mut dup = Fixture::builder(32)
        .ledger(DataLedger::Submit)
        .total_chunks(32)
        .pending_limit(4)
        .build();
    let dup_tx = dup.signed_tx(2, 0xAB);
    index_tx_at(&dup.sm, &dup_tx, 4, 5);
    cache_bodies_at(&dup.db, &dup_tx, &[0, 1]);
    for _ in 0..5 {
        dup.orch.populate_request_queue_at(now);
    }
    let count_4 = dup
        .orch
        .ready_offsets
        .iter()
        .filter(|&&o| o == off(4))
        .count();
    let count_5 = dup
        .orch
        .ready_offsets
        .iter()
        .filter(|&&o| o == off(5))
        .count();
    assert_eq!(count_4, 1, "ready_offsets must not duplicate offset 4");
    assert_eq!(count_5, 1, "ready_offsets must not duplicate offset 5");

    // Verify WakeDelayed ahead of `retry_at` preserves `excluded` AND restores
    // the exact original `retry_at` without incrementing `retry_round` if local
    // cache still misses (so peer retries are never starved).
    let mut wake = Fixture::builder(32)
        .ledger(DataLedger::Submit)
        .total_chunks(32)
        .pending_limit(4)
        .build();
    let peer = wake.add_peer(44, 9144);
    let broken_tx = wake.signed_tx(1, 0xCD);
    index_tx_at(&wake.sm, &broken_tx, 7, 7);
    cache_bodies_at(&wake.db, &broken_tx, &[0]);
    let orig_retry_at = now + Duration::from_secs(60);
    wake.orch.chunk_requests.insert(
        off(7),
        ChunkRequest {
            excluded: HashSet::from([peer]),
            request_state: ChunkRequestState::Delayed {
                retry_at: orig_retry_at,
            },
            attempt_count: 3,
            retry_round: 3,
            ready_since: now,
            local_cache_miss: true,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            deferred_peer_retry_at: None,
        },
    );
    wake.orch.populate_request_queue_at(now);
    assert_eq!(*wake.state(7), ChunkRequestState::Pending);
    assert!(
        wake.req(7).excluded.contains(&peer),
        "early WakeDelayed must preserve peer exclusions until retry_at elapses"
    );
    assert_eq!(wake.req(7).deferred_peer_retry_at, Some(orig_retry_at));
    // Simulate a local-cache miss on dispatch: `dispatch_next` must restore the
    // exact original `retry_at` without extending backoff or hitting the peer.
    wake.orch
        .chunk_requests
        .get_mut(&off(7))
        .unwrap()
        .local_cache_miss = true;
    wake.orch.ready_offsets.retain(|&o| o == off(7));
    assert!(!wake.orch.dispatch_next());
    assert_eq!(
        *wake.state(7),
        ChunkRequestState::Delayed {
            retry_at: orig_retry_at
        }
    );
    assert_eq!(wake.req(7).retry_round, 3);
    assert!(wake.fetcher.request_log.read().unwrap().is_empty());
}
