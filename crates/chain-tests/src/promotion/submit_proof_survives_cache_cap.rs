use crate::utils::IrysNodeTest;
use alloy_core::primitives::U256;
use alloy_genesis::GenesisAccount;
use irys_chain::IrysNodeCtx;
use irys_database::DatabaseProvider;
use irys_database::db::{
    DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _, IrysDupCursorExt as _,
};
use irys_database::db_cache::CachedDataRoot;
use irys_database::db_cache::CachedIngressChunkRootKey;
use irys_database::metadata::MetadataKey;
use irys_database::tables::{
    CacheMetadata, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
    CompactCachedIngressProof,
};
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataCommitment, DataLedger, H256, IrysAddress, NodeConfig, ingress::generate_ingress_proof,
    irys::IrysSigner,
};
use reth_db::transaction::DbTx as _;
use std::time::Duration;

fn cached_chunk_count(db: &DatabaseProvider, data_commitment: DataCommitment) -> eyre::Result<u32> {
    db.view_cache_eyre(|tx| {
        let mut cursor = tx.inner().cursor_dup_read::<CachedChunksIndex>()?;
        Ok(cursor.dup_count(data_commitment)?.unwrap_or(0))
    })
}

fn local_proof(
    db: &DatabaseProvider,
    tx_id: H256,
    address: IrysAddress,
) -> eyre::Result<Option<CompactCachedIngressProof>> {
    db.view_cache_eyre(|tx| {
        Ok(
            irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address)?
                .into_iter()
                .next(),
        )
    })
}

fn local_anchor(
    db: &DatabaseProvider,
    tx_id: H256,
    address: IrysAddress,
) -> eyre::Result<Option<H256>> {
    Ok(local_proof(db, tx_id, address)?.map(|compact| compact.0.proof.anchor))
}

fn sweep_cursor(db: &DatabaseProvider) -> eyre::Result<Option<(DataCommitment, H256)>> {
    db.view_cache_eyre(|tx| {
        let Some(bytes) = tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)? else {
            return Ok(None);
        };
        let bytes = <[u8; 64]>::try_from(bytes.as_slice())?;
        Ok(Some((
            DataCommitment(H256::from_slice(&bytes[..32])),
            H256::from_slice(&bytes[32..]),
        )))
    })
}

/// Mine one block at a time, up to `max_blocks`, until `done` holds. The cache
/// prune runs on its own task after each migration, so each block polls for a
/// few seconds before mining the next.
async fn mine_until(
    node: &IrysNodeTest<IrysNodeCtx>,
    max_blocks: usize,
    mut done: impl FnMut() -> eyre::Result<bool>,
) -> eyre::Result<bool> {
    for _ in 0..max_blocks {
        node.mine_block().await?;
        for _ in 0..20 {
            if done()? {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    done()
}

/// An assigned Submit miner rebuilds its ingress proof from persisted module
/// bodies after its cached bodies and compact leaves are gone.
///
/// HTTP admission rejects when `cached_bytes >= max_cache_size_bytes`. A max
/// of 0 503s the three POSTs (empty cache is `0 >= 0`). The cap is the
/// 3-chunk body so those POSTs land, then the cache sits at the mark and
/// capacity prune reclaims the bodies once they are durable. Promotion needs
/// two proofs, so this single node's tx stays unpromoted.
///
/// Once the bodies are persisted to the Submit module and reclaimed, the
/// proof anchor expires. A live Submit copy keeps that proof until the sweep
/// reanchors it. Deleting the row and compact leaves then forces the sweep to
/// stream the module bodies while mining is stopped.
#[test_log::test(tokio::test)]
async fn slow_heavy_test_background_sweep_restores_module_proof_and_promotes() -> eyre::Result<()> {
    initialize_tracing();

    let anchor_expiry_depth = 5_u16;
    let mut config = NodeConfig::testing();
    {
        let c = config.consensus.get_mut();
        c.chunk_size = 32;
        c.num_chunks_in_partition = 10;
        c.num_chunks_in_recall_range = 2;
        c.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
        c.block_migration_depth = 1;
        c.mempool.tx_anchor_expiry_depth = 3;
        c.mempool.ingress_proof_anchor_expiry_depth = anchor_expiry_depth;
        // One node signs one proof; the tx never promotes.
        c.hardforks.frontier.number_of_ingress_proofs_total = 2;
        c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 1;
    }
    config.storage.num_writes_before_sync = 2;
    // HTTP watermark is `cached_bytes >= max`. Zero makes an empty cache
    // look full. Three bodies fill this cap, then capacity prune reclaims.
    config.cache.max_cache_size_bytes = 3 * config.consensus_config().chunk_size;
    config.cache.cache_clean_lag = 0;

    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.consensus.extend_genesis_accounts(vec![(
        signer.address(),
        GenesisAccount {
            balance: U256::from(690000000000000000_u128),
            ..Default::default()
        },
    )]);

    // The required total is clamped to the active stakes. This signer runs no
    // node and signs no proof: staking it keeps the total at 2, so the tx stays
    // unpromoted.
    let bystander = config.new_random_signer();
    config.fund_genesis_accounts(vec![&bystander]);

    // min_chunk_age = (block_migration_depth + cache_clean_lag) * block_time
    let consensus = config.consensus_config();
    let min_chunk_age_secs =
        u64::from(consensus.block_migration_depth + u32::from(config.cache.cache_clean_lag))
            * consensus.difficulty_adjustment.block_time;

    let node = IrysNodeTest::new_genesis(config.clone()).start().await;
    let db = node.node_ctx.db.clone();
    let local_address = node.node_ctx.config.irys_signer().address();
    node.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;
    node.post_stake_commitment_with_signer(&bystander).await?;
    node.mine_until_next_epoch().await?;
    assert_eq!(
        node.node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .active_stake_count(),
        2,
        "the bystander's stake must be active before the tx"
    );

    // A 3-chunk Publish tx, confirmed on Submit.
    let data_chunks: [[u8; 32]; 3] = [[10; 32], [20; 32], [30; 32]];
    let data: Vec<u8> = data_chunks.iter().flatten().copied().collect();
    let price = node
        .get_data_price(DataLedger::Publish, data.len() as u64)
        .await
        .expect("price");
    let tx = signer.create_publish_transaction(
        data,
        node.get_anchor().await?,
        price.perm_fee.into(),
        price.term_fee.into(),
    )?;
    let tx = signer.sign_transaction(tx)?;
    let data_commitment = tx
        .header
        .data_commitment(&node.node_ctx.config.data_tree_geometry());
    node.post_data_tx_raw(&tx.header).await;
    node.wait_for_mempool(tx.header.id, 20).await?;
    node.mine_blocks(2).await?;

    for offset in 0..3 {
        node.post_chunk_32b(&tx, offset, &data_chunks).await;
    }
    // The first incremental proof at this tip wins the anchor-monotone
    // different-range race. Advance the tip so the sweep can replace it with
    // the complete range at a strictly newer anchor.
    node.mine_blocks(2).await?;
    node.wait_for_ingress_proofs_no_mining(vec![tx.header.id], 20)
        .await?;
    assert!(local_proof(&db, tx.header.id, local_address)?.is_some());

    // Age the bodies, then mine until the capacity prune has reclaimed every
    // one. It reclaims only bodies the Submit module reports as persisted.
    tokio::time::sleep(Duration::from_secs(min_chunk_age_secs + 2)).await;
    let reclaimed = mine_until(&node, 10, || {
        Ok(cached_chunk_count(&db, data_commitment)? == 0)
    })
    .await?;
    assert!(reclaimed, "persisted chunk bodies were never reclaimed");

    // Mine past the anchor expiry. With no cached body left, the stored
    // Submit copy is what keeps the proof; it must be reanchored, not deleted.
    let first_anchor =
        local_anchor(&db, tx.header.id, local_address)?.expect("local proof before expiry");
    let blocks = usize::from(anchor_expiry_depth) * 3;
    // A reanchor replaces the row in one write transaction, so a missing row
    // means the prune deleted it.
    let reanchored = mine_until(&node, blocks, || {
        let anchor = local_anchor(&db, tx.header.id, local_address)?;
        eyre::ensure!(
            anchor.is_some(),
            "the local proof was deleted after expiry at cache capacity"
        );
        Ok(anchor.is_some_and(|anchor| anchor != first_anchor))
    })
    .await?;
    assert!(
        reanchored,
        "the local proof was not reanchored after expiry at cache capacity"
    );
    assert!(
        !node.get_is_promoted(&tx.header.id).await?,
        "one proof must not promote the tx"
    );
    assert_eq!(cached_chunk_count(&db, data_commitment)?, 0);

    // The module-backed sweep must not depend on either cache representation.
    let current = local_proof(&db, tx.header.id, local_address)?.expect("reanchored proof");
    node.stop_mining();
    let consensus_path = node.cfg.irys_consensus_data_dir();
    let cache_path = node.cfg.irys_cache_data_dir();
    drop(db);
    let stopped = node.stop().await;
    let db = DatabaseProvider::for_testing(&consensus_path, &cache_path)?;
    let resume_cursor = (data_commitment, tx.header.id);
    let mut preceding = data_commitment.0.0;
    let earlier_roots = (0..256)
        .map(|_| {
            let decremented = preceding.iter_mut().rev().any(|byte| {
                if *byte == 0 {
                    *byte = 0xff;
                    false
                } else {
                    *byte -= 1;
                    true
                }
            });
            assert!(decremented, "fixture commitment must have 256 predecessors");
            DataCommitment(H256(preceding))
        })
        .collect::<Vec<_>>();
    assert!(
        earlier_roots.iter().all(|root| *root < data_commitment),
        "budget-consuming roots must sort before the resumed root"
    );
    let deleted = db.update_cache_eyre(|cache_tx| {
        let deleted =
            irys_database::delete_ingress_proof_if_unchanged(cache_tx, tx.header.id, current)?;
        cache_tx.delete::<CachedIngressChunkRoots>(
            CachedIngressChunkRootKey {
                data_commitment,
                address: local_address,
            },
            None,
        )?;
        for root in &earlier_roots {
            cache_tx.put::<CachedDataRoots>(
                *root,
                CachedDataRoot {
                    data_size: 32,
                    ..Default::default()
                },
            )?;
        }
        let mut cursor_bytes = resume_cursor.0.0.0.to_vec();
        cursor_bytes.extend_from_slice(resume_cursor.1.0.as_slice());
        cache_tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, cursor_bytes)?;
        Ok(deleted)
    })?;
    assert!(deleted);
    assert!(local_proof(&db, tx.header.id, local_address)?.is_none());
    assert_eq!(sweep_cursor(&db)?, Some(resume_cursor));
    drop(db);
    let node = stopped.start().await;
    let db = node.node_ctx.db.clone();
    node.stop_mining();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    // A fresh scan spends its 256-root page budget before reaching the target.
    // A resumed scan visits the target first and commits its proof before
    // persisting the advanced cursor.
    let advanced_cursor = loop {
        let cursor = sweep_cursor(&db)?;
        if cursor != Some(resume_cursor) {
            break cursor;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("the background sweep did not advance the persisted cursor");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(local_proof(&db, tx.header.id, local_address)?.is_some());
    assert_ne!(
        advanced_cursor,
        Some(resume_cursor),
        "the restarted sweep must consume the persisted interior cursor"
    );
    let restored_proof = local_proof(&db, tx.header.id, local_address)?
        .expect("restored local proof")
        .proof
        .clone();
    assert_eq!(
        (restored_proof.chunk_start, restored_proof.chunk_end),
        (0, 3),
        "the assigned node restores its exact held range"
    );
    let (latest_height, anchor_height) = {
        let tree = node.node_ctx.block_tree_guard.read();
        let chain = tree.get_canonical_chain().0;
        let latest_height = chain.last().expect("canonical tip").height();
        let anchor_height = chain
            .iter()
            .find(|entry| entry.block_hash() == restored_proof.anchor)
            .map(irys_domain::BlockTreeEntry::height);
        (latest_height, anchor_height)
    };
    let anchor_height = anchor_height.expect("restored proof anchor is canonical");
    assert!(
        anchor_height
            >= latest_height.saturating_sub(u64::from(
                node.node_ctx
                    .config
                    .consensus
                    .mempool
                    .ingress_proof_anchor_expiry_depth,
            )),
        "restored proof anchor is inside the usable window"
    );
    assert!(!node.get_is_promoted(&tx.header.id).await?);

    let remote_proof = generate_ingress_proof(
        &bystander,
        tx.header.id,
        tx.header.data_tree_root,
        tx.header.data_size,
        0,
        3,
        data_chunks.iter().map(Ok::<_, eyre::Report>),
        node.node_ctx.config.consensus.chain_id,
        node.get_anchor().await?,
    )?;
    assert!(
        node.ingest_ingress_proof(remote_proof).await?,
        "remote proof must reach a final outcome"
    );
    node.wait_for_multiple_ingress_proofs_no_mining(vec![tx.header.id], 2, 20)
        .await?;
    let mut promoted = false;
    for _ in 0..4 {
        node.mine_block().await?;
        for _ in 0..10 {
            if node.get_is_promoted(&tx.header.id).await? {
                promoted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if promoted {
            break;
        }
    }
    assert!(promoted, "the restored proof must support promotion");

    node.stop().await;
    Ok(())
}
