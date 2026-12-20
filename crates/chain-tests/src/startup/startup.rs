use crate::utils::IrysNodeTest;
use irys_chain::IrysNode;
use irys_domain::{BlockTree, EpochReplayData, get_canonical_chain};
use irys_testing_utils::utils::TempDirBuilder;
use irys_types::{Config, NodeConfig, VersionDiscriminant as _, irys::IrysSigner};
use reth::rpc::{eth::EthApiServer as _, types::BlockNumberOrTag};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

/// Consolidated cold-restart test (no context transferred via `self`):
/// 1. Boots genesis with `TempDirBuilder` base directory, verifies `/v1/info` HTTP 200
///    and posts a Publish tx via `/v1/tx`.
/// 2. Mines 10 blocks (`block_migration_depth = 2, block_tree_depth = 3`) so Reth `Latest` (10),
///    `Safe` (8), and `Finalized` (7) are all distinct and indexed.
/// 3. Stops & drops the node, cold-restarts a brand-new `IrysNodeTest::new_genesis` on the same
///    `base_directory` with zero in-memory context transferred.
/// 4. Verifies `get_canonical_chain` (`len == 1`, tip at `safe_height == 8`), and Reth `Latest`
///    resets to `safe_block` while `Safe` and `Finalized` stay intact.
/// 5. Mines 1 post-restart block `new_head`: verifies `get_canonical_chain` (`len == 2`),
///    Reth `Latest` advances (`parent_hash == safe_block.evm_block_hash`), and `Safe`/`Finalized`
///    stay pinned.
#[test_log::test(tokio::test)]
async fn slow_heavy_test_cold_restart_resumes_chain_and_reth_from_block_index() -> eyre::Result<()>
{
    const WAIT_SECS: u64 = 30;
    const MINED_BLOCKS: usize = 10;

    let temp_dir = TempDirBuilder::new().build();
    let test_dir = temp_dir.path().to_path_buf();

    let mut config = NodeConfig::testing().with_consensus(|cons| {
        cons.block_migration_depth = 2;
        cons.block_tree_depth = 3;
        cons.epoch.num_blocks_in_epoch = 5;
        cons.chunk_size = 32;
    });
    let account1 = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&account1]);

    let mut node = IrysNodeTest::new_genesis(config.clone());
    node.cfg.base_directory = test_dir.clone();

    let migration_depth = config.consensus_config().block_migration_depth as u64;
    let prune_depth = config.consensus_config().block_tree_depth;

    let ctx = node.start().await;
    ctx.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;

    // Verify HTTP `/v1/info` is up and post a Publish tx via `/v1/tx`
    let http_url = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();
    let info_resp = client.get(format!("{http_url}/v1/info")).send().await?;
    assert_eq!(info_resp.status(), reqwest::StatusCode::OK);

    let data_bytes = b"Hirys, world!".to_vec();
    let price_info = ctx
        .get_data_price(irys_types::DataLedger::Publish, data_bytes.len() as u64)
        .await?;
    let tx = account1.create_publish_transaction(
        data_bytes,
        ctx.get_anchor().await?,
        price_info.perm_fee.into(),
        price_info.term_fee.into(),
    )?;
    let tx = account1.sign_transaction(tx)?;
    let post_resp = client
        .post(format!("{http_url}/v1/tx"))
        .json(&tx.header)
        .send()
        .await?;
    assert_eq!(post_resp.status(), reqwest::StatusCode::OK);
    ctx.wait_for_mempool(tx.header.id, WAIT_SECS as usize)
        .await?;

    // Mine 10 blocks so head (10), safe (8), and finalized (7) are distinct
    ctx.mine_blocks(MINED_BLOCKS).await?;
    let final_height = ctx.get_canonical_chain_height().await;
    assert_eq!(final_height, MINED_BLOCKS as u64);

    let genesis_head = ctx.get_block_by_height(final_height).await?;
    let safe_height = final_height.saturating_sub(migration_depth);
    let genesis_safe_block = ctx
        .wait_for_block_in_index(safe_height, false, WAIT_SECS as usize)
        .await?;
    let finalized_height = final_height.saturating_sub(prune_depth);
    let genesis_finalized_block = ctx
        .wait_for_block_in_index(finalized_height, false, WAIT_SECS as usize)
        .await?;

    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Latest,
        genesis_head.evm_block_hash,
        WAIT_SECS,
    )
    .await?;
    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Safe,
        genesis_safe_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;
    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Finalized,
        genesis_finalized_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;

    assert_ne!(
        genesis_head.evm_block_hash,
        genesis_safe_block.evm_block_hash
    );
    assert_ne!(
        genesis_finalized_block.evm_block_hash,
        genesis_safe_block.evm_block_hash
    );

    // Stop and drop node completely; cold-restart brand-new instance on same base_directory
    ctx.stop().await;

    let mut restarted_node = IrysNodeTest::new_genesis(config);
    restarted_node.cfg.base_directory = test_dir;
    let ctx = restarted_node.start().await;

    let (chain, ..) = get_canonical_chain(ctx.node_ctx.block_tree_guard.clone())
        .await
        .unwrap();
    assert_eq!(
        chain.last().unwrap().height(),
        safe_height,
        "canonical chain tip after cold restart should match safe_height (8)"
    );
    assert_eq!(
        chain.len(),
        1,
        "canonical chain after cold restart restores finalized+1..=safe (8..=8)"
    );

    // The restore checks the block signature, and that signature commits to the
    // chain id: the same database does not restore for another chain.
    assert_eq!(
        ctx.get_block_by_height(safe_height).await?.version(),
        2,
        "the restored block uses the version 2 hash"
    );
    let restore = async |config: &Config| {
        let db = &ctx.node_ctx.db;
        let index = &ctx.node_ctx.block_index_guard;
        let replay = EpochReplayData::query_replay_data(db, index, config).await?;
        BlockTree::restore_from_db(index.clone(), replay, db.clone(), config.clone())
    };
    assert!(restore(&ctx.node_ctx.config).await.is_ok());
    let mut other_chain = ctx.node_ctx.config.node_config.clone();
    other_chain.consensus.get_mut().chain_id += 1;
    let error = restore(&Config::new_with_random_peer_id(other_chain))
        .await
        .expect_err("another chain id must not restore");
    assert!(error.to_string().contains("signature"), "{error:#}");

    // Reth Latest resets to safe_block on restart, while Safe and Finalized stay intact
    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Latest,
        genesis_safe_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;
    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Safe,
        genesis_safe_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;
    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Finalized,
        genesis_finalized_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;

    // Mine 1 block post-restart: chain extends to len 2, Reth Latest advances, Safe/Finalized stay pinned
    let new_head = ctx.mine_block().await?;
    let (chain, ..) = get_canonical_chain(ctx.node_ctx.block_tree_guard.clone())
        .await
        .unwrap();
    assert_eq!(chain.len(), 2, "canonical chain should extend to 2 blocks");

    ctx.wait_for_reth_marker(BlockNumberOrTag::Latest, new_head.evm_block_hash, WAIT_SECS)
        .await?;
    let next_reth_block = ctx
        .node_ctx
        .reth_node_adapter
        .eth_api()
        .block_by_number(BlockNumberOrTag::Latest, false)
        .await?
        .expect("latest reth block should exist");
    assert_eq!(
        next_reth_block.header.parent_hash,
        genesis_safe_block.evm_block_hash
    );

    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Safe,
        genesis_safe_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;
    ctx.wait_for_reth_marker(
        BlockNumberOrTag::Finalized,
        genesis_finalized_block.evm_block_hash,
        WAIT_SECS,
    )
    .await?;

    ctx.stop().await;
    Ok(())
}

fn write_data_header_without_chunk<TX>(tx: &TX, hash: irys_types::H256) -> eyre::Result<()>
where
    TX: irys_database::reth_db::transaction::DbTx + irys_database::reth_db::transaction::DbTxMut,
{
    use irys_types::Base64;

    let mut header = irys_database::block_header_by_hash(tx, &hash, false)?
        .ok_or_else(|| eyre::eyre!("header {hash} is missing"))?;
    header.poa.ledger_id = Some(irys_types::DataLedger::Publish.into());
    header.poa.tx_path = Some(Base64(vec![1; 16]));
    header.poa.data_path = Some(Base64(vec![2; 16]));
    header.poa.chunk = None;
    tx.delete::<irys_database::tables::IrysPoAChunks>(hash, None)?;
    irys_database::insert_block_header(tx, &header)?;
    Ok(())
}

/// A version 2 data header with no chunk row is an error on the full block route
/// when that block is below the restore floor. The same row above the floor
/// makes restore return the height and the hash.
#[test_log::test(tokio::test)]
async fn missing_chunk_row_fails_restore_and_the_full_block_route() -> eyre::Result<()> {
    use irys_domain::forkchoice_markers::{restore_cache_floor, stored_finalized_height};

    let temp_dir = TempDirBuilder::new().build();
    let test_dir = temp_dir.path().to_path_buf();
    let config = NodeConfig::testing().with_consensus(|consensus| {
        consensus.block_migration_depth = 2;
        consensus.block_tree_depth = 6;
        consensus.epoch.num_blocks_in_epoch = 100;
    });
    let mut node = IrysNodeTest::new_genesis(config.clone());
    node.cfg.base_directory = test_dir.clone();
    let ctx = node.start().await;
    ctx.mine_blocks(10).await?;

    let (latest, floor, below, above) = {
        let index = ctx.node_ctx.block_index_guard.read();
        let latest = index.latest_height();
        let floor = restore_cache_floor(
            latest,
            config.consensus_config().block_tree_depth,
            u64::from(config.consensus_config().block_migration_depth),
            stored_finalized_height(&ctx.node_ctx.db)?,
        );
        assert!(floor > 0, "floor {floor} latest {latest}");
        assert!(floor < latest, "floor {floor} latest {latest}");
        let below = index
            .get_item(floor - 1)
            .expect("block below the floor")
            .block_hash;
        let above = index
            .get_item(floor + 1)
            .expect("block after the floor")
            .block_hash;
        (latest, floor, below, above)
    };
    {
        use irys_database::db::IrysDatabaseExt as _;
        ctx.node_ctx
            .db
            .update_eyre(|tx| write_data_header_without_chunk(tx, below))?;
    }
    let http_url = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();
    let full = client
        .get(format!("{http_url}/v1/block/{}/full", floor - 1))
        .send()
        .await?;
    assert_eq!(
        full.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "{full:?}"
    );
    let body = full.text().await?;
    assert!(body.contains("DB error"), "full block route body: {body}");
    let plain = client
        .get(format!("{http_url}/v1/block/{}", floor - 1))
        .send()
        .await?;
    assert_eq!(plain.status(), reqwest::StatusCode::OK, "{plain:?}");

    {
        use irys_database::db::IrysDatabaseExt as _;
        ctx.node_ctx
            .db
            .update_eyre(|tx| write_data_header_without_chunk(tx, above))?;
    }
    let replay = EpochReplayData::query_replay_data(
        &ctx.node_ctx.db,
        &ctx.node_ctx.block_index_guard,
        &ctx.node_ctx.config,
    )
    .await?;
    let error = BlockTree::restore_from_db(
        ctx.node_ctx.block_index_guard.clone(),
        replay,
        ctx.node_ctx.db.clone(),
        ctx.node_ctx.config.clone(),
    )
    .expect_err("a missing chunk after the floor must fail restore");
    let text = format!("{error:#}");
    let height = floor + 1;
    assert!(
        text.contains(&format!("height {height} hash {above}")),
        "restore error latest {latest} floor {floor}: {text}"
    );
    assert!(
        text.contains("poa chunk not present when reading the header"),
        "restore error latest {latest} floor {floor}: {text}"
    );
    ctx.stop().await;
    Ok(())
}

/// A peer whose initial sync fails must be stopped before `start` returns the
/// error. Otherwise its API and gossip servers keep answering requests while the
/// process tears down the services behind them; on devnet (INC-0004) a peer's
/// whitelist request then reached a closed mempool channel and panicked.
#[test_log::test(tokio::test)]
async fn slow_heavy_failed_initial_sync_stops_the_peer() -> eyre::Result<()> {
    let genesis = IrysNodeTest::default_async().start().await;
    // Every sync candidate reports that it is still syncing, as when the whole
    // network restarts at once.
    genesis.node_ctx.sync_state.set_is_syncing(true);

    let peer = IrysNodeTest::new(genesis.testing_peer());
    let (config, http_listener, gossip_listener) = IrysNode::bind_listeners(peer.cfg.clone())?;
    let ports = [
        http_listener.local_addr()?.port(),
        gossip_listener.local_addr()?.port(),
    ];
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let started = IrysNode::new_with_listeners(config, http_listener, gossip_listener)?
        .with_runtime_handle(runtime.handle().clone())
        .start()
        .await;

    let error = match started {
        Err(error) => error,
        Ok(node) => {
            node.stop(irys_types::ShutdownReason::ServiceCompleted("test".into()))
                .await;
            panic!("start must fail while every peer is syncing");
        }
    };
    for port in ports {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        assert!(
            tokio::net::TcpStream::connect(address).await.is_err(),
            "{address} still accepts connections after the failed start"
        );
    }
    assert!(
        format!("{error:#}").contains("initial sync failed"),
        "unexpected start error: {error:#}"
    );

    // Dropping a runtime inside an async context panics.
    std::thread::spawn(move || drop(runtime));
    genesis.stop().await;
    Ok(())
}

/// Reth makes a block canonical in memory when it applies a fork-choice update, and writes it to
/// disk later, on its own persistence task. A crash while Reth's disk is behind the block index
/// tip leaves Reth without blocks the block index names, and payload repair cannot fill that gap
/// at startup: it runs after the startup fork-choice update.
///
/// This test builds that disk state without a crash: it stops the node cleanly, then unwinds
/// Reth's database to the block below the index tip.
///
/// Invariant: startup stops with an error that names the block index tip, Reth's disk tip and
/// the `irys-cli rollback-blocks` command that fixes it.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn heavy_restart_names_rollback_when_reth_is_behind_the_block_index_tip() -> eyre::Result<()>
{
    const SECONDS_TO_WAIT: usize = 20;
    // Reth's disk tip after the simulated crash, in blocks below the Irys index tip.
    const RETH_BLOCKS_BEHIND_INDEX_TIP: u64 = 1;

    let config = NodeConfig::testing();
    let migration_depth = u64::from(config.consensus_config().block_migration_depth);
    let node = IrysNodeTest::new_genesis(config).start().await;

    let target_index_height = RETH_BLOCKS_BEHIND_INDEX_TIP + 1;
    node.mine_blocks((target_index_height + migration_depth).try_into()?)
        .await?;
    node.wait_until_block_index_height(target_index_height, SECONDS_TO_WAIT)
        .await?;
    let index_tip_height = node.node_ctx.block_index_guard.read().latest_height();
    let reth_disk_tip = node
        .get_block_by_height(index_tip_height - RETH_BLOCKS_BEHIND_INDEX_TIP)
        .await?;
    let chainspec = node.node_ctx.reth_handle.chain_spec();

    let stopped = node.stop().await;

    let unwind_runtime =
        reth::tasks::RuntimeBuilder::new(reth::tasks::RuntimeConfig::default().with_tokio(
            reth::tasks::TokioConfig::existing_handle(tokio::runtime::Handle::current()),
        ))
        .build()?;
    irys_reth_node_bridge::unwind::unwind_to(
        &stopped.cfg,
        chainspec,
        reth_disk_tip.evm_block_hash,
        unwind_runtime,
    )
    .await?;

    let restart = stopped.try_start().await;
    let Err((err, _)) = restart else {
        panic!("startup must stop when Reth's disk tip is below the block index tip");
    };
    let startup_error = format!("{err:#}");
    let expected_parts = [
        format!(
            "Reth's database does not hold the Irys block index tip (height {index_tip_height}"
        ),
        format!("Reth's highest block on disk is {}", reth_disk_tip.height),
        format!("irys-cli rollback-blocks to-block {}", reth_disk_tip.height),
    ];
    for expected in &expected_parts {
        assert!(
            startup_error.contains(expected.as_str()),
            "the startup error must name the block index tip, Reth's disk tip and the rollback \
             command; missing {expected:?} in: {startup_error}"
        );
    }
    Ok(())
}

/// Invariant: the block index tip is always a block Reth has on disk, so an unclean stop never
/// leaves the block index ahead of Reth. The block tree migrates a block only after RethService
/// acks the fork-choice update, and RethService acks only when the confirmed block is on disk.
#[test_log::test(tokio::test)]
async fn heavy_block_index_tip_is_always_on_reth_disk() -> eyre::Result<()> {
    use reth::providers::{BlockNumReader as _, DatabaseProviderFactory as _};

    const SECONDS_TO_WAIT: usize = 20;
    // Enough blocks for the block index to advance several times past genesis.
    const BLOCKS_TO_MINE: u64 = 10;

    let mut config = NodeConfig::testing();
    // Migrate blocks 1 behind the tip so each migrated block was just made
    // canonical on the prior step (exercising the post-FCU disk persistence wait).
    config.consensus.get_mut().block_migration_depth = 1;
    let node = IrysNodeTest::new_genesis(config).start().await;
    for mined in 1..=BLOCKS_TO_MINE {
        node.mine_block().await?;
        let expected_index_height = mined.saturating_sub(1);
        node.wait_until_block_index_height(expected_index_height, SECONDS_TO_WAIT)
            .await?;
        let index_tip_height = node.node_ctx.block_index_guard.read().latest_height();
        let index_tip_header = node.get_block_by_height_from_index(index_tip_height, false)?;
        let on_disk = node
            .node_ctx
            .reth_node_adapter
            .reth_node
            .provider
            .database_provider_ro()?
            .block_number(index_tip_header.evm_block_hash)?
            .is_some();
        assert!(
            on_disk,
            "the block index tip (height {}) must be on Reth's disk",
            index_tip_header.height
        );
    }

    assert!(
        node.node_ctx.block_index_guard.read().latest_height() >= BLOCKS_TO_MINE - 1,
        "block index must have advanced past genesis during the test"
    );

    node.stop().await;
    Ok(())
}
