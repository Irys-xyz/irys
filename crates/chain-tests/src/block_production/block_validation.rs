use crate::utils::{IrysNodeTest, TimeMode, solution_context};
use eyre::Result;
use irys_actors::block_discovery::{
    BlockDiscoveryError, BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl,
};
use irys_actors::block_tree_service::BlockTreeServiceMessage;
use irys_actors::block_validation::{
    PreValidationError, prevalidate_block, recover_validated_ingress_signers,
};
use irys_actors::test_helpers::build_test_service_senders;
use irys_actors::{BlockProdStrategy as _, ProductionStrategy};
use irys_chain::IrysNodeCtx;
use irys_domain::{EmaSnapshot, EpochSnapshot, StakeEntry};
use irys_types::DataRoot;
use irys_types::{
    Base64, BlockBody, BoundedFee, CommitmentStatus, CommitmentTransaction, Compact as _, Config,
    ConsensusOptions, DataLedger, DataTransactionHeader, DataTransactionLedger, H256, H256List,
    IngressProofsList, IngressRoot, IrysBlockHeader, IrysTransactionCommon as _, NodeConfig,
    SealedBlock, SystemLedger, SystemTransactionLedger, U256, UnixTimestampMs,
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
    async fn new() -> Result<Self> {
        Self::new_with_time_mode(None).await
    }

    async fn new_with_config(config: NodeConfig) -> Result<Self> {
        Self::new_with_config_and_time_mode(config, None).await
    }

    async fn new_with_time_mode(time_mode: Option<TimeMode>) -> Result<Self> {
        Self::new_with_config_and_time_mode(NodeConfig::testing(), time_mode).await
    }

    async fn new_with_config_and_time_mode(
        config: NodeConfig,
        time_mode: Option<TimeMode>,
    ) -> Result<Self> {
        let mut builder = IrysNodeTest::new_genesis(config.clone());
        if let Some(mode) = time_mode {
            builder = builder.with_time_mode(mode);
        }
        let node = builder.start().await;

        // Produce a block
        let prod = ProductionStrategy {
            inner: node.node_ctx.block_producer_inner.clone(),
        };
        let (block, _, _) = prod
            .fully_produce_new_block_without_gossip(&solution_context(&node.node_ctx).await?)
            .await?
            .unwrap();

        // Get parent info and snapshots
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
        let pool = Arc::new(irys_vdf::build_verification_pool(
            &self.node.node_ctx.config.vdf,
        ));
        prevalidate_block(
            block,
            &self.parent_block,
            self.parent_epoch_snapshot.clone(),
            self.node.node_ctx.config.clone(),
            pool,
            self.node.node_ctx.reward_curve.clone(),
            &self.parent_ema_snapshot,
        )
        .await
        .map(|_| ())
    }

    fn reseal_header(&self, mut header: IrysBlockHeader) -> Result<Arc<SealedBlock>> {
        self.config.signer().sign_block_header(&mut header)?;
        let mut body = self.block.to_block_body();
        body.block_hash = header.block_hash;
        Ok(Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?))
    }

    async fn stop(self) {
        self.node.stop().await;
    }
}

#[test_log::test(tokio::test)]
async fn canonical_header_rules_reject_through_prevalidation() -> Result<()> {
    let ctx = PrevalidationTestContext::new().await?;

    let mut header = (**ctx.block.header()).clone();
    header.data_ledgers[DataLedger::Submit].proofs = Some(IngressProofsList(vec![]));
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::NonPublishLedgerHasIngressProofFields {
            ledger_id: DataLedger::Submit.into(),
        })
    );

    // Testing consensus activates fission at timestamp 0, so this header is version 2.
    let mut header = (**ctx.block.header()).clone();
    assert_eq!(header.version(), 2);
    header.vdf_limiter_info.vdf_difficulty = Some(0);
    header.vdf_limiter_info.next_vdf_difficulty = Some(7);
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::VDFCheckpointsInvalid(
            "v2 header must leave vdf_difficulty and next_vdf_difficulty unset".to_owned(),
        ))
    );

    let mut header = (**ctx.block.header()).clone();
    header.data_ledgers[DataLedger::Publish].expires = Some(0);
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::TermLedgerExpiryMismatch {
            ledger_id: DataLedger::Publish.into(),
            expected: None,
            actual: Some(0),
        })
    );

    let mut header = (**ctx.block.header()).clone();
    header.poa.ledger_id = None;
    header.poa.tx_path = Some(Base64(vec![1, 2, 3]));
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::PoALedgerIdMissing)
    );

    let mut header = (**ctx.block.header()).clone();
    header.poa.ledger_id = Some(u32::from(DataLedger::Submit));
    header.poa.tx_path = None;
    header.poa.data_path = None;
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::PoACapacityLedgerId)
    );

    let mut header = (**ctx.block.header()).clone();
    header.system_ledgers.push(SystemTransactionLedger {
        ledger_id: SystemLedger::Commitment.into(),
        tx_ids: H256List::new(),
    });
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::SystemLedgerEmpty {
            ledger_id: SystemLedger::Commitment.into(),
        })
    );

    ctx.stop().await;
    Ok(())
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
    assert_eq!(
        prevalidate_against(&node, &epoch_as_v2, &epoch_parent).await,
        Err(PreValidationError::BlockHeaderVersionMismatch {
            expected: 1,
            got: 2,
        })
    );
    assert_eq!(
        prevalidate_against(&node, &child_as_v1, &child_parent).await,
        Err(PreValidationError::BlockHeaderVersionMismatch {
            expected: 2,
            got: 1,
        })
    );

    node.stop().await;
    Ok(())
}

fn header_has_no_txs(header: &IrysBlockHeader) -> bool {
    header
        .data_ledgers
        .iter()
        .all(|ledger| ledger.tx_ids.is_empty())
        && header
            .system_ledgers
            .iter()
            .all(|ledger| ledger.tx_ids.is_empty())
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
        inner
            .system_ledgers
            .retain(|ledger| !ledger.tx_ids.is_empty());
    } else if capacity && inner.poa.chunk.is_none() {
        let bytes = vec![0_u8; chunk_size];
        inner.chunk_hash = H256(irys_types::hash_sha256(&bytes));
        inner.poa.chunk = Some(Base64(bytes));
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
    let pool = Arc::new(irys_vdf::build_verification_pool(&node.node_ctx.config.vdf));
    prevalidate_block(
        block,
        parent,
        epoch,
        node.node_ctx.config.clone(),
        pool,
        node.node_ctx.reward_curve.clone(),
        &ema,
    )
    .await
    .map(|_| ())
}

#[test_log::test(tokio::test)]
async fn publish_ledger_proof_fields_have_one_canonical_form() -> Result<()> {
    let ctx = PrevalidationTestContext::new().await?;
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
        let block = ctx.reseal_header(header)?;
        assert_eq!(
            ctx.prevalidate(&block).await,
            Err(PreValidationError::IngressProofCountMismatch {
                expected: usize::from(required_proof_count),
                actual: count.map_or(0, usize::from),
            })
        );
    }

    let mut header = (**ctx.block.header()).clone();
    header.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(vec![]));
    let block = ctx.reseal_header(header)?;
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::PublishLedgerProofCountMismatch {
            proof_count: 0,
            tx_count: 0,
        })
    );

    let consensus = ctx.config.consensus_config();
    let mut tx = DataTransactionHeader::new(&consensus);
    tx.data_root = DataRoot(H256::repeat_byte(0x51));
    tx.data_size = 1;
    tx.term_fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
    tx.perm_fee = Some(BoundedFee::from_u64(1_000_000_000_000_000_000));
    tx.ledger_id = DataLedger::Publish.into();
    let tx = tx.sign(&ctx.config.signer())?;
    let mut header = (**ctx.block.header()).clone();
    let publish = &mut header.data_ledgers[DataLedger::Publish];
    publish.tx_ids = H256List(vec![tx.id]);
    publish.tx_root = DataTransactionLedger::compute_tx_root(
        DataLedger::Publish.get_id(),
        std::slice::from_ref(&tx),
        consensus.chunk_size,
    )?;
    publish.proofs = None;
    publish.required_proof_count = Some(required_proof_count);
    header.poa.chunk = None;
    ctx.config.signer().sign_block_header(&mut header)?;
    let mut body = ctx.block.to_block_body();
    body.data_transactions = vec![tx];
    body.block_hash = header.block_hash;
    let block = Arc::new(SealedBlock::new(
        header,
        body,
        irys_types::ConsensusConfig::testing().chain_id,
    )?);
    assert_eq!(
        ctx.prevalidate(&block).await,
        Err(PreValidationError::IngressProofsMissing)
    );

    ctx.stop().await;
    Ok(())
}

fn mock_data_txs(count: usize) -> Vec<DataTransactionHeader> {
    let config = NodeConfig::testing();
    let signer = config.signer();
    let consensus = config.consensus_config();

    (0..count)
        .map(|i| {
            let mut tx = DataTransactionHeader::new(&consensus);
            // Make each transaction unique by setting different data_root
            tx.data_root = DataRoot(H256::from_low_u64_be(i as u64));
            tx.sign(&signer).expect("Failed to sign test transaction")
        })
        .collect()
}

fn mock_commitment_txs(count: usize) -> Vec<CommitmentTransaction> {
    let config = NodeConfig::testing();
    let signer = config.signer();
    let consensus = config.consensus_config();

    (0..count)
        .map(|i| {
            // Make each transaction unique by using different anchor
            let anchor = H256::from_low_u64_be(i as u64);
            let tx = CommitmentTransaction::new_stake(&consensus, anchor);
            tx.sign(&signer).expect("Failed to sign test transaction")
        })
        .collect()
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
    proof_signers.sort_by_key(irys_types::irys::IrysSigner::address);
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
    let chunks_per_tx = partition_chunks
        .checked_mul(2)
        .expect("two-slot chunk count");
    let data_size = chunks_per_tx
        .checked_mul(consensus.chunk_size)
        .expect("two-slot data size");
    let mut header = (**ctx.block.header()).clone();
    let timestamp = header.timestamp_secs();
    let mut txs = Vec::with_capacity(TX_COUNT);
    let mut proof_groups = Vec::with_capacity(TX_COUNT);
    for tx_index in 0..TX_COUNT {
        let mut tx = DataTransactionHeader::new(consensus);
        tx.anchor = ctx.parent_block.block_hash;
        tx.data_root = DataRoot(H256::from_low_u64_be(tx_index as u64 + 1));
        tx.data_size = data_size;
        tx.ledger_id = DataLedger::Submit as u32;
        let term_fee = config.required_term_fee_at(
            DataLedger::Publish,
            timestamp,
            header.height,
            data_size,
            ctx.parent_ema_snapshot.ema_for_public_pricing(),
        )?;
        let perm_fee = config.required_publish_perm_fee_at(
            timestamp,
            data_size,
            ctx.parent_ema_snapshot.ema_for_public_pricing(),
            term_fee,
            term_fee,
        )?;
        tx.term_fee = term_fee.into();
        tx.perm_fee = Some(perm_fee.amount.into());
        let tx = tx.sign(&ctx.config.signer())?;
        let mut proofs = Vec::with_capacity(20);
        for &(chunk_start, chunk_end) in &[(0, partition_chunks), (partition_chunks, chunks_per_tx)]
        {
            for (signer_index, signer) in proof_signers.iter().enumerate() {
                proofs.push(
                    generate_ingress_proof_from_root(
                        signer,
                        tx.id,
                        tx.data_root,
                        tx.data_size,
                        u32::try_from(chunk_start)?,
                        u32::try_from(chunk_end)?,
                        IngressRoot(H256::from_low_u64_be(
                            u64::try_from(tx_index * 20 + signer_index)?
                                + u64::from(chunk_start != 0)
                                + 1,
                        )),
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
    let submit_tx_root = DataTransactionLedger::compute_tx_root(
        DataLedger::Submit.get_id(),
        &txs,
        consensus.chunk_size,
    )?;
    let publish_tx_root = DataTransactionLedger::compute_tx_root(
        DataLedger::Publish.get_id(),
        &txs,
        consensus.chunk_size,
    )?;
    for ledger in &mut header.data_ledgers {
        if ledger.ledger_id == u32::from(DataLedger::Submit) {
            ledger.tx_ids = tx_ids.clone();
            ledger.tx_root = submit_tx_root;
            ledger.total_chunks = ctx.parent_block.data_ledgers[DataLedger::Submit]
                .total_chunks
                .saturating_add(u64::try_from(TX_COUNT)? * chunks_per_tx);
        } else if ledger.ledger_id == u32::from(DataLedger::Publish) {
            ledger.tx_ids = tx_ids.clone();
            ledger.tx_root = publish_tx_root;
            ledger.total_chunks = ctx.parent_block.data_ledgers[DataLedger::Publish]
                .total_chunks
                .saturating_add(u64::try_from(TX_COUNT)? * chunks_per_tx);
            ledger.proofs = Some(IngressProofsList(proof_groups.clone()));
            ledger.required_proof_count = Some(10);
        }
    }
    ctx.config.signer().sign_block_header(&mut header)?;
    let mut body = ctx.block.to_block_body();
    body.data_transactions = txs;
    body.block_hash = header.block_hash;
    Ok(Arc::new(SealedBlock::new(
        header,
        body,
        irys_types::ConsensusConfig::testing().chain_id,
    )?))
}

fn ledger_ids(header: &IrysBlockHeader) -> Vec<u32> {
    header
        .data_ledgers
        .iter()
        .map(|ledger| ledger.ledger_id)
        .collect()
}

/// A header that prevalidation accepts is inside the admission bounds.
/// The cases are a produced block: the four-ledger list, the two-ledger list,
/// and an epoch-boundary block. The proof cap is the separate capacity block.
#[test_log::test(tokio::test)]
async fn produced_headers_that_prevalidate_pass_admission() -> Result<()> {
    let full_ids: Vec<u32> = DataLedger::ALL.iter().map(DataLedger::get_id).collect();
    let pre_cascade_ids = vec![DataLedger::Publish.get_id(), DataLedger::Submit.get_id()];

    let full = PrevalidationTestContext::new().await?;
    let full_header = full.block.header();
    assert_eq!(full_header.version(), 2);
    assert_eq!(ledger_ids(full_header), full_ids);
    assert!(
        !full_header.height.is_multiple_of(
            full.node
                .node_ctx
                .config
                .consensus
                .epoch
                .num_blocks_in_epoch
        )
    );
    full.prevalidate(&full.block).await?;
    full_header
        .check_v2_admission_bounds(&full.node.node_ctx.config.consensus)
        .expect("the four-ledger block must pass admission after prevalidation");
    full.stop().await;

    let mut pre_cascade = NodeConfig::testing();
    pre_cascade.consensus.get_mut().hardforks.cascade = None;
    let pre_cascade = PrevalidationTestContext::new_with_config(pre_cascade).await?;
    let pre_header = pre_cascade.block.header();
    assert_eq!(pre_header.version(), 2);
    assert_eq!(ledger_ids(pre_header), pre_cascade_ids);
    pre_cascade.prevalidate(&pre_cascade.block).await?;
    pre_header
        .check_v2_admission_bounds(&pre_cascade.node.node_ctx.config.consensus)
        .expect("the two-ledger block must pass admission after prevalidation");
    pre_cascade.stop().await;

    let mut epoch_config = NodeConfig::testing();
    epoch_config.consensus.get_mut().epoch.num_blocks_in_epoch = 1;
    let epoch = PrevalidationTestContext::new_with_config(epoch_config).await?;
    let epoch_header = epoch.block.header();
    assert_eq!(epoch_header.version(), 2);
    assert_eq!(ledger_ids(epoch_header), full_ids);
    assert_eq!(epoch_header.height, 1);
    assert!(
        epoch_header.height.is_multiple_of(
            epoch
                .node
                .node_ctx
                .config
                .consensus
                .epoch
                .num_blocks_in_epoch
        )
    );
    assert!(
        header_has_no_txs(epoch_header),
        "the epoch fixture must stay inside the zero commitment ceiling"
    );
    epoch.prevalidate(&epoch.block).await?;
    epoch_header
        .check_v2_admission_bounds(&epoch.node.node_ctx.config.consensus)
        .expect("the epoch-boundary block must pass admission after prevalidation");
    epoch.stop().await;
    Ok(())
}

fn commitment_ids(header: &IrysBlockHeader) -> Vec<H256> {
    header
        .system_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == SystemLedger::Commitment.get_id())
        .map(|ledger| ledger.tx_ids.0.clone())
        .unwrap_or_default()
}

fn sealed_with_commitments(
    node: &IrysNodeTest<IrysNodeCtx>,
    header: IrysBlockHeader,
    parent: &IrysBlockHeader,
) -> Result<Arc<SealedBlock>> {
    let ids = commitment_ids(&header);
    // The epoch list is the parent's snapshot. Those rows reach the commitment
    // table only after migration, which is still behind this tip.
    let snapshot = node
        .node_ctx
        .block_tree_guard
        .read()
        .get_commitment_snapshot(&parent.block_hash)?;
    let available = snapshot.get_epoch_commitments();
    let mut commitment_transactions = Vec::with_capacity(ids.len());
    for id in &ids {
        let commitment = available
            .iter()
            .find(|tx| tx.id() == *id)
            .cloned()
            .ok_or_else(|| eyre::eyre!("commitment {id} is missing from the parent snapshot"))?;
        commitment_transactions.push(commitment);
    }
    let body = BlockBody {
        block_hash: header.block_hash,
        commitment_transactions,
        ..BlockBody::default()
    };
    Ok(Arc::new(SealedBlock::new(
        header,
        body,
        node.node_ctx.config.consensus.chain_id,
    )?))
}

/// Two ordinary blocks each hold one stake. The next epoch block carries both.
/// Admission must use the epoch ceiling. The ordinary ceiling is one.
#[test_log::test(tokio::test)]
async fn epoch_rollup_of_two_capped_commitment_blocks_passes_admission() -> Result<()> {
    let blocks_in_epoch = 3_u64;
    let per_block = 1_u64;
    let mut config = NodeConfig::testing_with_epochs(usize::try_from(blocks_in_epoch)?);
    config
        .consensus
        .get_mut()
        .mempool
        .max_commitment_txs_per_block = per_block;
    let signer_a = config.new_random_signer();
    let signer_b = config.new_random_signer();
    config.fund_genesis_accounts([&signer_a, &signer_b]);
    let node = IrysNodeTest::new_genesis(config).start().await;

    let stake_a = node
        .post_stake_commitment_signed_by(&signer_a, None)
        .await?;
    let stake_b = node
        .post_stake_commitment_signed_by(&signer_b, None)
        .await?;
    node.wait_for_mempool_commitment_txs(vec![stake_a.id(), stake_b.id()], 10)
        .await?;

    let mut ordinary = Vec::new();
    let mut epoch_header = None;
    for height in 1..=blocks_in_epoch {
        let header = node.mine_block().await?;
        assert_eq!(header.height, height);
        let ids = commitment_ids(&header);
        if height < blocks_in_epoch {
            assert_eq!(ids.len(), usize::try_from(per_block)?);
            ordinary.extend(ids);
        } else {
            epoch_header = Some(header);
        }
    }
    let epoch_header = epoch_header.expect("epoch block");
    let epoch_ids = commitment_ids(&epoch_header);
    let mut expected = ordinary;
    expected.sort();
    let mut got = epoch_ids.clone();
    got.sort();
    assert_eq!(got, expected);
    assert_eq!(
        epoch_ids.len(),
        usize::try_from(per_block * (blocks_in_epoch - 1))?
    );
    assert!(epoch_ids.len() > usize::try_from(per_block)?);

    let parent = node.get_block_by_height(epoch_header.height - 1).await?;
    let epoch_block = sealed_with_commitments(&node, epoch_header, &parent)?;
    prevalidate_against(&node, &epoch_block, &parent).await?;
    epoch_block
        .header()
        .check_v2_admission_bounds(&node.node_ctx.config.consensus)
        .expect("the epoch rollup must pass admission after prevalidation");
    node.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn exact_ingress_proof_block_cap_passes_prevalidation_and_reports_sizes() -> Result<()> {
    let mut ctx = PrevalidationTestContext::new_with_config(capacity_config()).await?;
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
    ctx.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn ingress_proof_cap_plus_one_precedes_other_prevalidation_work() -> Result<()> {
    let mut ctx = PrevalidationTestContext::new_with_config(capacity_config()).await?;
    let block = build_capacity_block(&mut ctx)?;
    let mut header = (**block.header()).clone();
    let publish = &mut header.data_ledgers[DataLedger::Publish];
    publish
        .proofs
        .as_mut()
        .expect("capacity proofs")
        .0
        .last_mut()
        .expect("capacity proof group")
        .push(IngressProof::default().to_block_proof());
    header.poa = Default::default();
    header.vdf_limiter_info.seed = H256::repeat_byte(0xee);
    ctx.config.signer().sign_block_header(&mut header)?;
    let mut body = block.to_block_body();
    body.block_hash = header.block_hash;
    let over_cap = Arc::new(SealedBlock::new(
        header,
        body,
        irys_types::ConsensusConfig::testing().chain_id,
    )?);
    let over_cap_hash = over_cap.header().block_hash;
    assert!(matches!(
        ctx.prevalidate(&over_cap).await,
        Err(PreValidationError::TooManyIngressProofs {
            max: 2_200,
            got: 2_201,
        })
    ));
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
                got: 2_201,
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
    let mut ctx = PrevalidationTestContext::new_with_config(capacity_config()).await?;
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

// =============================================================================
// Tests
// =============================================================================

/// Consolidates all single-block prevalidation mutation cases, future-timestamp
/// rejection (`TimeMode::Real`), and Submit-targeted `data_txs_are_valid`
/// rejection onto a single `PrevalidationTestContext`.
#[test_log::test(tokio::test)]
async fn prevalidation_block_mutations_and_future_timestamp() -> Result<()> {
    // pin Real: drift rejection is now()-relative; pin Real so "future" is meaningful.
    let ctx = PrevalidationTestContext::new_with_time_mode(Some(TimeMode::Real)).await?;
    ctx.node.gossip_disable();

    // 1. Tampered VDF seeds (make them parent-inconsistent)
    {
        let mut tampered_header = (**ctx.block.header()).clone();
        let mut seed_bytes = tampered_header.vdf_limiter_info.seed.0;
        seed_bytes[0] ^= 0xFF;
        tampered_header.vdf_limiter_info.seed.0 = seed_bytes;

        ctx.config
            .signer()
            .sign_block_header(&mut tampered_header)?;

        let mut tampered_body = ctx.block.to_block_body();
        tampered_body.block_hash = tampered_header.block_hash;
        let tampered_block = Arc::new(SealedBlock::new(
            tampered_header,
            tampered_body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        let err_msg = ctx
            .prevalidate(&tampered_block)
            .await
            .expect_err("pre-validation should fail for tampered VDF seeds")
            .to_string();
        assert!(
            err_msg.contains("Seed data is invalid"),
            "error message should indicate the seed mismatch: {err_msg}"
        );
    }

    // 2. Too many data txs in Submit ledger
    {
        let max = ctx.config.consensus_config().mempool.max_data_txs_per_block as usize;
        let excessive_txs = mock_data_txs(max + 1);

        let mut body = ctx.block.to_block_body();
        body.data_transactions = excessive_txs.clone();

        let mut header = (**ctx.block.header()).clone();
        let tx_ids: H256List = H256List(excessive_txs.iter().map(|tx| tx.id).collect());
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        ledger.tx_ids = tx_ids;

        ctx.config.signer().sign_block_header(&mut header)?;
        body.block_hash = header.block_hash;

        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::TooManyDataTxs { max: m, got }) => {
                assert_eq!(m, max as u64);
                assert_eq!(got, max + 1);
            }
            other => panic!("expected TooManyDataTxs, got {:?}", other),
        }
    }

    // 3. Too many publish txs in Publish ledger
    {
        let max = ctx
            .config
            .consensus_config()
            .mempool
            .max_publish_txs_per_block as usize;
        let excessive_txs = mock_data_txs(max + 1);

        let mut body = ctx.block.to_block_body();
        body.data_transactions = excessive_txs.clone();

        let mut header = (**ctx.block.header()).clone();
        let tx_ids: H256List = H256List(excessive_txs.iter().map(|tx| tx.id).collect());
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Publish as u32)
            .expect("Publish ledger should exist");
        ledger.tx_ids = tx_ids;

        ctx.config.signer().sign_block_header(&mut header)?;
        body.block_hash = header.block_hash;

        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::TooManyPublishTxs { max: m, got }) => {
                assert_eq!(m, max as u64);
                assert_eq!(got, max + 1);
            }
            other => panic!("expected TooManyPublishTxs, got {:?}", other),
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

        let mut body = ctx.block.to_block_body();
        body.data_transactions = publish_txs.clone();
        body.data_transactions.push(submit_tx.clone());

        let mut header = (**ctx.block.header()).clone();
        for ledger in header.data_ledgers.iter_mut() {
            if ledger.ledger_id == DataLedger::Publish as u32 {
                ledger.tx_ids = H256List(publish_txs.iter().map(|tx| tx.id).collect());
            } else if ledger.ledger_id == DataLedger::Submit as u32 {
                ledger.tx_ids = H256List(vec![submit_tx.id]);
            }
        }

        ctx.config.signer().sign_block_header(&mut header)?;
        body.block_hash = header.block_hash;

        // The mock txs fail a later check. Only the cap result matters here.
        let block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        let result = ctx.prevalidate(&block).await;
        assert!(
            !matches!(result, Err(PreValidationError::TooManyPublishTxs { .. })),
            "Publish cap must count only Publish txs, got {:?}",
            result
        );
    }

    // 5. Ledger tx_root mismatch
    {
        let mut header = (**ctx.block.header()).clone();
        let bogus = H256::from_low_u64_be(0xDEAD_BEEF);
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        assert_ne!(
            ledger.tx_root, bogus,
            "test value must differ from real root"
        );
        ledger.tx_root = bogus;

        ctx.config.signer().sign_block_header(&mut header)?;
        let mut body = ctx.block.to_block_body();
        body.block_hash = header.block_hash;
        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::TxRootMismatch { ledger_id, .. }) => {
                assert_eq!(ledger_id, DataLedger::Submit as u32);
            }
            other => panic!("expected TxRootMismatch, got {:?}", other),
        }
    }

    // 6. Peer-supplied required proof count differs from consensus N
    //    (IngressProofCountMismatch guard). V2 proof lists have variable length
    //    because one signer may cover a tx with several range proofs, so the
    //    guard pins `required_proof_count` to N before group decoding or
    //    signature recovery.
    {
        let consensus = ctx.config.consensus_config();

        let mut tx = DataTransactionHeader::new(&consensus);
        tx.data_root = DataRoot(H256::from_low_u64_be(0x0CE_CAFE_u64));
        tx.data_size = 1;
        tx.term_fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
        tx.perm_fee = Some(BoundedFee::from_u64(1_000_000_000_000_000_000));
        tx.ledger_id = DataLedger::Publish as u32;
        let tx = tx.sign(&ctx.config.signer())?;

        let mut header = (**ctx.block.header()).clone();
        let publish_ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Publish as u32)
            .expect("Publish ledger should exist");
        publish_ledger.tx_ids = H256List(vec![tx.id]);
        publish_ledger.tx_root = DataTransactionLedger::compute_tx_root(
            DataLedger::Publish.get_id(),
            std::slice::from_ref(&tx),
            consensus.chunk_size,
        )?;
        publish_ledger.total_chunks = 1;
        publish_ledger.proofs = Some(IngressProofsList(vec![vec![
            IngressProof::default().to_block_proof(),
            IngressProof::default().to_block_proof(),
        ]]));
        // Testing consensus requires N = 1. If this pin ran after group
        // decoding, the default proofs would first fail with another error and
        // hide the count mismatch.
        publish_ledger.required_proof_count = Some(2);

        ctx.config.signer().sign_block_header(&mut header)?;
        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![tx.clone()];
        body.block_hash = header.block_hash;
        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::IngressProofCountMismatch { expected, actual }) => {
                assert_eq!(expected, 1);
                assert_eq!(actual, 2);
            }
            other => panic!(
                "expected IngressProofCountMismatch (the required-count pin must run before \
                 V2 group decoding), got {:?}",
                other
            ),
        }
    }

    // 7. Zero-size data tx
    {
        let consensus = ctx.config.consensus_config();
        let signer = ctx.config.signer();
        let mut ztx = DataTransactionHeader::new(&consensus);
        ztx.data_size = 0;
        ztx.ledger_id = DataLedger::Submit as u32;
        let ztx = ztx.sign(&signer)?;

        let mut header = (**ctx.block.header()).clone();
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        ledger.tx_ids = H256List(vec![ztx.id()]);
        // Structural validation rejects the zero-size transaction before it
        // checks this root. The tree cannot contain a zero-size leaf.
        ledger.tx_root = H256::zero();
        ctx.config.signer().sign_block_header(&mut header)?;

        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![ztx.clone()];
        body.block_hash = header.block_hash;
        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::ZeroSizeDataTx { ledger_id, txid }) => {
                assert_eq!(ledger_id, DataLedger::Submit as u32);
                assert_eq!(txid, ztx.id());
            }
            other => panic!("expected ZeroSizeDataTx, got {:?}", other),
        }
    }

    // 8. Prefix size exceeds data size
    {
        let consensus = ctx.config.consensus_config();
        let signer = ctx.config.signer();
        let mut ptx = DataTransactionHeader::new(&consensus);
        ptx.data_size = 100;
        ptx.prefix_size = 101;
        ptx.ledger_id = DataLedger::Submit as u32;
        let ptx = ptx.sign(&signer)?;

        let mut header = (**ctx.block.header()).clone();
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        ledger.tx_ids = H256List(vec![ptx.id()]);
        ledger.tx_root = DataTransactionLedger::compute_tx_root(
            DataLedger::Submit.get_id(),
            std::slice::from_ref(&ptx),
            consensus.chunk_size,
        )?;
        ctx.config.signer().sign_block_header(&mut header)?;

        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![ptx.clone()];
        body.block_hash = header.block_hash;
        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::PrefixSizeExceedsDataSize {
                ledger_id,
                txid,
                prefix_size,
                data_size,
            }) => {
                assert_eq!(ledger_id, DataLedger::Submit as u32);
                assert_eq!(txid, ptx.id());
                assert_eq!(prefix_size, 101);
                assert_eq!(data_size, 100);
            }
            other => panic!("expected PrefixSizeExceedsDataSize, got {:?}", other),
        }
    }

    // 9. Oversize data tx
    {
        let consensus = ctx.config.consensus_config();
        let max_chunks = consensus.mempool.max_data_tx_chunks;
        let oversize_bytes = (max_chunks + 1) * consensus.chunk_size;

        let signer = ctx.config.signer();
        let mut otx = DataTransactionHeader::new(&consensus);
        otx.data_size = oversize_bytes;
        otx.ledger_id = DataLedger::Submit as u32;
        let otx = otx.sign(&signer)?;

        let mut header = (**ctx.block.header()).clone();
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        ledger.tx_ids = H256List(vec![otx.id()]);
        ledger.tx_root = DataTransactionLedger::compute_tx_root(
            DataLedger::Submit.get_id(),
            std::slice::from_ref(&otx),
            consensus.chunk_size,
        )?;
        ctx.config.signer().sign_block_header(&mut header)?;

        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![otx.clone()];
        body.block_hash = header.block_hash;
        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::DataSizeExceedsMax {
                ledger_id,
                txid,
                chunks,
                max_chunks: reported_max,
            }) => {
                assert_eq!(ledger_id, DataLedger::Submit as u32);
                assert_eq!(txid, otx.id());
                assert_eq!(chunks, max_chunks + 1);
                assert_eq!(reported_max, max_chunks);
            }
            other => panic!("expected DataSizeExceedsMax, got {:?}", other),
        }
    }

    // 10. Data tx chain_id mismatch
    {
        let consensus = ctx.config.consensus_config();
        let signer = ctx.config.signer();
        let mut ftx = DataTransactionHeader::new(&consensus);
        ftx.data_size = 100;
        ftx.ledger_id = DataLedger::Submit as u32;
        ftx.chain_id = consensus.chain_id + 1;
        let ftx = ftx.sign(&signer)?;

        let mut header = (**ctx.block.header()).clone();
        let ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        ledger.tx_ids = H256List(vec![ftx.id()]);
        ledger.tx_root = DataTransactionLedger::compute_tx_root(
            DataLedger::Submit.get_id(),
            std::slice::from_ref(&ftx),
            consensus.chunk_size,
        )?;
        ctx.config.signer().sign_block_header(&mut header)?;

        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![ftx.clone()];
        body.block_hash = header.block_hash;
        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::DataTxChainIdMismatch {
                ledger_id,
                txid,
                expected,
                actual,
            }) => {
                assert_eq!(ledger_id, DataLedger::Submit as u32);
                assert_eq!(txid, ftx.id());
                assert_eq!(expected, consensus.chain_id);
                assert_eq!(actual, consensus.chain_id + 1);
            }
            other => panic!("expected DataTxChainIdMismatch, got {:?}", other),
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

        let mut body = ctx.block.to_block_body();
        body.commitment_transactions = excessive_txs.clone();

        let mut header = (**ctx.block.header()).clone();
        let tx_ids: H256List = H256List(
            excessive_txs
                .iter()
                .map(CommitmentTransaction::id)
                .collect(),
        );

        // An empty mempool yields a block without a Commitment ledger; add one so the cap check runs.
        if !header
            .system_ledgers
            .iter()
            .any(|l| l.ledger_id == SystemLedger::Commitment as u32)
        {
            header
                .system_ledgers
                .push(irys_types::SystemTransactionLedger {
                    ledger_id: SystemLedger::Commitment as u32,
                    tx_ids: H256List(vec![]),
                });
        }
        let ledger = header
            .system_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == SystemLedger::Commitment as u32)
            .expect("Commitment ledger must exist in the fixture");
        ledger.tx_ids = tx_ids;

        ctx.config.signer().sign_block_header(&mut header)?;
        body.block_hash = header.block_hash;

        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        match ctx.prevalidate(&bad_block).await {
            Err(PreValidationError::TooManyCommitmentTxs { max: m, got }) => {
                assert_eq!(m, max as u64);
                assert_eq!(got, max + 1);
            }
            other => panic!("expected TooManyCommitmentTxs, got {:?}", other),
        }
    }

    // 12. PoA chunk length (too long -> PoAChunkTooLong; too short -> PoAChunkHashMismatch)
    {
        let chunk_size = ctx.config.consensus_config().chunk_size;
        let max_len = usize::try_from(chunk_size).unwrap();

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
        ctx.config.signer().sign_block_header(&mut long_header)?;
        let mut long_body = ctx.block.to_block_body();
        long_body.block_hash = long_header.block_hash;
        let long_block = SealedBlock::new(
            long_header,
            long_body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?;
        let long_result = ctx.prevalidate(&long_block).await;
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
        ctx.config.signer().sign_block_header(&mut short_header)?;
        // Version 2 seal refuses a chunk whose hash is not chunk_hash. The
        // short chunk must still reach the prevalidation hash check.
        let short_block = match &short_header {
            IrysBlockHeader::V1(_) => {
                let mut short_body = ctx.block.to_block_body();
                short_body.block_hash = short_header.block_hash;
                SealedBlock::new(
                    short_header,
                    short_body,
                    irys_types::ConsensusConfig::testing().chain_id,
                )?
            }
            IrysBlockHeader::V2(_) => SealedBlock::new_unchecked(
                Arc::new(short_header),
                ctx.block.transactions().as_ref().clone(),
            ),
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
            BlockProdStrategy, BlockProducerInner, async_trait, block_reward::BlockRewardSplit,
            reth_ethereum_primitives,
        };
        use irys_types::{
            AdjustmentStats, block_production::SolutionContext, storage_pricing::Amount,
        };
        use reth::{core::primitives::SealedBlock as RethSealedBlock, payload::EthBuiltPayload};

        struct EvilBlockProdStrategy {
            pub prod: ProductionStrategy,
            pub invalid_timestamp: UnixTimestampMs,
        }

        #[async_trait::async_trait]
        impl BlockProdStrategy for EvilBlockProdStrategy {
            fn inner(&self) -> &BlockProducerInner {
                &self.prod.inner
            }

            fn block_reward(
                &self,
                prev_block_header: &IrysBlockHeader,
            ) -> eyre::Result<Amount<irys_types::storage_pricing::phantoms::Irys>> {
                self.prod.block_reward(prev_block_header)
            }

            async fn create_evm_block(
                &self,
                prev_block_header: &IrysBlockHeader,
                perv_evm_block: &reth_ethereum_primitives::Block,
                mempool: &irys_actors::block_producer::MempoolTxsBundle,
                block_reward: BlockRewardSplit,
                _timestamp_ms: UnixTimestampMs,
                solution_hash: H256,
                reward_address: irys_types::IrysAddress,
            ) -> Result<(EthBuiltPayload, U256), irys_actors::block_producer::BlockProductionError>
            {
                self.prod
                    .create_evm_block(
                        prev_block_header,
                        perv_evm_block,
                        mempool,
                        block_reward,
                        self.invalid_timestamp,
                        solution_hash,
                        reward_address,
                    )
                    .await
            }

            async fn produce_block_without_broadcasting(
                &self,
                solution: &SolutionContext,
                prev_block_header: &IrysBlockHeader,
                mempool_bundle: irys_actors::block_producer::MempoolTxsBundle,
                _current_timestamp: UnixTimestampMs,
                block_reward: Amount<irys_types::storage_pricing::phantoms::Irys>,
                eth_built_payload: &RethSealedBlock<reth_ethereum_primitives::Block>,
                prev_block_ema_snapshot: &EmaSnapshot,
                treasury: U256,
                reward_address: irys_types::IrysAddress,
                captured_post_parent_steps: irys_types::H256List,
            ) -> Result<
                Option<(Arc<SealedBlock>, Option<AdjustmentStats>)>,
                irys_actors::block_producer::BlockProductionError,
            > {
                self.prod
                    .produce_block_without_broadcasting(
                        solution,
                        prev_block_header,
                        mempool_bundle,
                        self.invalid_timestamp,
                        block_reward,
                        eth_built_payload,
                        prev_block_ema_snapshot,
                        treasury,
                        reward_address,
                        captured_post_parent_steps,
                    )
                    .await
            }
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let future_timestamp = now_ms
            + ctx
                .config
                .consensus_config()
                .max_future_timestamp_drift_millis
            + 10_000;

        let block_prod_strategy = EvilBlockProdStrategy {
            prod: ProductionStrategy {
                inner: ctx.node.node_ctx.block_producer_inner.clone(),
            },
            invalid_timestamp: UnixTimestampMs::from_millis(future_timestamp),
        };

        let (future_block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(&solution_context(&ctx.node.node_ctx).await?)
            .await?
            .unwrap();

        let result = ctx.prevalidate(&future_block).await;
        assert!(
            matches!(
                result,
                Err(PreValidationError::TimestampTooFarInFuture { .. })
            ),
            "expected TimestampTooFarInFuture, got {:?}",
            result
        );
    }

    // 14. Submit-targeted tx rejected by `data_txs_are_valid`
    // Run LAST because it adds `bad_block` to `block_tree_guard`.
    {
        let mut bad_tx = DataTransactionHeader::new(&ctx.config.consensus_config());
        bad_tx.data_root = DataRoot(H256::from_low_u64_be(42));
        bad_tx.data_size = 0;
        bad_tx.term_fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
        bad_tx.perm_fee = Some(BoundedFee::from_u64(1_000_000_000_000_000_000));
        bad_tx.ledger_id = DataLedger::Submit as u32;
        bad_tx = bad_tx
            .sign(&ctx.config.signer())
            .expect("Failed to sign test transaction");

        let mut body = ctx.block.to_block_body();
        body.data_transactions = vec![bad_tx.clone()];

        let mut header = (**ctx.block.header()).clone();

        let publish_ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Publish as u32)
            .expect("Publish ledger should exist");
        publish_ledger.tx_ids = H256List(Vec::new());

        let submit_ledger = header
            .data_ledgers
            .iter_mut()
            .find(|l| l.ledger_id == DataLedger::Submit as u32)
            .expect("Submit ledger should exist");
        submit_ledger.tx_ids = H256List(vec![bad_tx.id]);

        ctx.config.signer().sign_block_header(&mut header)?;
        body.block_hash = header.block_hash;

        let bad_block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        {
            let mut tree = ctx.node.node_ctx.block_tree_guard.write();
            let parent_hash = bad_block.header().previous_block_hash;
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
                &bad_block,
                commitment_snapshot,
                epoch_snapshot,
                ema_snapshot,
            )?;
        }

        let (service_senders, mut service_receivers) = build_test_service_senders();
        let block_tree_guard = ctx.node.node_ctx.block_tree_guard.clone();
        tokio::spawn(async move {
            while let Some(msg) = service_receivers.block_tree.recv().await {
                let BlockTreeServiceMessage::GetBlockTreeReadGuard { response } = msg.inner else {
                    continue;
                };
                let _ = response.send(block_tree_guard.clone());
            }
        });

        let transactions = bad_block.transactions();

        let mut consensus = ctx.config.consensus_config();
        consensus.mempool.tx_anchor_expiry_depth = 0;
        let mut node_config = ctx.config.clone();
        node_config.consensus = ConsensusOptions::Custom(consensus);
        let config_override = Config::new_with_random_peer_id(node_config);

        let (parent_epoch_snapshot, parent_ema_snapshot) = {
            let tree = ctx.node.node_ctx.block_tree_guard.read();
            let parent_hash = bad_block.header().previous_block_hash;
            (
                tree.get_epoch_snapshot(&parent_hash)
                    .expect("parent epoch snapshot"),
                tree.get_ema_snapshot(&parent_hash)
                    .expect("parent ema snapshot"),
            )
        };
        let signer_pool = Arc::new(irys_vdf::build_verification_pool(&config_override.vdf));
        let validated_ingress_signers =
            irys_actors::block_validation::recover_validated_ingress_signers(
                &bad_block,
                Arc::clone(&parent_epoch_snapshot),
                config_override.clone(),
                signer_pool,
            )
            .await?;

        let result = irys_actors::block_validation::data_txs_are_valid(
            &config_override,
            &service_senders,
            bad_block.header(),
            &ctx.node.node_ctx.db,
            &ctx.node.node_ctx.block_tree_guard,
            transactions,
            parent_epoch_snapshot,
            parent_ema_snapshot,
            &ctx.node.node_ctx.storage_modules_guard,
            validated_ingress_signers,
        )
        .await;

        match result {
            Err(PreValidationError::InvalidLedgerIdForTx {
                tx_id,
                expected,
                actual,
            }) => {
                assert_eq!(tx_id, bad_tx.id);
                assert_eq!(expected, DataLedger::Publish as u32);
                assert_eq!(actual, DataLedger::Submit as u32);
            }
            other => panic!(
                "expected InvalidLedgerIdForTx for Submit-targeted tx, got {:?}",
                other
            ),
        }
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
    use irys_types::BlockBody;
    use reth_db::transaction::DbTxMut as _;

    let ctx = PrevalidationTestContext::new().await?;

    // Extend the chain to height 3 so a fabricated prior at height 1 sits below
    // the walk window (depth 1 covering block 2), and height 2 sits inside it.
    ctx.node.mine_blocks(3).await?;
    let real_tip = ctx.node.get_block_by_height(3).await?;
    let genesis_hash = ctx.node.get_block_by_height(0).await?.block_hash;

    let (service_senders, mut service_receivers) = build_test_service_senders();
    let block_tree_guard = ctx.node.node_ctx.block_tree_guard.clone();
    tokio::spawn(async move {
        while let Some(msg) = service_receivers.block_tree.recv().await {
            let BlockTreeServiceMessage::GetBlockTreeReadGuard { response } = msg.inner else {
                continue;
            };
            let _ = response.send(block_tree_guard.clone());
        }
    });

    // Walk-depth override: `max(tx_anchor_expiry_depth = 0, block_tree_depth = 1) = 1`.
    let mut consensus = ctx.config.consensus_config();
    consensus.mempool.tx_anchor_expiry_depth = 0;
    consensus.block_tree_depth = 1;
    let mut node_config = ctx.config.clone();
    node_config.consensus = ConsensusOptions::Custom(consensus);
    let config_override = Config::new_with_random_peer_id(node_config);

    // Helper to build a sibling height-3 Publish candidate, register it in
    // `block_tree_guard`, and invoke `data_txs_are_valid`.
    let validate_candidate = |tx: DataTransactionHeader| {
        let ctx_ref = &ctx;
        let real_tip = &real_tip;
        let service_senders = &service_senders;
        let config_override = &config_override;
        async move {
            let mut header = real_tip.clone();
            let proof_anchor = header.previous_block_hash;
            let publish_ledger = header
                .data_ledgers
                .iter_mut()
                .find(|l| l.ledger_id == DataLedger::Publish as u32)
                .expect("Publish ledger should exist");
            publish_ledger.tx_ids = H256List(vec![tx.id]);
            publish_ledger.proofs = Some(IngressProofsList(vec![vec![
                generate_ingress_proof_from_root(
                    &ctx_ref.config.signer(),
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
            let submit_ledger = header
                .data_ledgers
                .iter_mut()
                .find(|l| l.ledger_id == DataLedger::Submit as u32)
                .expect("Submit ledger should exist");
            submit_ledger.tx_ids = H256List(Vec::new());

            ctx_ref.config.signer().sign_block_header(&mut header)?;
            let body = BlockBody {
                block_hash: header.block_hash,
                data_transactions: vec![tx],
                commitment_transactions: Vec::new(),
            };
            let bad_block = Arc::new(SealedBlock::new(
                header,
                body,
                irys_types::ConsensusConfig::testing().chain_id,
            )?);

            {
                let mut tree = ctx_ref.node.node_ctx.block_tree_guard.write();
                let parent_hash = bad_block.header().previous_block_hash;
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
                    &bad_block,
                    commitment_snapshot,
                    epoch_snapshot,
                    ema_snapshot,
                )?;
            }

            let (parent_epoch_snapshot, parent_ema_snapshot) = {
                let tree = ctx_ref.node.node_ctx.block_tree_guard.read();
                let parent_hash = bad_block.header().previous_block_hash;
                (
                    tree.get_epoch_snapshot(&parent_hash)
                        .expect("parent epoch snapshot"),
                    tree.get_ema_snapshot(&parent_hash)
                        .expect("parent ema snapshot"),
                )
            };
            let signer_pool = Arc::new(irys_vdf::build_verification_pool(&config_override.vdf));
            let validated_ingress_signers =
                irys_actors::block_validation::recover_validated_ingress_signers(
                    &bad_block,
                    Arc::clone(&parent_epoch_snapshot),
                    config_override.clone(),
                    signer_pool,
                )
                .await?;

            let res = irys_actors::block_validation::data_txs_are_valid(
                config_override,
                service_senders,
                bad_block.header(),
                &ctx_ref.node.node_ctx.db,
                &ctx_ref.node.node_ctx.block_tree_guard,
                bad_block.transactions(),
                parent_epoch_snapshot,
                parent_ema_snapshot,
                &ctx_ref.node.node_ctx.storage_modules_guard,
                validated_ingress_signers,
            )
            .await;
            Ok::<_, eyre::Report>(res)
        }
    };

    // Case 1: Reject doubly-published tx via canonical-DB fallback (prior at height 1)
    {
        let mut tx = DataTransactionHeader::new(&ctx.config.consensus_config());
        tx.data_root = DataRoot(H256::from_low_u64_be(0x517A_1EBA_DD15));
        tx.data_size = 1;
        tx.term_fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
        tx.perm_fee = Some(BoundedFee::from_u64(1_000_000_000_000_000_000));
        tx.ledger_id = DataLedger::Publish as u32;
        let tx = tx
            .sign(&ctx.config.signer())
            .expect("Failed to sign test transaction");

        let prior_height = 1_u64;
        let mut prior_block = IrysBlockHeader::new_mock_header();
        prior_block.height = prior_height;
        prior_block.block_hash = H256::random();
        prior_block.previous_block_hash = genesis_hash;
        prior_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx.id]);
        prior_block.data_ledgers[DataLedger::Submit].total_chunks = 1;
        prior_block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx.id]);
        prior_block.data_ledgers[DataLedger::Publish].total_chunks = 1;
        let promoted_block_hash = prior_block.block_hash;

        ctx.node.node_ctx.db.update_eyre(|db_tx| {
            insert_tx_header(db_tx, &tx)?;
            set_data_tx_included_height(db_tx, &tx.id, prior_height)?;
            set_data_tx_promoted_height(db_tx, &tx.id, prior_height)?;
            insert_block_header(db_tx, &prior_block)?;
            db_tx.put::<MigratedBlockHashes>(prior_height, promoted_block_hash)?;
            Ok(())
        })?;

        let result = validate_candidate(tx.clone()).await?;
        match result {
            Err(PreValidationError::PublishTxAlreadyIncluded { tx_id, block_hash }) => {
                assert_eq!(tx_id, tx.id, "rejection must name the doubly-published tx");
                assert_eq!(
                    block_hash, promoted_block_hash,
                    "rejection must surface the canonical promoted-block hash from MigratedBlockHashes (= the fabricated height-1 prior in this fixture)"
                );
            }
            other => panic!(
                "expected PublishTxAlreadyIncluded via canonical-DB fallback, got {:?}",
                other
            ),
        }
    }

    // Case 2: Accept publish when stranded `promoted_height` hint is stripped
    {
        let mut tx = DataTransactionHeader::new(&ctx.config.consensus_config());
        tx.data_root = DataRoot(H256::from_low_u64_be(0xDEAD_BEEF_C0DE));
        tx.data_size = 1;
        tx.term_fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
        tx.perm_fee = Some(BoundedFee::from_u64(1_000_000_000_000_000_000));
        tx.ledger_id = DataLedger::Publish as u32;
        let tx = tx
            .sign(&ctx.config.signer())
            .expect("Failed to sign test transaction");

        let prior_submit_height = 1_u64;
        let stranded_promote_height = 3_u64;
        let mut prior_block = IrysBlockHeader::new_mock_header();
        prior_block.height = prior_submit_height;
        prior_block.block_hash = H256::random();
        prior_block.previous_block_hash = genesis_hash;
        prior_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx.id]);
        prior_block.data_ledgers[DataLedger::Submit].total_chunks = 1;
        let prior_block_hash = prior_block.block_hash;

        ctx.node.node_ctx.db.update_eyre(|db_tx| {
            insert_tx_header(db_tx, &tx)?;
            set_data_tx_included_height(db_tx, &tx.id, prior_submit_height)?;
            set_data_tx_promoted_height(db_tx, &tx.id, stranded_promote_height)?;
            insert_block_header(db_tx, &prior_block)?;
            db_tx.put::<MigratedBlockHashes>(prior_submit_height, prior_block_hash)?;
            Ok(())
        })?;

        let result = validate_candidate(tx).await?;
        match result {
            Ok(()) => {}
            Err(PreValidationError::BlockBoundsLookupError(msg)) => {
                panic!(
                    "regression: validator surfaced BlockBoundsLookupError \
                     instead of treating the unverifiable promoted_height as \
                     'no canonical promotion' via canonical_promoted_height (msg: {msg})"
                );
            }
            Err(PreValidationError::PublishTxAlreadyIncluded { tx_id, block_hash }) => {
                panic!(
                    "regression: validator rejected a legitimate first \
                     promotion as PublishTxAlreadyIncluded (tx={tx_id}, \
                     block={block_hash}) — canonical_promoted_height should \
                     have returned None for the stranded hint before this \
                     arm fired"
                );
            }
            Err(PreValidationError::PublishTxMissingPriorSubmit { tx_id }) => {
                panic!(
                    "regression: validator rejected as PublishTxMissingPriorSubmit \
                     (tx={tx_id}) — canonical_submit_height must attest the \
                     fabricated height-1 Submit row (MBH[1]) so control flow \
                     reaches the promoted-height check this test exercises"
                );
            }
            Err(downstream) => {
                tracing::info!(
                    tolerated.err = ?downstream,
                    "stranded-promotion fall-through reached a downstream \
                     phase unrelated to the regression — assertion target \
                     (no BlockBoundsLookupError / no PublishTxAlreadyIncluded / \
                     no PublishTxMissingPriorSubmit) still satisfied"
                );
            }
        }
    }

    // Case 3: Ignore content-verified row inside the by-hash walk window (height 2)
    {
        let mut tx = DataTransactionHeader::new(&ctx.config.consensus_config());
        tx.data_root = DataRoot(H256::from_low_u64_be(0x011D_E1DE_5EED));
        tx.data_size = 1;
        tx.term_fee = BoundedFee::from_u64(1_000_000_000_000_000_000);
        tx.perm_fee = Some(BoundedFee::from_u64(1_000_000_000_000_000_000));
        tx.ledger_id = DataLedger::Publish as u32;
        let tx = tx
            .sign(&ctx.config.signer())
            .expect("Failed to sign test transaction");

        let seeded_height = 2_u64;
        let mut prior_block = IrysBlockHeader::new_mock_header();
        prior_block.height = seeded_height;
        prior_block.block_hash = H256::random();
        prior_block.previous_block_hash = genesis_hash;
        prior_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx.id]);
        prior_block.data_ledgers[DataLedger::Submit].total_chunks = 1;
        prior_block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx.id]);
        prior_block.data_ledgers[DataLedger::Publish].total_chunks = 1;
        let seeded_block_hash = prior_block.block_hash;

        ctx.node.node_ctx.db.update_eyre(|db_tx| {
            insert_tx_header(db_tx, &tx)?;
            set_data_tx_included_height(db_tx, &tx.id, seeded_height)?;
            set_data_tx_promoted_height(db_tx, &tx.id, seeded_height)?;
            insert_block_header(db_tx, &prior_block)?;
            db_tx.put::<MigratedBlockHashes>(seeded_height, seeded_block_hash)?;
            Ok(())
        })?;

        let result = validate_candidate(tx.clone()).await?;
        match result {
            Err(PreValidationError::PublishTxMissingPriorSubmit { tx_id }) => {
                assert_eq!(tx_id, tx.id, "rejection must name the tx under test");
            }
            Err(PreValidationError::PublishTxAlreadyIncluded { tx_id, block_hash }) => {
                panic!(
                    "regression: the fallback trusted a content-verified node-local \
                     row INSIDE the by-hash walk window (tx={tx_id}, block={block_hash}) \
                     — this is the fork vector the fallback cap exists to close: a \
                     row at this height describes only this node's chain, not \
                     necessarily the candidate's branch, so it must never decide \
                     validity"
                );
            }
            other => panic!(
                "expected PublishTxMissingPriorSubmit (fallback cap excludes the \
                 in-window seeded height), got {:?}",
                other
            ),
        }
    }

    ctx.stop().await;
    Ok(())
}
