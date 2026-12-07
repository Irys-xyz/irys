use crate::utils::{IrysNodeTest, TimeMode};
use irys_chain::IrysNodeCtx;
use irys_storage::ii;
use irys_types::{H256, IrysBlockHeader, NodeConfig, NodeMode, SyncMode};
use std::time::{Duration, Instant};

const SECONDS_TO_WAIT: usize = 30;

#[test_log::test(tokio::test)]
async fn slow_heavy3_shallow_fork_with_diverged_reset_seeds_heals_vdf_and_syncs() -> eyre::Result<()>
{
    let block_migration_depth: u32 = 6;
    let reset_frequency = 120_usize;
    let rf_u64 = reset_frequency as u64;

    let mut genesis_config = NodeConfig::testing_with_epochs(3);
    let consensus = genesis_config.consensus.get_mut();
    consensus.chunk_size = 32;
    consensus.block_tree_depth = 12;
    consensus.block_migration_depth = block_migration_depth;
    // Leave room for a block between rotations so each fork crosses two boundaries
    // within the shallow-fork block budget.
    consensus.vdf.reset_frequency = reset_frequency;

    let peer_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&peer_signer]);

    let genesis = IrysNodeTest::new_genesis(genesis_config)
        .with_time_mode(TimeMode::Real)
        .start_and_wait_for_packing("GENESIS", SECONDS_TO_WAIT)
        .await;
    let peer_config = genesis.testing_peer_with_signer(&peer_signer);
    let peer = genesis
        .testing_peer_with_assignments_and_name(peer_config, "PEER")
        .await?;

    let fork_parent_height = genesis.get_canonical_chain_height().await;
    peer.wait_until_height(fork_parent_height, SECONDS_TO_WAIT)
        .await?;
    let fork_parent = genesis.get_block_by_height(fork_parent_height).await?;
    assert_eq!(
        fork_parent.block_hash,
        peer.get_block_by_height(fork_parent_height)
            .await?
            .block_hash,
        "both private forks must start from the same parent"
    );

    genesis.gossip_disable();
    peer.gossip_disable();

    let (mut genesis_fork, mut peer_fork) = (Vec::new(), Vec::new());
    let max_balanced = block_migration_depth as usize - 2;
    let (diverged_boundary, genesis_seed, peer_seed) = loop {
        if let Some(found) = find_diverged_reset_boundary(
            fork_parent.vdf_limiter_info.global_step_number,
            &genesis_fork,
            &peer_fork,
            rf_u64,
        ) {
            break found;
        }
        eyre::ensure!(
            genesis_fork.len() < max_balanced,
            "private forks did not diverge reset seeds within {max_balanced} blocks/side"
        );
        // After the first private block, cross the next shared boundary on both sides
        // so each fork rotates its own block hash into its seed.
        let target_step = genesis_fork
            .last()
            .zip(peer_fork.last())
            .map(|(l, r)| {
                let last = l
                    .vdf_limiter_info
                    .global_step_number
                    .max(r.vdf_limiter_info.global_step_number);
                (last / rf_u64 + 1) * rf_u64 + 1
            })
            .unwrap_or(0);
        let next_height = fork_parent_height + genesis_fork.len() as u64 + 1;
        let (gb, pb) = tokio::try_join!(
            mine_private_block_toward_step(&genesis, next_height, target_step),
            mine_private_block_toward_step(&peer, next_height, target_step),
        )?;
        genesis_fork.push(gb);
        peer_fork.push(pb);
    };

    tracing::info!(
        boundary = diverged_boundary,
        %genesis_seed,
        %peer_seed,
        blocks_per_side = genesis_fork.len(),
        "private forks carry different seeds at the same reset boundary"
    );

    // Pre-reorg invariant: genesis's buffer holds its own fork's post-boundary output,
    // which differs from peer's output at the same step and must be replaced by the heal.
    let diverged_step = diverged_boundary + 1;
    let genesis_div_out = step_output_in_fork(&genesis_fork, diverged_step)
        .expect("genesis fork must contain diverged step");
    let peer_div_out = step_output_in_fork(&peer_fork, diverged_step)
        .expect("peer fork must contain diverged step");
    assert_ne!(genesis_div_out, peer_div_out);
    let pre_reorg = genesis
        .node_ctx
        .vdf_steps_guard
        .read()
        .get_steps(ii(diverged_step, diverged_step))
        .expect("genesis buffer must hold diverged step before reorg");
    assert_eq!(pre_reorg.0[0], genesis_div_out);

    let canonical_diff = genesis_fork.last().unwrap().cumulative_diff;
    while peer_fork.last().unwrap().cumulative_diff <= canonical_diff {
        eyre::ensure!(
            peer_fork.len() + 1 < block_migration_depth as usize,
            "peer fork could not outweigh genesis while remaining shallower than migration depth"
        );
        let h = fork_parent_height + peer_fork.len() as u64 + 1;
        peer.mine_blocks_without_gossip(1).await?;
        peer_fork.push(peer.get_block_by_height(h).await?);
    }
    eyre::ensure!(
        genesis_fork.len() < block_migration_depth as usize
            && peer_fork.len() < block_migration_depth as usize,
        "both fork suffixes must stay shallower than migration depth {block_migration_depth}"
    );

    let peer_tip = peer_fork.last().unwrap().clone();
    let reorg_future = genesis.wait_for_reorg(SECONDS_TO_WAIT);
    genesis.gossip_enable();
    peer.gossip_enable();
    for block in &peer_fork {
        peer.gossip_block_to_peers(&std::sync::Arc::new(block.clone()))?;
        genesis
            .wait_for_block(&block.block_hash, SECONDS_TO_WAIT)
            .await?;
    }

    let reorg = reorg_future.await?;
    assert_eq!(reorg.fork_parent.block_hash, fork_parent.block_hash);
    assert!(reorg.old_fork.len() < block_migration_depth as usize);
    assert_eq!(reorg.new_tip, peer_tip.block_hash);

    genesis
        .wait_until_height(peer_tip.height, SECONDS_TO_WAIT)
        .await?;
    let canonical_suffix = genesis
        .get_blocks(fork_parent_height + 1, peer_tip.height)
        .await?;
    wait_for_canonical_vdf_buffer(
        &genesis,
        &canonical_suffix,
        diverged_step,
        peer_div_out,
        Duration::from_secs(SECONDS_TO_WAIT as u64),
    )
    .await?;

    // Both nodes must accept blocks mined by the other after healing.
    let gen_ext = genesis.mine_block().await?;
    peer.wait_until_height(gen_ext.height, SECONDS_TO_WAIT)
        .await?;
    assert_eq!(
        peer.get_block_by_height(gen_ext.height).await?.block_hash,
        gen_ext.block_hash
    );

    let peer_ext = peer.mine_block().await?;
    genesis
        .wait_until_height(peer_ext.height, SECONDS_TO_WAIT)
        .await?;
    assert_eq!(
        genesis
            .get_block_by_height(peer_ext.height)
            .await?
            .block_hash,
        peer_ext.block_hash
    );

    // Full sync serves migrated history; confirm the divergent block and healed extensions.
    genesis
        .mine_blocks(block_migration_depth as usize + 1)
        .await?;
    let sync_height = genesis.get_canonical_chain_height().await - block_migration_depth as u64;
    assert!(sync_height > peer_ext.height);
    genesis
        .wait_until_block_index_height(sync_height, SECONDS_TO_WAIT)
        .await?;

    let mut sync_config = genesis.testing_peer();
    sync_config.node_mode = NodeMode::Miner;
    sync_config.consensus.get_mut().expected_genesis_hash = Some(genesis.node_ctx.genesis_hash);
    sync_config.sync_mode = SyncMode::Full;
    let fresh_peer = IrysNodeTest::new(sync_config)
        .with_time_mode(TimeMode::Real)
        .start_with_name("FRESH_PEER")
        .await;
    fresh_peer
        .wait_until_height(sync_height, SECONDS_TO_WAIT * 3)
        .await?;
    for height in 0..=sync_height {
        let expected = genesis.get_block_by_height_from_index(height, false)?;
        let actual = match fresh_peer.get_block_by_height(height).await {
            Ok(block) => block,
            Err(_) => fresh_peer.get_block_by_height_from_index(height, false)?,
        };
        assert_eq!(
            actual.block_hash, expected.block_hash,
            "fresh peer differs at height {height}"
        );
    }

    fresh_peer.stop().await;
    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

async fn mine_private_block_toward_step(
    node: &IrysNodeTest<IrysNodeCtx>,
    height: u64,
    target_step: u64,
) -> eyre::Result<IrysBlockHeader> {
    node.node_ctx.start_vdf();
    let deadline = Instant::now() + Duration::from_secs(SECONDS_TO_WAIT as u64);
    while node.node_ctx.vdf_steps_guard.current_step() < target_step {
        eyre::ensure!(Instant::now() < deadline, "VDF did not reach {target_step}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    node.node_ctx.stop_vdf();
    node.mine_blocks_without_gossip(1).await?;
    node.get_block_by_height(height).await
}

fn block_at(blocks: &[IrysBlockHeader], step: u64) -> Option<&IrysBlockHeader> {
    blocks.iter().find(|b| {
        b.vdf_limiter_info.first_step_number() <= step
            && step <= b.vdf_limiter_info.global_step_number
    })
}

fn find_diverged_reset_boundary(
    fork_parent_step: u64,
    genesis_fork: &[IrysBlockHeader],
    peer_fork: &[IrysBlockHeader],
    reset_frequency: u64,
) -> Option<(u64, H256, H256)> {
    let last_shared = genesis_fork
        .last()?
        .vdf_limiter_info
        .global_step_number
        .min(peer_fork.last()?.vdf_limiter_info.global_step_number);
    let first = fork_parent_step
        .div_ceil(reset_frequency)
        .saturating_mul(reset_frequency);
    (first..=last_shared.saturating_sub(1))
        .step_by(usize::try_from(reset_frequency).ok()?)
        .find_map(|b| {
            let gs = block_at(genesis_fork, b + 1)?.vdf_limiter_info.seed;
            let ps = block_at(peer_fork, b + 1)?.vdf_limiter_info.seed;
            (gs != ps).then_some((b, gs, ps))
        })
}

fn step_output_in_fork(blocks: &[IrysBlockHeader], step: u64) -> Option<H256> {
    let b = block_at(blocks, step)?;
    let idx = usize::try_from(step.checked_sub(b.vdf_limiter_info.first_step_number())?).ok()?;
    b.vdf_limiter_info.steps.0.get(idx).copied()
}

async fn wait_for_canonical_vdf_buffer(
    node: &IrysNodeTest<IrysNodeCtx>,
    canonical_blocks: &[IrysBlockHeader],
    diverged_step: u64,
    expected_diverged_output: H256,
    timeout: Duration,
) -> eyre::Result<()> {
    let deadline = Instant::now() + timeout;
    let signals = &node.node_ctx.service_senders.vdf_reanchor_signals;
    loop {
        let status: Result<(), String> = {
            let state = node.node_ctx.vdf_steps_guard.read();
            let cur = state.current_step();
            let first_buf = cur
                .saturating_sub(state.seeds.len() as u64)
                .saturating_add(1);
            let mut checked = 0_usize;
            let mut check = || -> Result<(), String> {
                for b in canonical_blocks {
                    let (first, last) = (
                        b.vdf_limiter_info.first_step_number(),
                        b.vdf_limiter_info.global_step_number,
                    );
                    if first < first_buf || last > cur {
                        continue;
                    }
                    checked += 1;
                    let buf = state
                        .get_steps(ii(first, last))
                        .map_err(|e| format!("h{} {first}..={last}: {e:#}", b.height))?;
                    if buf.0 != b.vdf_limiter_info.steps.0 {
                        return Err(format!("h{} {first}..={last} mismatch", b.height));
                    }
                }
                let got = state
                    .get_steps(ii(diverged_step, diverged_step))
                    .map_err(|e| format!("diverged step {diverged_step}: {e:#}"))?;
                if got.0.first() != Some(&expected_diverged_output) {
                    return Err(format!("diverged step {diverged_step} mismatch"));
                }
                if signals.is_buffer_suspect() {
                    return Err("buffer still marked suspect".into());
                }
                if checked == 0 {
                    return Err(format!("no canonical blocks in {first_buf}..={cur}"));
                }
                Ok(())
            };
            check()
        };
        if status.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            eyre::bail!(
                "VDF buffer did not converge within {timeout:?}: {}",
                status.unwrap_err()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
