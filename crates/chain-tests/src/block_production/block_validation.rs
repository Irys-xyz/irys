use crate::utils::{IrysNodeTest, TimeMode, solution_context};
use eyre::Result;
use irys_actors::block_discovery::{
    BlockDiscoveryError, BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl,
};
use irys_actors::block_tree_service::BlockTreeServiceMessage;
use irys_actors::block_validation::{
    PreValidationError, data_txs_are_valid, prevalidate_block, recover_validated_ingress_signers,
};
use irys_actors::services::ServiceSenders;
use irys_actors::test_helpers::build_test_service_senders;
use irys_actors::{BlockProdStrategy as _, ProductionStrategy};
use irys_chain::IrysNodeCtx;
use irys_domain::{BlockTreeReadGuard, EmaSnapshot, EpochSnapshot, StakeEntry};
use irys_types::{
    Base64, BlockBody, BoundedFee, CommitmentStatus, CommitmentTransaction, Compact as _, Config,
    ConsensusOptions, DataLedger, DataRoot, DataTransactionHeader, DataTransactionLedger, H256,
    H256List, IngressProofsList, IngressRoot, IrysBlockHeader, IrysTransactionCommon as _,
    NodeConfig, SealedBlock, SystemLedger, SystemTransactionLedger, U256, UnixTimestampMs,
    VersionDiscriminant as _,
    ingress::{IngressProof, generate_ingress_proof_from_root},
    irys::IrysSigner,
};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Test context that sets up a genesis node, produces a block, and gathers
/// the parent snapshots needed for prevalidation.
struct PrevalidationTestContext {
    node: IrysNodeTest<IrysNodeCtx>,
    config: NodeConfig,
    block: Arc<SealedBlock>,
    parent_block: IrysBlockHeader,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    parent_ema_snapshot: Arc<EmaSnapshot>,
}

impl PrevalidationTestContext {
    async fn start(config: NodeConfig, time_mode: Option<TimeMode>) -> Result<Self> {
        let mut builder = IrysNodeTest::new_genesis(config.clone());
        if let Some(mode) = time_mode {
            builder = builder.with_time_mode(mode);
        }
        let node = builder.start().await;

        let prod = ProductionStrategy {
            inner: node.node_ctx.block_producer_inner.clone(),
        };
        let (block, _, _) = prod
            .fully_produce_new_block_without_gossip(&solution_context(&node.node_ctx).await?)
            .await?
            .unwrap();

        let parent_block = node
            .get_block_by_height(block.header().height - 1)
            .await
            .expect("parent block");
        let parent_hash = parent_block.block_hash;
        let (parent_epoch_snapshot, parent_ema_snapshot) = {
            let read = node.node_ctx.block_tree_guard.read();
            (
                read.get_epoch_snapshot(&parent_hash)
                    .expect("epoch snapshot"),
                read.get_ema_snapshot(&parent_hash).expect("ema snapshot"),
            )
        };

        Ok(Self {
            node,
            config,
            block,
            parent_block,
            parent_epoch_snapshot,
            parent_ema_snapshot,
        })
    }

    async fn prevalidate(&self, block: &SealedBlock) -> Result<(), PreValidationError> {
        prevalidate_with_snapshots(
            &self.node,
            block,
            &self.parent_block,
            self.parent_epoch_snapshot.clone(),
            &self.parent_ema_snapshot,
        )
        .await
    }

    fn reseal_header(&self, header: IrysBlockHeader) -> Result<SealedBlock> {
        self.reseal_with_body(header, self.block.to_block_body())
    }

    fn reseal_with_body(
        &self,
        mut header: IrysBlockHeader,
        mut body: BlockBody,
    ) -> Result<SealedBlock> {
        self.config.signer().sign_block_header(&mut header)?;
        body.block_hash = header.block_hash;
        SealedBlock::new(header, body, self.node.node_ctx.config.consensus.chain_id)
    }

    fn reseal_single_data_tx(
        &self,
        ledger: DataLedger,
        tx: DataTransactionHeader,
        compute_root: bool,
        mutate_header: impl FnOnce(&mut IrysBlockHeader),
    ) -> Result<SealedBlock> {
        let mut header = (**self.block.header()).clone();
        let entry = &mut header.data_ledgers[ledger];
        entry.tx_ids = H256List(vec![tx.id()]);
        entry.tx_root = if compute_root {
            DataTransactionLedger::compute_tx_root(
                ledger.get_id(),
                std::slice::from_ref(&tx),
                self.config.consensus_config().chunk_size,
            )?
        } else {
            H256::zero()
        };
        mutate_header(&mut header);
        let mut body = self.block.to_block_body();
        body.data_transactions = vec![tx];
        self.reseal_with_body(header, body)
    }

    async fn stop(self) {
        self.node.stop().await;
    }
}

async fn prevalidate_with_snapshots(
    node: &IrysNodeTest<IrysNodeCtx>,
    block: &SealedBlock,
    parent: &IrysBlockHeader,
    epoch: Arc<EpochSnapshot>,
    ema: &EmaSnapshot,
) -> Result<(), PreValidationError> {
    let pool = Arc::new(irys_vdf::build_verification_pool(&node.node_ctx.config.vdf));
    prevalidate_block(
        block,
        parent,
        epoch,
        node.node_ctx.config.clone(),
        pool,
        node.node_ctx.reward_curve.clone(),
        ema,
    )
    .await
    .map(|_| ())
}

async fn prevalidate_against(
    node: &IrysNodeTest<IrysNodeCtx>,
    block: &SealedBlock,
    parent: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    let (epoch, ema) = {
        let read = node.node_ctx.block_tree_guard.read();
        (
            read.get_epoch_snapshot(&parent.block_hash)
                .expect("parent epoch snapshot"),
            read.get_ema_snapshot(&parent.block_hash)
                .expect("parent ema snapshot"),
        )
    };
    prevalidate_with_snapshots(node, block, parent, epoch, &ema).await
}

fn header_has_no_txs(header: &IrysBlockHeader) -> bool {
    header.data_ledgers.iter().all(|l| l.tx_ids.is_empty())
        && header.system_ledgers.iter().all(|l| l.tx_ids.is_empty())
}

fn signed_data_tx(
    config: &NodeConfig,
    ledger: DataLedger,
    data_size: u64,
    configure: impl FnOnce(&mut DataTransactionHeader),
) -> Result<DataTransactionHeader> {
    let consensus = config.consensus_config();
    let mut tx = DataTransactionHeader::new(&consensus);
    tx.data_size = data_size;
    tx.ledger_id = ledger.into();
    configure(&mut tx);
    tx.sign(&config.signer())
}

fn signed_publish_tx(config: &NodeConfig, data_root: H256) -> Result<DataTransactionHeader> {
    signed_data_tx(config, DataLedger::Publish, 1, |tx| {
        let fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
        tx.data_root = DataRoot(data_root);
        tx.term_fee = fee;
        tx.perm_fee = Some(fee);
    })
}

fn config_with_consensus(
    base: &NodeConfig,
    mutate: impl FnOnce(&mut irys_types::ConsensusConfig),
) -> Config {
    let mut consensus = base.consensus_config();
    mutate(&mut consensus);
    let mut node_config = base.clone();
    node_config.consensus = ConsensusOptions::Custom(consensus);
    Config::new_with_random_peer_id(node_config)
}

fn mock_data_txs(count: usize) -> Vec<DataTransactionHeader> {
    let config = NodeConfig::testing();
    (0..count)
        .map(|i| {
            signed_data_tx(&config, DataLedger::Publish, 0, |tx| {
                tx.data_root = DataRoot(H256::from_low_u64_be(i as u64));
            })
            .expect("Failed to sign test transaction")
        })
        .collect()
}

fn mock_commitment_txs(count: usize) -> Vec<CommitmentTransaction> {
    let config = NodeConfig::testing();
    let (signer, consensus) = (config.signer(), config.consensus_config());
    (0..count)
        .map(|i| {
            CommitmentTransaction::new_stake(&consensus, H256::from_low_u64_be(i as u64))
                .sign(&signer)
                .expect("Failed to sign test transaction")
        })
        .collect()
}

fn spawn_block_tree_guard_service(block_tree_guard: BlockTreeReadGuard) -> ServiceSenders {
    let (service_senders, mut service_receivers) = build_test_service_senders();
    tokio::spawn(async move {
        while let Some(msg) = service_receivers.block_tree.recv().await {
            let BlockTreeServiceMessage::GetBlockTreeReadGuard { response } = msg.inner else {
                continue;
            };
            let _ = response.send(block_tree_guard.clone());
        }
    });
    service_senders
}

/// Inserts `block` into `node`'s block tree under its parent's snapshots, recovers
/// validated ingress signers, and invokes `data_txs_are_valid`.
async fn add_and_validate_data_txs(
    node: &IrysNodeTest<IrysNodeCtx>,
    config_override: &Config,
    service_senders: &ServiceSenders,
    block: &Arc<SealedBlock>,
) -> Result<Result<(), PreValidationError>> {
    let (parent_epoch_snapshot, parent_ema_snapshot) = {
        let mut tree = node.node_ctx.block_tree_guard.write();
        let parent_hash = block.header().previous_block_hash;
        let commitment_snapshot = tree
            .get_commitment_snapshot(&parent_hash)
            .expect("parent commitment snapshot");
        let epoch_snapshot = tree
            .get_epoch_snapshot(&parent_hash)
            .expect("parent epoch snapshot");
        let ema_snapshot = tree
            .get_ema_snapshot(&parent_hash)
            .expect("parent ema snapshot");
        tree.add_block(
            block,
            commitment_snapshot,
            Arc::clone(&epoch_snapshot),
            Arc::clone(&ema_snapshot),
        )?;
        (epoch_snapshot, ema_snapshot)
    };
    let signer_pool = Arc::new(irys_vdf::build_verification_pool(&config_override.vdf));
    let validated_ingress_signers = recover_validated_ingress_signers(
        block,
        Arc::clone(&parent_epoch_snapshot),
        config_override.clone(),
        signer_pool,
    )
    .await?;
    Ok(data_txs_are_valid(
        config_override,
        service_senders,
        block.header(),
        &node.node_ctx.db,
        &node.node_ctx.block_tree_guard,
        block.transactions(),
        parent_epoch_snapshot,
        parent_ema_snapshot,
        &node.node_ctx.storage_modules_guard,
        validated_ingress_signers,
    )
    .await)
}

fn capacity_config() -> NodeConfig {
    NodeConfig::testing().with_consensus(|consensus| {
        consensus.mempool.max_data_txs_per_block = 110;
        consensus.mempool.max_publish_txs_per_block = 110;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 10;
        consensus.hardforks.frontier.max_ingress_proofs_per_tx = 20;
        consensus
            .hardforks
            .frontier
            .max_ingress_proofs_per_signer_per_tx = 8;
        consensus.hardforks.frontier.max_ingress_proofs_per_block = 2_200;
    })
}

fn build_capacity_block(ctx: &mut PrevalidationTestContext) -> Result<Arc<SealedBlock>> {
    const TX_COUNT: usize = 110;
    const SIGNER_COUNT: usize = 10;
    let config = &ctx.node.node_ctx.config;
    let consensus = &config.consensus;
    let mut proof_signers = vec![ctx.config.signer()];
    proof_signers.extend((1..SIGNER_COUNT).map(|_| ctx.config.new_random_signer()));
    proof_signers.sort_by_key(IrysSigner::address);
    let snapshot = Arc::make_mut(&mut ctx.parent_epoch_snapshot);
    for signer in &proof_signers {
        snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );
    }
    let partition_chunks = snapshot.partition_chunks();
    let chunks_per_tx = partition_chunks.checked_mul(2).expect("two-slot chunks");
    let data_size = chunks_per_tx
        .checked_mul(consensus.chunk_size)
        .expect("two-slot data size");
    let mut header = (**ctx.block.header()).clone();
    let timestamp = header.timestamp_secs();
    let ema = ctx.parent_ema_snapshot.ema_for_public_pricing();
    let term_fee = config.required_term_fee_at(
        DataLedger::Publish,
        timestamp,
        header.height,
        data_size,
        ema,
    )?;
    let perm_fee =
        config.required_publish_perm_fee_at(timestamp, data_size, ema, term_fee, term_fee)?;
    let (mut txs, mut proof_groups) = (Vec::with_capacity(TX_COUNT), Vec::with_capacity(TX_COUNT));
    for tx_index in 0..TX_COUNT {
        let mut tx = DataTransactionHeader::new(consensus);
        tx.anchor = ctx.parent_block.block_hash;
        tx.data_root = DataRoot(H256::from_low_u64_be(tx_index as u64 + 1));
        tx.data_size = data_size;
        tx.ledger_id = DataLedger::Submit as u32;
        tx.term_fee = term_fee.into();
        tx.perm_fee = Some(perm_fee.amount.into());
        let tx = tx.sign(&ctx.config.signer())?;
        let mut proofs = Vec::with_capacity(20);
        for &(chunk_start, chunk_end) in &[(0, partition_chunks), (partition_chunks, chunks_per_tx)]
        {
            for (signer_index, signer) in proof_signers.iter().enumerate() {
                let root_seed =
                    u64::try_from(tx_index * 20 + signer_index)? + u64::from(chunk_start != 0) + 1;
                proofs.push(
                    generate_ingress_proof_from_root(
                        signer,
                        tx.id,
                        tx.data_root,
                        tx.data_size,
                        u32::try_from(chunk_start)?,
                        u32::try_from(chunk_end)?,
                        IngressRoot(H256::from_low_u64_be(root_seed)),
                        consensus.chain_id,
                        ctx.parent_block.block_hash,
                    )?
                    .to_block_proof(),
                );
            }
        }
        proof_groups.push(proofs);
        txs.push(tx);
    }
    assert_eq!(proof_groups.iter().map(Vec::len).sum::<usize>(), 2_200);
    let tx_ids = H256List(txs.iter().map(|tx| tx.id).collect());
    let added_chunks = u64::try_from(TX_COUNT)? * chunks_per_tx;
    for ledger_kind in [DataLedger::Submit, DataLedger::Publish] {
        let tx_root = DataTransactionLedger::compute_tx_root(
            ledger_kind.get_id(),
            &txs,
            consensus.chunk_size,
        )?;
        let is_v2 = matches!(header, IrysBlockHeader::V2(_));
        let ledger = &mut header.data_ledgers[ledger_kind];
        ledger.tx_ids = tx_ids.clone();
        ledger.tx_root = tx_root;
        ledger.total_chunks = ctx.parent_block.data_ledgers[ledger_kind]
            .total_chunks
            .saturating_add(added_chunks);
        if is_v2 {
            ledger.block_chunks = Some(added_chunks);
        }
        if ledger_kind == DataLedger::Publish {
            ledger.proofs = Some(IngressProofsList(proof_groups.clone()));
            ledger.required_proof_count = Some(10);
        }
    }
    let mut body = ctx.block.to_block_body();
    body.data_transactions = txs;
    Ok(Arc::new(ctx.reseal_with_body(header, body)?))
}

// =============================================================================
// Tests
// =============================================================================

#[test_log::test(tokio::test)]
async fn ingress_proof_block_cap_passes_and_one_more_precedes_other_work() -> Result<()> {
    let mut ctx = PrevalidationTestContext::start(capacity_config(), None).await?;
    let block = build_capacity_block(&mut ctx)?;
    let timestamp = block.header().timestamp_secs();
    let consensus = &ctx.node.node_ctx.config.consensus;
    let max_per_tx = usize::from(consensus.hardforks.max_ingress_proofs_per_tx_at(timestamp));
    let max_per_block = usize::from(
        consensus
            .hardforks
            .max_ingress_proofs_per_block_at(timestamp),
    );
    let groups = block.header().data_ledgers[DataLedger::Publish]
        .proofs
        .as_ref()
        .expect("capacity proofs");
    assert_eq!(max_per_tx, 20);
    assert_eq!(max_per_block, 2_200);
    assert!(groups.iter().all(|group| group.len() == max_per_tx));
    assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), max_per_block);

    ctx.prevalidate(&block).await?;
    block
        .header()
        .check_v2_admission_bounds(consensus)
        .expect("a proof-cap block that prevalidation accepts must pass admission");
    let mut compact = Vec::new();
    block.header().to_compact(&mut compact);
    let json = serde_json::to_vec(block.header())?;
    eprintln!(
        "valid ingress cap header: compact={} bytes, json={} bytes",
        compact.len(),
        json.len()
    );

    let mut header = (**block.header()).clone();
    header.data_ledgers[DataLedger::Publish]
        .proofs
        .as_mut()
        .expect("capacity proofs")
        .0
        .last_mut()
        .expect("capacity proof group")
        .push(IngressProof::default().to_block_proof());
    header.poa = Default::default();
    header.vdf_limiter_info.seed = H256::repeat_byte(0xee);
    let over_cap = Arc::new(ctx.reseal_with_body(header, block.to_block_body())?);
    let over_cap_hash = over_cap.header().block_hash;
    assert_eq!(
        ctx.prevalidate(&over_cap).await,
        Err(PreValidationError::TooManyIngressProofs {
            max: 2_200,
            got: 2_201,
        })
    );
    assert!(
        !irys_actors::block_validation::prevalidation_post_ingress_cap_work_seen(over_cap_hash),
        "PoA/VDF work started for an over-cap block"
    );
    let discovery =
        BlockDiscoveryFacadeImpl::new(ctx.node.node_ctx.service_senders.block_discovery.clone());
    assert!(matches!(
        discovery.handle_block(over_cap, false).await,
        Err(BlockDiscoveryError::BlockValidationError(
            PreValidationError::TooManyIngressProofs {
                max: 2_200,
                got: 2_201
            }
        ))
    ));
    assert!(
        !irys_actors::block_discovery::discovery_post_ingress_cap_work_seen(over_cap_hash),
        "group decoding or anchor work started for an over-cap block"
    );
    ctx.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
#[ignore = "manual optimized signer-recovery capacity measurement"]
async fn ingress_proof_cap_real_recovery_benchmark() -> Result<()> {
    let mut ctx = PrevalidationTestContext::start(capacity_config(), None).await?;
    let block = build_capacity_block(&mut ctx)?;
    let pool = Arc::new(irys_vdf::build_verification_pool(
        &ctx.node.node_ctx.config.vdf,
    ));
    let threads = pool.current_num_threads();
    let started = std::time::Instant::now();
    let artifact = recover_validated_ingress_signers(
        &block,
        Arc::clone(&ctx.parent_epoch_snapshot),
        ctx.node.node_ctx.config.clone(),
        pool,
    )
    .await?;
    let elapsed = started.elapsed();
    assert_eq!(artifact.proof_ids.len(), 2_200);
    eprintln!("real ingress recovery: elapsed={elapsed:?}, threads={threads}");
    ctx.stop().await;
    Ok(())
}

/// Re-sign `header` as `version`.
///
/// Canonical checks and the chunk-hash check run before the version check.
/// A version 2 capacity header has no ledger id and no chunk. A version 1
/// capacity header has a chunk whose hash is `chunk_hash`.
fn reseal_as_version(
    signer: &IrysSigner,
    header: IrysBlockHeader,
    version: u8,
    chain_id: u64,
    chunk_size: usize,
) -> Result<SealedBlock> {
    let mut inner = match header {
        IrysBlockHeader::V1(inner) | IrysBlockHeader::V2(inner) => inner,
    };
    let capacity = inner.poa.tx_path.is_none() && inner.poa.data_path.is_none();
    if version == 2 {
        if inner.poa.ledger_id.is_some() && !inner.poa.is_data_poa() {
            inner.poa.ledger_id = None;
        }
        if capacity {
            inner.poa.chunk = None;
        }
        inner.vdf_limiter_info.vdf_difficulty = None;
        inner.vdf_limiter_info.next_vdf_difficulty = None;
        inner.system_ledgers.retain(|l| !l.tx_ids.is_empty());
    } else if capacity && inner.poa.chunk.is_none() {
        let bytes = vec![0_u8; chunk_size];
        inner.chunk_hash = H256(irys_types::hash_sha256(&bytes));
        inner.poa.chunk = Some(Base64(bytes));
    }
    for dl in &mut inner.data_ledgers {
        dl.block_chunks = (version == 2).then_some(0);
    }
    let mut header = if version == 2 {
        IrysBlockHeader::V2(inner)
    } else {
        IrysBlockHeader::V1(inner)
    };
    signer.sign_block_header(&mut header)?;
    let body = BlockBody {
        block_hash: header.block_hash,
        ..BlockBody::default()
    };
    SealedBlock::new(header, body, chain_id)
}

/// Activation block E stays version 1. Its child is version 2. A reseal that
/// swaps those versions still seals, and prevalidation reports the version.
#[test_log::test(tokio::test)]
async fn prevalidation_rejects_a_resealed_wrong_header_version() -> Result<()> {
    let mut config = NodeConfig::testing_with_epochs(4);
    {
        let consensus = config.consensus.get_mut();
        consensus.entropy_packing_iterations = 1;
        let activation = super::partition_resize::activation_after_genesis(consensus);
        let fission = consensus
            .hardforks
            .fission
            .as_mut()
            .expect("testing schedules fission");
        // Keep the testing geometry. Only the activation time moves, so E is
        // the first epoch block after genesis.
        fission.activation_timestamp = activation;
        fission.entropy_packing_iterations = 1;
    }

    let node = IrysNodeTest::new_genesis(config.clone())
        .start_and_wait_for_packing("VERSION", 60)
        .await;
    node.mine_blocks(5).await?;

    let epoch_block = node.get_block_by_height(4).await?;
    let child = node.get_block_by_height(5).await?;
    assert_eq!(epoch_block.version(), 1);
    assert_eq!(child.version(), 2);
    assert!(header_has_no_txs(&epoch_block));
    assert!(header_has_no_txs(&child));

    let chain_id = node.node_ctx.config.consensus.chain_id;
    let chunk_size = usize::try_from(node.node_ctx.config.consensus.chunk_size)?;
    let signer = config.signer();
    let epoch_as_v2 = reseal_as_version(&signer, epoch_block, 2, chain_id, chunk_size)?;
    let child_as_v1 = reseal_as_version(&signer, child, 1, chain_id, chunk_size)?;

    let epoch_parent = node.get_block_by_height(3).await?;
    let child_parent = node.get_block_by_height(4).await?;
    for (block, parent, expected, got) in [
        (&epoch_as_v2, &epoch_parent, 1, 2),
        (&child_as_v1, &child_parent, 2, 1),
    ] {
        assert_eq!(
            prevalidate_against(&node, block, parent).await,
            Err(PreValidationError::BlockHeaderVersionMismatch { expected, got })
        );
    }

    node.stop().await;
    Ok(())
}

/// A header that prevalidation accepts is inside the admission bounds.
/// The cases are a produced block: the four-ledger list, the two-ledger list,
/// and an epoch-boundary block. The proof cap is the separate capacity block.
#[test_log::test(tokio::test)]
async fn produced_headers_that_prevalidate_pass_admission() -> Result<()> {
    let full_ids: Vec<u32> = DataLedger::ALL.iter().map(DataLedger::get_id).collect();
    let pre_cascade_ids = vec![DataLedger::Publish.get_id(), DataLedger::Submit.get_id()];
    let cases: [(&str, fn(&mut NodeConfig), &[u32], bool); 3] = [
        ("four-ledger", |_| {}, &full_ids, false),
        (
            "two-ledger",
            |cfg| cfg.consensus.get_mut().hardforks.cascade = None,
            &pre_cascade_ids,
            false,
        ),
        (
            "epoch-boundary",
            |cfg| cfg.consensus.get_mut().epoch.num_blocks_in_epoch = 1,
            &full_ids,
            true,
        ),
    ];

    for (label, configure, expected_ids, expect_epoch) in cases {
        let mut config = NodeConfig::testing();
        configure(&mut config);
        let ctx = PrevalidationTestContext::start(config, None).await?;
        let header = ctx.block.header();
        let consensus = &ctx.node.node_ctx.config.consensus;
        let ids: Vec<u32> = header.data_ledgers.iter().map(|l| l.ledger_id).collect();
        assert_eq!(header.version(), 2, "{label}");
        assert_eq!(ids, expected_ids, "{label}");
        assert_eq!(
            header
                .height
                .is_multiple_of(consensus.epoch.num_blocks_in_epoch),
            expect_epoch,
            "{label}"
        );
        if expect_epoch {
            assert_eq!(header.height, 1);
            assert!(
                header_has_no_txs(header),
                "the epoch fixture must stay inside the zero commitment ceiling"
            );
        }
        ctx.prevalidate(&ctx.block).await?;
        header
            .check_v2_admission_bounds(consensus)
            .unwrap_or_else(|err| {
                panic!("the {label} block must pass admission after prevalidation: {err}")
            });
        ctx.stop().await;
    }
    Ok(())
}

/// Two ordinary blocks each hold one stake. The next epoch block carries both.
/// Admission must use the epoch ceiling. The ordinary ceiling is one.
#[test_log::test(tokio::test)]
async fn epoch_rollup_of_two_capped_commitment_blocks_passes_admission() -> Result<()> {
    let commitment_ids = |header: &IrysBlockHeader| -> Vec<H256> {
        header
            .system_ledgers
            .iter()
            .find(|l| l.ledger_id == SystemLedger::Commitment.get_id())
            .map(|l| l.tx_ids.0.clone())
            .unwrap_or_default()
    };

    let (blocks_in_epoch, per_block) = (3_u64, 1_u64);
    let mut config = NodeConfig::testing_with_epochs(usize::try_from(blocks_in_epoch)?);
    config
        .consensus
        .get_mut()
        .mempool
        .max_commitment_txs_per_block = per_block;
    let (signer_a, signer_b) = (config.new_random_signer(), config.new_random_signer());
    config.fund_genesis_accounts([&signer_a, &signer_b]);
    let node = IrysNodeTest::new_genesis(config).start().await;

    let mut stake_ids = Vec::new();
    for signer in [&signer_a, &signer_b] {
        stake_ids.push(
            node.post_stake_commitment_signed_by(signer, None)
                .await?
                .id(),
        );
    }
    node.wait_for_mempool_commitment_txs(stake_ids, 10).await?;

    let mut ordinary = Vec::new();
    let mut epoch_header = None;
    for height in 1..=blocks_in_epoch {
        let header = node.mine_block().await?;
        assert_eq!(header.height, height);
        if height < blocks_in_epoch {
            let ids = commitment_ids(&header);
            assert_eq!(ids.len(), usize::try_from(per_block)?);
            ordinary.extend(ids);
        } else {
            epoch_header = Some(header);
        }
    }
    let epoch_header = epoch_header.expect("epoch block");
    let epoch_ids = commitment_ids(&epoch_header);
    let (mut expected, mut got) = (ordinary, epoch_ids.clone());
    expected.sort();
    got.sort();
    assert_eq!(got, expected);
    assert_eq!(
        epoch_ids.len(),
        usize::try_from(per_block * (blocks_in_epoch - 1))?
    );
    assert!(epoch_ids.len() > usize::try_from(per_block)?);

    let parent = node.get_block_by_height(epoch_header.height - 1).await?;
    // The epoch list is the parent's snapshot. Those rows reach the commitment
    // table only after migration, which is still behind this tip.
    let available = node
        .node_ctx
        .block_tree_guard
        .read()
        .get_commitment_snapshot(&parent.block_hash)?
        .get_epoch_commitments();
    let commitment_transactions = epoch_ids
        .iter()
        .map(|id| {
            available
                .iter()
                .find(|tx| tx.id() == *id)
                .cloned()
                .ok_or_else(|| eyre::eyre!("commitment {id} is missing from the parent snapshot"))
        })
        .collect::<Result<Vec<_>>>()?;
    let body = BlockBody {
        block_hash: epoch_header.block_hash,
        commitment_transactions,
        ..BlockBody::default()
    };
    let epoch_block =
        SealedBlock::new(epoch_header, body, node.node_ctx.config.consensus.chain_id)?;
    prevalidate_against(&node, &epoch_block, &parent).await?;
    epoch_block
        .header()
        .check_v2_admission_bounds(&node.node_ctx.config.consensus)
        .expect("the epoch rollup must pass admission after prevalidation");
    node.stop().await;
    Ok(())
}

/// Consolidates all single-block prevalidation mutation cases, future-timestamp
/// rejection (`TimeMode::Real`), and Submit-targeted `data_txs_are_valid`
/// rejection onto a single `PrevalidationTestContext`.
#[test_log::test(tokio::test)]
async fn prevalidation_block_mutations_and_future_timestamp() -> Result<()> {
    // pin Real: drift rejection is now()-relative; pin Real so "future" is meaningful.
    let ctx = PrevalidationTestContext::start(NodeConfig::testing(), Some(TimeMode::Real)).await?;
    ctx.node.gossip_disable();

    // 0a. Canonical header rules (testing consensus activates fission at 0 => version 2)
    {
        use PreValidationError as E;
        assert_eq!(ctx.block.header().version(), 2);
        let (submit, publish, commit) = (
            DataLedger::Submit.into(),
            DataLedger::Publish.into(),
            SystemLedger::Commitment.into(),
        );
        let cases: [(fn(&mut IrysBlockHeader), PreValidationError); 6] = [
            (
                |h| h.data_ledgers[DataLedger::Submit].proofs = Some(IngressProofsList(vec![])),
                E::NonPublishLedgerHasIngressProofFields { ledger_id: submit },
            ),
            (
                |h| {
                    h.vdf_limiter_info.vdf_difficulty = Some(0);
                    h.vdf_limiter_info.next_vdf_difficulty = Some(7);
                },
                E::VDFCheckpointsInvalid(
                    "v2 header must leave vdf_difficulty and next_vdf_difficulty unset".to_owned(),
                ),
            ),
            (
                |h| h.data_ledgers[DataLedger::Publish].expires = Some(0),
                E::TermLedgerExpiryMismatch {
                    ledger_id: publish,
                    expected: None,
                    actual: Some(0),
                },
            ),
            (
                |h| {
                    h.poa.ledger_id = None;
                    h.poa.tx_path = Some(Base64(vec![1, 2, 3]));
                },
                E::PoALedgerIdMissing,
            ),
            (
                |h| {
                    h.poa.ledger_id = Some(u32::from(DataLedger::Submit));
                    h.poa.tx_path = None;
                    h.poa.data_path = None;
                },
                E::PoACapacityLedgerId,
            ),
            (
                |h| {
                    h.system_ledgers.push(SystemTransactionLedger {
                        ledger_id: SystemLedger::Commitment.into(),
                        tx_ids: H256List::new(),
                    });
                },
                E::SystemLedgerEmpty { ledger_id: commit },
            ),
        ];
        for (mutate, expected) in cases {
            let mut header = (**ctx.block.header()).clone();
            mutate(&mut header);
            assert_eq!(
                ctx.prevalidate(&ctx.reseal_header(header)?).await,
                Err(expected)
            );
        }
    }

    // 0b. Publish ledger proof fields have one canonical form
    {
        let honest_publish = &ctx.block.header().data_ledgers[DataLedger::Publish];
        assert!(honest_publish.tx_ids.is_empty());
        assert!(honest_publish.proofs.is_none());
        let required_proof_count = honest_publish
            .required_proof_count
            .expect("the producer writes N on an empty Publish ledger");
        ctx.prevalidate(&ctx.block).await?;

        // Fission pins even an empty Publish ledger to exactly Some(N), so there is
        // only one canonical encoding of the stake-clamped count.
        for count in [None, Some(required_proof_count + 1)] {
            let mut header = (**ctx.block.header()).clone();
            header.data_ledgers[DataLedger::Publish].required_proof_count = count;
            assert_eq!(
                ctx.prevalidate(&ctx.reseal_header(header)?).await,
                Err(PreValidationError::IngressProofCountMismatch {
                    expected: usize::from(required_proof_count),
                    actual: count.map_or(0, usize::from),
                })
            );
        }

        let mut header = (**ctx.block.header()).clone();
        header.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(vec![]));
        assert_eq!(
            ctx.prevalidate(&ctx.reseal_header(header)?).await,
            Err(PreValidationError::PublishLedgerProofCountMismatch {
                proof_count: 0,
                tx_count: 0,
            })
        );

        let tx = signed_publish_tx(&ctx.config, H256::repeat_byte(0x51))?;
        let block = ctx.reseal_single_data_tx(DataLedger::Publish, tx, true, |header| {
            let publish = &mut header.data_ledgers[DataLedger::Publish];
            publish.proofs = None;
            publish.required_proof_count = Some(required_proof_count);
            header.poa.chunk = None;
        })?;
        assert_eq!(
            ctx.prevalidate(&block).await,
            Err(PreValidationError::IngressProofsMissing)
        );
    }

    // 1. Tampered VDF seeds (make them parent-inconsistent)
    {
        let mut tampered_header = (**ctx.block.header()).clone();
        tampered_header.vdf_limiter_info.seed.0[0] ^= 0xFF;
        let err_msg = ctx
            .prevalidate(&ctx.reseal_header(tampered_header)?)
            .await
            .expect_err("pre-validation should fail for tampered VDF seeds")
            .to_string();
        assert!(
            err_msg.contains("Seed data is invalid"),
            "error message should indicate the seed mismatch: {err_msg}"
        );
    }

    // 2–3. Too many data txs in Submit / Publish ledgers
    {
        let consensus = ctx.config.consensus_config();
        for (ledger, max, expected) in [
            (
                DataLedger::Submit,
                consensus.mempool.max_data_txs_per_block as usize,
                PreValidationError::TooManyDataTxs {
                    max: consensus.mempool.max_data_txs_per_block,
                    got: consensus.mempool.max_data_txs_per_block as usize + 1,
                },
            ),
            (
                DataLedger::Publish,
                consensus.mempool.max_publish_txs_per_block as usize,
                PreValidationError::TooManyPublishTxs {
                    max: consensus.mempool.max_publish_txs_per_block,
                    got: consensus.mempool.max_publish_txs_per_block as usize + 1,
                },
            ),
        ] {
            let txs = mock_data_txs(max + 1);
            let mut header = (**ctx.block.header()).clone();
            header.data_ledgers[ledger].tx_ids = H256List(txs.iter().map(|tx| tx.id).collect());
            let mut body = ctx.block.to_block_body();
            body.data_transactions = txs;
            assert_eq!(
                ctx.prevalidate(&ctx.reseal_with_body(header, body)?).await,
                Err(expected)
            );
        }
    }

    // 4. Publish cap ignores Submit txs
    {
        let max = ctx
            .config
            .consensus_config()
            .mempool
            .max_publish_txs_per_block as usize;
        let mut publish_txs = mock_data_txs(max + 1);
        let submit_tx = publish_txs.pop().expect("max + 1 mock txs");
        let mut header = (**ctx.block.header()).clone();
        header.data_ledgers[DataLedger::Publish].tx_ids =
            H256List(publish_txs.iter().map(|tx| tx.id).collect());
        header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![submit_tx.id]);
        let mut body = ctx.block.to_block_body();
        body.data_transactions = publish_txs;
        body.data_transactions.push(submit_tx);
        // The mock txs fail a later check. Only the cap result matters here.
        let result = ctx.prevalidate(&ctx.reseal_with_body(header, body)?).await;
        assert!(
            !matches!(result, Err(PreValidationError::TooManyPublishTxs { .. })),
            "Publish cap must count only Publish txs, got {result:?}"
        );
    }

    // 5. Ledger tx_root mismatch
    {
        let mut header = (**ctx.block.header()).clone();
        let bogus = H256::from_low_u64_be(0xDEAD_BEEF);
        let ledger = &mut header.data_ledgers[DataLedger::Submit];
        assert_ne!(
            ledger.tx_root, bogus,
            "test value must differ from real root"
        );
        ledger.tx_root = bogus;
        assert!(matches!(
            ctx.prevalidate(&ctx.reseal_header(header)?).await,
            Err(PreValidationError::TxRootMismatch { ledger_id, .. })
                if ledger_id == DataLedger::Submit as u32
        ));
    }

    // 6. Peer-supplied required proof count differs from consensus N
    //    (IngressProofCountMismatch guard). V2 proof lists have variable length
    //    because one signer may cover a tx with several range proofs, so the
    //    guard pins `required_proof_count` to N before group decoding or
    //    signature recovery.
    {
        let tx = signed_publish_tx(&ctx.config, H256::from_low_u64_be(0x0CE_CAFE_u64))?;
        let bad_block = ctx.reseal_single_data_tx(DataLedger::Publish, tx, true, |header| {
            let publish = &mut header.data_ledgers[DataLedger::Publish];
            publish.total_chunks = 1;
            publish.proofs = Some(IngressProofsList(vec![vec![
                IngressProof::default().to_block_proof(),
                IngressProof::default().to_block_proof(),
            ]]));
            // Testing consensus requires N = 1. If this pin ran after group
            // decoding, the default proofs would first fail with another error and
            // hide the count mismatch.
            publish.required_proof_count = Some(2);
        })?;
        assert_eq!(
            ctx.prevalidate(&bad_block).await,
            Err(PreValidationError::IngressProofCountMismatch {
                expected: 1,
                actual: 2,
            })
        );
    }

    // 7–10. Single-Submit-tx structural rejections
    {
        let consensus = ctx.config.consensus_config();
        let (lid, max_c, cid) = (
            DataLedger::Submit as u32,
            consensus.mempool.max_data_tx_chunks,
            consensus.chain_id,
        );
        let submit_cases: [(
            u64,
            bool,
            fn(&mut DataTransactionHeader, u64),
            fn(u32, H256, u64, u64) -> PreValidationError,
        ); 4] = [
            // 7. Zero-size data tx (tree cannot contain a zero-size leaf, so root stays zero)
            (
                0,
                false,
                |_, _| {},
                |ledger_id, txid, _, _| PreValidationError::ZeroSizeDataTx { ledger_id, txid },
            ),
            // 8. Prefix size exceeds data size
            (
                100,
                true,
                |t, _| t.prefix_size = 101,
                |ledger_id, txid, _, _| PreValidationError::PrefixSizeExceedsDataSize {
                    ledger_id,
                    txid,
                    prefix_size: 101,
                    data_size: 100,
                },
            ),
            // 9. Oversize data tx
            (
                (max_c + 1) * consensus.chunk_size,
                true,
                |_, _| {},
                |ledger_id, txid, max_chunks, _| PreValidationError::DataSizeExceedsMax {
                    ledger_id,
                    txid,
                    chunks: max_chunks + 1,
                    max_chunks,
                },
            ),
            // 10. Data tx chain_id mismatch
            (
                100,
                true,
                |t, cid| t.chain_id = cid + 1,
                |ledger_id, txid, _, expected| PreValidationError::DataTxChainIdMismatch {
                    ledger_id,
                    txid,
                    expected,
                    actual: expected + 1,
                },
            ),
        ];
        for (data_size, compute_root, mutate, expected_err) in submit_cases {
            let tx = signed_data_tx(&ctx.config, DataLedger::Submit, data_size, |t| {
                mutate(t, cid)
            })?;
            let txid = tx.id();
            let block = ctx.reseal_single_data_tx(DataLedger::Submit, tx, compute_root, |_| {})?;
            assert_eq!(
                ctx.prevalidate(&block).await,
                Err(expected_err(lid, txid, max_c, cid))
            );
        }
    }

    // 11. Too many commitment txs
    {
        let max = ctx
            .config
            .consensus_config()
            .mempool
            .max_commitment_txs_per_block as usize;
        let excessive_txs = mock_commitment_txs(max + 1);
        let tx_ids = H256List(
            excessive_txs
                .iter()
                .map(CommitmentTransaction::id)
                .collect(),
        );
        let mut header = (**ctx.block.header()).clone();
        // An empty mempool yields a block without a Commitment ledger; add one so the cap check runs.
        if let Some(ledger) = header
            .system_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == SystemLedger::Commitment as u32)
        {
            ledger.tx_ids = tx_ids;
        } else {
            header.system_ledgers.push(SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment as u32,
                tx_ids,
            });
        }
        let mut body = ctx.block.to_block_body();
        body.commitment_transactions = excessive_txs;
        assert_eq!(
            ctx.prevalidate(&ctx.reseal_with_body(header, body)?).await,
            Err(PreValidationError::TooManyCommitmentTxs {
                max: max as u64,
                got: max + 1,
            })
        );
    }

    // 12. PoA chunk length (too long -> PoAChunkTooLong; too short -> PoAChunkHashMismatch)
    {
        let max_len = usize::try_from(ctx.config.consensus_config().chunk_size).unwrap();
        // A version 2 capacity header has no chunk. A data PoA carries one, so
        // the length check has bytes to measure.
        let mut base = (**ctx.block.header()).clone();
        if base.poa.chunk.is_none() {
            base.poa.ledger_id = Some(DataLedger::Publish.into());
            base.poa.tx_path = Some(Base64(vec![0x11; 16]));
            base.poa.data_path = Some(Base64(vec![0x22; 16]));
            let bytes = vec![0xA5; max_len];
            base.chunk_hash = H256(irys_types::hash_sha256(&bytes));
            base.poa.chunk = Some(Base64(bytes));
        }
        let original = base
            .poa
            .chunk
            .clone()
            .expect("header has a PoA chunk to measure")
            .0;
        assert_eq!(original.len(), max_len);

        let mut long_header = base.clone();
        let mut long_bytes = original.clone();
        long_bytes.push(0);
        // Version 2 seal requires sha256(chunk) == chunk_hash. The length
        // check still runs before that compare.
        long_header.chunk_hash = H256(irys_types::hash_sha256(&long_bytes));
        long_header.poa.chunk = Some(Base64(long_bytes));
        let long_result = ctx.prevalidate(&ctx.reseal_header(long_header)?).await;
        assert!(
            matches!(
                long_result,
                Err(PreValidationError::PoAChunkTooLong { got, limit, .. })
                    if got == max_len + 1 && limit == max_len
            ),
            "oversized chunk must fail length before chunk_hash, got {long_result:?}"
        );

        let mut short_header = base;
        let mut short_bytes = original;
        short_bytes.pop();
        short_header.poa.chunk = Some(Base64(short_bytes));
        // Version 2 seal refuses a chunk whose hash is not chunk_hash. The
        // short chunk must still reach the prevalidation hash check.
        let short_block = match &short_header {
            IrysBlockHeader::V1(_) => ctx.reseal_header(short_header)?,
            IrysBlockHeader::V2(_) => {
                ctx.config.signer().sign_block_header(&mut short_header)?;
                SealedBlock::new_unchecked(
                    Arc::new(short_header),
                    ctx.block.transactions().as_ref().clone(),
                )
            }
        };
        let short_result = ctx.prevalidate(&short_block).await;
        assert!(
            matches!(
                short_result,
                Err(PreValidationError::PoAChunkHashMismatch { .. })
            ),
            "a short chunk must not be PoAChunkTooLong, got {short_result:?}"
        );
    }

    // 13. Future block timestamp rejection (`TimeMode::Real`)
    {
        use irys_actors::{
            BlockProdStrategy, BlockProducerInner, async_trait,
            block_producer::{BlockProductionError, MempoolTxsBundle},
            block_reward::BlockRewardSplit,
            reth_ethereum_primitives::Block as EthBlock,
        };
        use irys_types::{
            AdjustmentStats, IrysAddress,
            block_production::SolutionContext,
            storage_pricing::{Amount, phantoms::Irys},
        };
        use reth::{core::primitives::SealedBlock as RethSealedBlock, payload::EthBuiltPayload};

        struct EvilBlockProdStrategy {
            prod: ProductionStrategy,
            ts: UnixTimestampMs,
        }

        #[async_trait::async_trait]
        impl BlockProdStrategy for EvilBlockProdStrategy {
            fn inner(&self) -> &BlockProducerInner {
                &self.prod.inner
            }
            async fn create_evm_block(
                &self,
                prev: &IrysBlockHeader,
                prev_evm: &EthBlock,
                mempool: &MempoolTxsBundle,
                reward: BlockRewardSplit,
                _: UnixTimestampMs,
                sol_hash: H256,
                addr: IrysAddress,
            ) -> Result<(EthBuiltPayload, U256), BlockProductionError> {
                self.prod
                    .create_evm_block(prev, prev_evm, mempool, reward, self.ts, sol_hash, addr)
                    .await
            }
            async fn produce_block_without_broadcasting(
                &self,
                sol: &SolutionContext,
                prev: &IrysBlockHeader,
                bundle: MempoolTxsBundle,
                _: UnixTimestampMs,
                reward: Amount<Irys>,
                payload: &RethSealedBlock<EthBlock>,
                ema: &EmaSnapshot,
                treasury: U256,
                addr: IrysAddress,
                steps: H256List,
            ) -> Result<Option<(Arc<SealedBlock>, Option<AdjustmentStats>)>, BlockProductionError>
            {
                self.prod
                    .produce_block_without_broadcasting(
                        sol, prev, bundle, self.ts, reward, payload, ema, treasury, addr, steps,
                    )
                    .await
            }
        }

        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let future_ts = now_ms
            + ctx
                .config
                .consensus_config()
                .max_future_timestamp_drift_millis
            + 10_000;
        let evil = EvilBlockProdStrategy {
            prod: ProductionStrategy {
                inner: ctx.node.node_ctx.block_producer_inner.clone(),
            },
            ts: UnixTimestampMs::from_millis(future_ts),
        };
        let (future_block, _, _) = evil
            .fully_produce_new_block_without_gossip(&solution_context(&ctx.node.node_ctx).await?)
            .await?
            .unwrap();
        let result = ctx.prevalidate(&future_block).await;
        assert!(
            matches!(
                result,
                Err(PreValidationError::TimestampTooFarInFuture { .. })
            ),
            "expected TimestampTooFarInFuture, got {result:?}"
        );
    }

    // 14. Submit-targeted tx rejected by `data_txs_are_valid`
    // Run LAST because it adds `bad_block` to `block_tree_guard`.
    {
        let bad_tx = signed_data_tx(&ctx.config, DataLedger::Submit, 0, |tx| {
            let fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
            tx.data_root = DataRoot(H256::from_low_u64_be(42));
            tx.term_fee = fee;
            tx.perm_fee = Some(fee);
        })?;
        let mut header = (**ctx.block.header()).clone();
        header.data_ledgers[DataLedger::Publish].tx_ids = H256List::new();
        header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![bad_tx.id]);
        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![bad_tx.clone()];
        let bad_block = Arc::new(ctx.reseal_with_body(header, body)?);

        let service_senders =
            spawn_block_tree_guard_service(ctx.node.node_ctx.block_tree_guard.clone());
        let config_override = config_with_consensus(&ctx.config, |c| {
            c.mempool.tx_anchor_expiry_depth = 0;
        });

        assert_eq!(
            add_and_validate_data_txs(&ctx.node, &config_override, &service_senders, &bad_block)
                .await?,
            Err(PreValidationError::InvalidLedgerIdForTx {
                tx_id: bad_tx.id,
                expected: DataLedger::Publish as u32,
                actual: DataLedger::Submit as u32,
            })
        );
    }

    ctx.stop().await;
    Ok(())
}

/// Consolidates the three `data_txs_are_valid` canonical-DB fallback regression
/// tests onto a single 3-block node using distinct `data_root`s:
/// 1. Rejects a doubly-published tx whose promoted prior sits below the walk window.
/// 2. Accepts a first Publish when a stranded `promoted_height` hint is stripped by `max_height`.
/// 3. Ignores a content-verified row inside the by-hash walk window (`PublishTxMissingPriorSubmit`).
#[test_log::test(tokio::test)]
async fn prevalidation_data_txs_canonical_db_fallback() -> Result<()> {
    use irys_database::db::IrysDatabaseExt as _;
    use irys_database::tables::MigratedBlockHashes;
    use irys_database::{
        insert_block_header, insert_tx_header, set_data_tx_included_height,
        set_data_tx_promoted_height,
    };
    use reth_db::transaction::DbTxMut as _;

    let ctx = PrevalidationTestContext::start(NodeConfig::testing(), None).await?;

    // Extend the chain to height 3 so a fabricated prior at height 1 sits below
    // the walk window (depth 1 covering block 2), and height 2 sits inside it.
    ctx.node.mine_blocks(3).await?;
    let real_tip = ctx.node.get_block_by_height(3).await?;
    let genesis_hash = ctx.node.get_block_by_height(0).await?.block_hash;

    let service_senders =
        spawn_block_tree_guard_service(ctx.node.node_ctx.block_tree_guard.clone());

    // Walk-depth override: `max(tx_anchor_expiry_depth = 0, block_tree_depth = 1) = 1`.
    let config_override = config_with_consensus(&ctx.config, |c| {
        c.mempool.tx_anchor_expiry_depth = 0;
        c.block_tree_depth = 1;
    });

    let publish_tx = |seed: u64| signed_publish_tx(&ctx.config, H256::from_low_u64_be(seed));

    let seed_migrated_prior = |tx: &DataTransactionHeader,
                               submit_height: u64,
                               promoted_height: u64,
                               include_in_publish: bool|
     -> Result<H256> {
        let mut prior_block = IrysBlockHeader::new_mock_header();
        prior_block.height = submit_height;
        prior_block.block_hash = H256::random();
        prior_block.previous_block_hash = genesis_hash;
        prior_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx.id]);
        prior_block.data_ledgers[DataLedger::Submit].total_chunks = 1;
        if include_in_publish {
            prior_block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx.id]);
            prior_block.data_ledgers[DataLedger::Publish].total_chunks = 1;
        }
        let prior_hash = prior_block.block_hash;
        ctx.node.node_ctx.db.update_eyre(|db_tx| {
            insert_tx_header(db_tx, tx)?;
            set_data_tx_included_height(db_tx, &tx.id, submit_height)?;
            set_data_tx_promoted_height(db_tx, &tx.id, promoted_height)?;
            insert_block_header(db_tx, &prior_block)?;
            db_tx.put::<MigratedBlockHashes>(submit_height, prior_hash)?;
            Ok(())
        })?;
        Ok(prior_hash)
    };

    let validate_candidate = async |tx: DataTransactionHeader| {
        let mut header = real_tip.clone();
        let proof_anchor = header.previous_block_hash;
        let publish = &mut header.data_ledgers[DataLedger::Publish];
        publish.tx_ids = H256List(vec![tx.id]);
        publish.proofs = Some(IngressProofsList(vec![vec![
            generate_ingress_proof_from_root(
                &ctx.config.signer(),
                tx.id,
                tx.data_root,
                tx.data_size,
                0,
                1,
                IngressRoot::default(),
                config_override.consensus.chain_id,
                proof_anchor,
            )?
            .to_block_proof(),
        ]]));
        header.data_ledgers[DataLedger::Submit].tx_ids = H256List::new();
        let body = BlockBody {
            data_transactions: vec![tx],
            ..BlockBody::default()
        };
        let candidate = Arc::new(ctx.reseal_with_body(header, body)?);
        add_and_validate_data_txs(&ctx.node, &config_override, &service_senders, &candidate).await
    };

    // Case 1: Reject doubly-published tx via canonical-DB fallback (prior at height 1)
    {
        let tx = publish_tx(0x517A_1EBA_DD15)?;
        let promoted_block_hash = seed_migrated_prior(&tx, 1, 1, true)?;
        assert_eq!(
            validate_candidate(tx.clone()).await?,
            Err(PreValidationError::PublishTxAlreadyIncluded {
                tx_id: tx.id,
                block_hash: promoted_block_hash,
            }),
            "rejection must name the doubly-published tx and surface the canonical promoted-block hash from MigratedBlockHashes"
        );
    }

    // Case 2: Accept publish when stranded `promoted_height` hint is stripped
    {
        let tx = publish_tx(0xDEAD_BEEF_C0DE)?;
        seed_migrated_prior(&tx, 1, 3, false)?;
        // Must attest height-1 Submit and strip the unverifiable promoted_height=3 hint
        // (never surfacing BlockBoundsLookupError, PublishTxAlreadyIncluded, or PublishTxMissingPriorSubmit).
        let res = validate_candidate(tx).await?;
        assert!(
            !matches!(
                res,
                Err(PreValidationError::BlockBoundsLookupError(_)
                    | PreValidationError::PublishTxAlreadyIncluded { .. }
                    | PreValidationError::PublishTxMissingPriorSubmit { .. })
            ),
            "regression on stranded promoted_height hint: got {res:?}"
        );
    }

    // Case 3: Ignore content-verified row inside the by-hash walk window (height 2)
    {
        let tx = publish_tx(0x011D_E1DE_5EED)?;
        seed_migrated_prior(&tx, 2, 2, true)?;
        // Fallback cap must exclude the in-window height-2 row so node-local state
        // never decides validity for a candidate's branch (must not be PublishTxAlreadyIncluded).
        assert_eq!(
            validate_candidate(tx.clone()).await?,
            Err(PreValidationError::PublishTxMissingPriorSubmit { tx_id: tx.id }),
            "expected PublishTxMissingPriorSubmit (fallback cap excludes in-window seeded height)"
        );
    }

    ctx.stop().await;
    Ok(())
}
