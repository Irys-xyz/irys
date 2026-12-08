// pin Real: this module activates hardforks by timestamp and controls
// time-vs-activation precisely; acceleration is meaningless/hostile to that
// and risks startup-timing flakiness. Every node in this module is pinned.
use crate::utils::{IrysNodeTest, TimeMode};
use irys_chain::IrysNodeCtx;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    CommitmentTransaction, CommitmentTransactionV1, CommitmentTransactionV2, CommitmentTypeV1,
    CommitmentTypeV2, ConsensusConfig, IrysTransactionId, NodeConfig, UnixTimestamp,
    hardfork_config::{Aurora, FrontierParams, IrysHardforkConfig},
    irys::IrysSigner,
};
use rstest::rstest;
use tracing::info;

const ONE_HOUR_SECS: u64 = 3600;
const ACTIVATION_DELAY_SECS: u64 = 10;
// Tests that must submit transactions BEFORE activation need a wider window to
// account for node startup time under parallel CI load (can exceed 10s).
const PRE_ACTIVATION_WINDOW_SECS: u64 = 45;
const AURORA_MIN_VERSION: u8 = 2;
const MAX_BLOCKS_TO_SEARCH: u64 = 5;
const POLL_INTERVAL_MS: u64 = 100;

fn assert_http_bad_request(err: &eyre::Error) {
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("400") || err_msg.contains("Bad Request"),
        "Expected HTTP 400 Bad Request, got: {}",
        err_msg
    );
}

fn now_secs() -> u64 {
    UnixTimestamp::now()
        .expect("system time should be after unix epoch")
        .as_secs()
}

#[derive(Clone, Copy, Debug)]
enum TxVersion {
    V1,
    V2,
}

async fn create_stake_tx(
    node: &IrysNodeTest<IrysNodeCtx>,
    signer: &IrysSigner,
    version: TxVersion,
) -> CommitmentTransaction {
    let price_info = node
        .get_stake_price()
        .await
        .expect("Failed to get stake price");

    let consensus = &node.node_ctx.config.consensus;
    let anchor = node.get_anchor().await.expect("anchor should be available");
    let fee = price_info.fee.try_into().expect("fee should fit in u64");

    let mut stake_tx = create_stake_inner(version, consensus, anchor, fee, price_info.value);
    signer.sign_commitment(&mut stake_tx).unwrap();
    stake_tx
}

fn create_stake_inner(
    version: TxVersion,
    consensus: &ConsensusConfig,
    anchor: irys_types::H256,
    fee: u64,
    value: irys_types::U256,
) -> CommitmentTransaction {
    match version {
        TxVersion::V1 => CommitmentTransaction::V1(irys_types::CommitmentV1WithMetadata {
            tx: CommitmentTransactionV1 {
                commitment_type: CommitmentTypeV1::Stake,
                anchor,
                fee,
                value,
                ..CommitmentTransactionV1::new(consensus)
            },
            metadata: Default::default(),
        }),
        TxVersion::V2 => CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                commitment_type: CommitmentTypeV2::Stake,
                anchor,
                fee,
                value,
                ..CommitmentTransactionV2::new(consensus)
            },
            metadata: Default::default(),
        }),
    }
}

fn default_test_frontier() -> FrontierParams {
    FrontierParams {
        number_of_ingress_proofs_total: 2,
        max_ingress_proofs_per_tx: 80,
        max_ingress_proofs_per_block: 2_200,
        max_ingress_proofs_per_signer_per_tx: 8,
        number_of_ingress_proofs_from_assignees: 0,
    }
}

fn create_funded_signer(config: &mut NodeConfig) -> IrysSigner {
    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer]);
    signer
}

fn create_funded_signers<const N: usize>(config: &mut NodeConfig) -> [IrysSigner; N] {
    let signers: [IrysSigner; N] =
        std::array::from_fn(|_| IrysSigner::random_signer(&config.consensus_config()));
    let signer_refs: Vec<&IrysSigner> = signers.iter().collect();
    config.fund_genesis_accounts(signer_refs);
    signers
}

async fn find_tx_in_blocks(
    node: &IrysNodeTest<IrysNodeCtx>,
    tx_id: &IrysTransactionId,
    max_height: u64,
) -> Option<u64> {
    let mut scanned = 0_u64;
    let mut skipped = 0_u64;
    for height in 1..=max_height {
        if let Ok(block) = node.get_block_by_height(height).await {
            scanned += 1;
            if block.commitment_tx_ids().contains(tx_id) {
                return Some(height);
            }
        } else {
            skipped += 1;
        }
    }
    tracing::debug!(
        ?tx_id,
        scanned,
        skipped,
        max_height,
        "tx not found in {scanned} blocks ({skipped} heights failed to load)"
    );
    None
}

async fn wait_for_wallclock(activation_timestamp: u64) {
    const MAX_WAIT_SECS: u64 = 120;
    // After realtime crosses `activation_timestamp` we hold on monotonic time
    // and keep re-checking realtime: if it ever dips back below activation
    // during the hold (Hyper-V time-sync lurch on WSL2, NTP correction, etc.),
    // we restart the wait. This converts the previous static buffer into an
    // adaptive check — fast on stable hosts, self-correcting on flaky ones.
    const HOLD_DURATION: std::time::Duration = std::time::Duration::from_secs(2);
    let poll_interval = std::time::Duration::from_millis(POLL_INTERVAL_MS);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(MAX_WAIT_SECS);

    loop {
        // Phase 1: wait until realtime first crosses the activation timestamp.
        loop {
            if now_secs() >= activation_timestamp {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("Timed out waiting for wallclock to reach activation timestamp");
            }
            tokio::time::sleep(poll_interval).await;
        }

        // Phase 2: hold for `HOLD_DURATION` of monotonic time, watching for a
        // backward realtime lurch. If realtime stays >= activation throughout,
        // we're past the boundary stably enough to return.
        let hold_end = std::time::Instant::now() + HOLD_DURATION;
        let mut lurched = false;
        while std::time::Instant::now() < hold_end {
            if now_secs() < activation_timestamp {
                lurched = true;
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("Timed out waiting for stable post-activation wallclock");
            }
            tokio::time::sleep(poll_interval).await;
        }
        if !lurched {
            // The final poll-interval sleep in the hold loop above is otherwise
            // unguarded: re-check once more so a lurch landing in that last
            // window restarts the wait instead of returning a false success.
            if now_secs() < activation_timestamp {
                continue;
            }
            return;
        }
        // Realtime dipped below activation mid-hold; loop and re-wait.
    }
}

#[cfg(test)]
mod epoch_block_filtering {
    use super::*;
    use irys_types::SystemLedger;

    const NUM_BLOCKS_IN_EPOCH: usize = 2;

    #[derive(Clone, Copy, Debug)]
    enum AuroraState {
        Disabled,
        PreActivation,
        PostActivation,
    }

    fn aurora_config_with_epoch(state: AuroraState) -> NodeConfig {
        let mut config = NodeConfig::testing_with_epochs(NUM_BLOCKS_IN_EPOCH);
        let aurora = match state {
            AuroraState::Disabled => None,
            AuroraState::PreActivation => Some(Aurora {
                activation_timestamp: UnixTimestamp::from_secs(
                    now_secs().saturating_add(ONE_HOUR_SECS),
                ),
                minimum_commitment_tx_version: AURORA_MIN_VERSION,
            }),
            AuroraState::PostActivation => Some(Aurora {
                activation_timestamp: UnixTimestamp::from_secs(
                    now_secs().saturating_sub(ONE_HOUR_SECS),
                ),
                minimum_commitment_tx_version: AURORA_MIN_VERSION,
            }),
        };
        config.consensus.get_mut().hardforks = IrysHardforkConfig {
            frontier: default_test_frontier(),
            aurora,
            borealis: None,
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };
        config
    }

    /// Test epoch block commitment filtering across different aurora states.
    /// - Disabled: both V1 and V2 included
    /// - PreActivation: both V1 and V2 included
    /// - PostActivation: only V2 included (V1 rejected at mempool with 400 Bad Request)
    #[rstest]
    #[case::aurora_disabled_includes_all(AuroraState::Disabled, true, true)]
    #[case::pre_activation_includes_all(AuroraState::PreActivation, true, true)]
    #[case::post_activation_v2_only(AuroraState::PostActivation, false, true)]
    #[test_log::test(tokio::test)]
    async fn test_epoch_block_commitment_filtering(
        #[case] aurora_state: AuroraState,
        #[case] v1_in_epoch: bool,
        #[case] v2_in_epoch: bool,
    ) -> eyre::Result<()> {
        initialize_tracing();

        let mut config = aurora_config_with_epoch(aurora_state);
        let [signer1, signer2] = create_funded_signers(&mut config);
        let node = IrysNodeTest::new_genesis(config)
            .with_time_mode(TimeMode::Real)
            .start()
            .await;

        // Attempt to post V1 - may be rejected if post-activation
        let v1_tx = create_stake_tx(&node, &signer1, TxVersion::V1).await;
        let v1_result = node.post_commitment_tx(&v1_tx).await;

        // V2 should always be accepted
        let v2_tx = create_stake_tx(&node, &signer2, TxVersion::V2).await;
        node.post_commitment_tx(&v2_tx).await?;

        // Mine to epoch block
        node.mine_blocks(NUM_BLOCKS_IN_EPOCH).await?;

        let block1 = node.get_block_by_height(1).await?;
        let block1_commitments = block1.commitment_tx_ids();

        let epoch_block = node.get_block_by_height(NUM_BLOCKS_IN_EPOCH as u64).await?;
        assert_eq!(
            epoch_block.height % NUM_BLOCKS_IN_EPOCH as u64,
            0,
            "Block should be an epoch block"
        );

        let commitment_tx_ids = epoch_block
            .system_ledgers
            .get(SystemLedger::Commitment as usize)
            .map(|l| &l.tx_ids.0)
            .cloned()
            .unwrap_or_default();

        // Verify V1 presence in mempool, non-epoch block 1, and epoch block
        if v1_in_epoch {
            assert!(
                v1_result.is_ok(),
                "{:?}: V1 should be accepted into mempool",
                aurora_state
            );
            assert!(
                block1_commitments.contains(&v1_tx.id()),
                "{:?}: block 1 should contain V1 commitment",
                aurora_state
            );
            assert!(
                commitment_tx_ids.contains(&v1_tx.id()),
                "{:?}: epoch block should contain V1 commitment",
                aurora_state
            );
        } else {
            let err = v1_result.expect_err(&format!(
                "{:?}: V1 should be rejected by mempool",
                aurora_state
            ));
            assert_http_bad_request(&err);
            assert!(
                !block1_commitments.contains(&v1_tx.id()),
                "{:?}: block 1 should NOT contain V1 commitment",
                aurora_state
            );
            assert!(
                !commitment_tx_ids.contains(&v1_tx.id()),
                "{:?}: epoch block should NOT contain V1 commitment",
                aurora_state
            );
        }

        // Verify V2 presence in block 1 and epoch block
        if v2_in_epoch {
            assert!(
                block1_commitments.contains(&v2_tx.id()),
                "{:?}: block 1 should contain V2 commitment",
                aurora_state
            );
            assert!(
                commitment_tx_ids.contains(&v2_tx.id()),
                "{:?}: epoch block should contain V2 commitment",
                aurora_state
            );
        }

        node.stop().await;
        Ok(())
    }

    /// Wall-clock boundary crossing & epoch-block filtering:
    /// - Pre-activation V1 & V2 accepted and mined in block 1
    /// - Pre-activation V1 left in mempool across activation is filtered out of post-activation blocks
    /// - Post-activation V1 is rejected with 400 Bad Request; post-activation V2 is accepted and mined
    /// - Epoch block falling post-activation still rolls up pre-activation V1 from block 1
    #[test_log::test(tokio::test)]
    async fn slow_test_aurora_activation_boundary_and_epoch_filtering() -> eyre::Result<()> {
        initialize_tracing();

        // This test submits V1/V2 commitments BEFORE activation, so it needs the
        // wider pre-activation window to survive slow node startup under parallel
        // load (the 10s ACTIVATION_DELAY_SECS can be exceeded by startup alone).
        let aurora_activation = now_secs().saturating_add(PRE_ACTIVATION_WINDOW_SECS);
        let mut config = NodeConfig::testing_with_epochs(NUM_BLOCKS_IN_EPOCH);
        config.consensus.get_mut().hardforks = IrysHardforkConfig {
            frontier: default_test_frontier(),
            aurora: Some(Aurora {
                activation_timestamp: UnixTimestamp::from_secs(aurora_activation),
                minimum_commitment_tx_version: AURORA_MIN_VERSION,
            }),
            borealis: None,
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };
        let [signer1, signer2, signer3, signer4, signer5] = create_funded_signers(&mut config);
        let node = IrysNodeTest::new_genesis(config)
            .with_time_mode(TimeMode::Real)
            .start()
            .await;

        let genesis_block = node.get_block_by_height(0).await?;
        assert!(genesis_block.timestamp_secs().as_secs() < aurora_activation);

        // Before activation: submit V1 & V2 to be mined in block 1
        let v1_mined = create_stake_tx(&node, &signer1, TxVersion::V1).await;
        let v2_mined = create_stake_tx(&node, &signer2, TxVersion::V2).await;

        let res_v1_mined = node.post_commitment_tx(&v1_mined).await;
        assert!(
            res_v1_mined.is_ok(),
            "V1 should be accepted before Aurora: {:?}",
            res_v1_mined.err()
        );
        node.post_commitment_tx(&v2_mined).await?;

        // Mine first block (pre-activation) - should include both v1_mined and v2_mined
        let block1 = node.mine_block().await?;
        let block1_timestamp = block1.timestamp_secs().as_secs();
        assert!(
            block1_timestamp < aurora_activation,
            "Block 1 (ts={block1_timestamp}) must be mined before Aurora activation ({aurora_activation})"
        );
        let block1_commitments = block1.commitment_tx_ids();
        assert!(
            block1_commitments.contains(&v1_mined.id()),
            "V1 submitted before activation should be mined in pre-activation block 1"
        );
        assert!(
            block1_commitments.contains(&v2_mined.id()),
            "V2 submitted before activation should be mined in pre-activation block 1"
        );

        // Still pre-activation: submit a V1 tx into mempool and leave it unmined across activation
        let v1_mempool = create_stake_tx(&node, &signer3, TxVersion::V1).await;
        let res_v1_mempool = node.post_commitment_tx(&v1_mempool).await;
        assert!(
            res_v1_mempool.is_ok(),
            "V1 should be accepted into mempool before activation: {:?}",
            res_v1_mempool.err()
        );

        // Wait for wall clock to stably pass activation
        wait_for_wallclock(aurora_activation).await;

        // Post-activation: new V1 rejected with 400 Bad Request; new V2 accepted
        let v1_after = create_stake_tx(&node, &signer4, TxVersion::V1).await;
        let res_v1_after = node.post_commitment_tx(&v1_after).await;
        assert!(
            res_v1_after.is_err(),
            "V1 should be rejected at/after activation boundary"
        );
        assert_http_bad_request(&res_v1_after.unwrap_err());

        let v2_after = create_stake_tx(&node, &signer5, TxVersion::V2).await;
        let res_v2_after = node.post_commitment_tx(&v2_after).await;
        assert!(
            res_v2_after.is_ok(),
            "V2 should be accepted at/after activation boundary: {:?}",
            res_v2_after.err()
        );

        // Mine epoch block 2 (post-activation)
        let epoch_block = node.mine_block().await?;
        assert_eq!(
            epoch_block.height % NUM_BLOCKS_IN_EPOCH as u64,
            0,
            "Block should be an epoch block"
        );
        let epoch_timestamp = epoch_block.timestamp_secs().as_secs();
        assert!(
            epoch_timestamp >= aurora_activation,
            "Epoch block timestamp should be at or after activation"
        );

        let commitment_tx_ids = epoch_block
            .system_ledgers
            .get(SystemLedger::Commitment as usize)
            .map(|l| &l.tx_ids.0)
            .cloned()
            .unwrap_or_default();

        // The epoch rollup should NOT filter out V1 mined before activation,
        // and must NOT include v1_mempool which stayed in mempool past activation.
        assert!(
            commitment_tx_ids.contains(&v1_mined.id()),
            "Epoch block (post-activation) should include V1 from pre-activation block 1"
        );
        assert!(
            commitment_tx_ids.contains(&v2_mined.id()),
            "Epoch block should contain pre-activation V2 commitment"
        );
        assert!(
            !commitment_tx_ids.contains(&v1_mempool.id()),
            "Epoch block must NOT include V1 that stayed in mempool past activation"
        );

        // Mine 2 more post-activation blocks so v2_after is mined and v1_mempool remains excluded
        node.mine_blocks(2).await?;

        assert!(
            find_tx_in_blocks(&node, &v1_mempool.id(), MAX_BLOCKS_TO_SEARCH)
                .await
                .is_none(),
            "V1 tx left in mempool before activation must NOT be mined after activation"
        );
        assert!(
            find_tx_in_blocks(&node, &v2_after.id(), MAX_BLOCKS_TO_SEARCH)
                .await
                .is_some(),
            "V2 tx submitted after activation should be mined"
        );
        info!("Aurora boundary crossing and epoch filtering verified");

        node.stop().await;
        Ok(())
    }
}

#[cfg(test)]
mod borealis_hardfork {
    use super::*;
    use irys_types::{IrysAddress, hardfork_config::Borealis};

    fn create_borealis_config(borealis: Option<Borealis>, aurora: Option<Aurora>) -> NodeConfig {
        let mut config = NodeConfig::testing();
        config.consensus.get_mut().hardforks = IrysHardforkConfig {
            frontier: default_test_frontier(),
            aurora,
            borealis,
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };
        config
    }

    /// Test that Borealis activation is epoch-aligned: even after wall clock passes
    /// the activation timestamp, the hardfork only enables once an epoch block is
    /// created with timestamp >= activation. Also verifies UpdateRewardAddress is
    /// rejected with 400 Bad Request pre-activation and mined post-activation.
    #[test_log::test(tokio::test)]
    async fn test_borealis_epoch_boundary_activation() -> eyre::Result<()> {
        let borealis_activation = now_secs().saturating_add(ACTIVATION_DELAY_SECS);
        let mut config = NodeConfig::testing_with_epochs(2);
        // Set up Aurora (already active) and Borealis (activating soon)
        config.consensus.get_mut().hardforks = IrysHardforkConfig {
            frontier: default_test_frontier(),
            aurora: Some(Aurora {
                activation_timestamp: UnixTimestamp::from_secs(0),
                minimum_commitment_tx_version: AURORA_MIN_VERSION,
            }),
            borealis: Some(Borealis {
                activation_timestamp: UnixTimestamp::from_secs(borealis_activation),
            }),
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };

        let signer = create_funded_signer(&mut config);
        let node = IrysNodeTest::new_genesis(config)
            .with_time_mode(TimeMode::Real)
            .start()
            .await;

        // Stake first (block 1, still in epoch 0 with genesis as epoch block)
        node.post_stake_commitment_with_signer(&signer).await?;
        node.mine_block().await?;

        // Before activation timestamp: UpdateRewardAddress should be rejected with 400
        let new_reward_address = IrysAddress::random();
        let result_pre = node
            .post_update_reward_address(&signer, new_reward_address)
            .await;
        assert!(
            result_pre.is_err(),
            "UpdateRewardAddress should be rejected before activation timestamp"
        );
        assert_http_bad_request(&result_pre.unwrap_err());

        // Wait for wall clock to pass activation timestamp
        wait_for_wallclock(borealis_activation).await;

        // KEY TEST: Wall clock has passed activation, but we haven't mined a new epoch block yet.
        // The current epoch block (genesis) has timestamp < activation, so hardfork should
        // still be disabled even though wall clock has passed activation.
        let result_after_wallclock = node
            .post_update_reward_address(&signer, new_reward_address)
            .await;
        assert!(
            result_after_wallclock.is_err(),
            "UpdateRewardAddress should still be rejected after wall clock passes activation \
             but before epoch block with timestamp >= activation is mined"
        );
        assert_http_bad_request(&result_after_wallclock.unwrap_err());

        // Mine to next epoch boundary - this creates a new epoch block with timestamp >= activation
        node.mine_until_next_epoch().await?;

        // Now hardfork should be active because the new epoch block has timestamp >= activation
        let result_post = node
            .post_update_reward_address(&signer, new_reward_address)
            .await;
        assert!(
            result_post.is_ok(),
            "UpdateRewardAddress should be accepted after epoch block with timestamp >= activation: {:?}",
            result_post.err()
        );

        let tx_post = result_post?;
        node.mine_blocks(2).await?;
        let found = find_tx_in_blocks(&node, &tx_post.id(), MAX_BLOCKS_TO_SEARCH).await;
        assert!(found.is_some(), "UpdateRewardAddress should be mined");

        node.stop().await;
        Ok(())
    }

    /// Test that Borealis disabled (None) rejects UpdateRewardAddress.
    #[test_log::test(tokio::test)]
    async fn test_borealis_disabled_rejects_update_reward_address() -> eyre::Result<()> {
        // Aurora active (V2 required), but Borealis disabled
        let mut config = create_borealis_config(
            None,
            Some(Aurora {
                activation_timestamp: UnixTimestamp::from_secs(0),
                minimum_commitment_tx_version: AURORA_MIN_VERSION,
            }),
        );

        let signer = create_funded_signer(&mut config);
        let node = IrysNodeTest::new_genesis(config)
            .with_time_mode(TimeMode::Real)
            .start()
            .await;

        node.post_stake_commitment_with_signer(&signer).await?;
        node.mine_block().await?;

        let new_reward_address = IrysAddress::random();
        let result = node
            .post_update_reward_address(&signer, new_reward_address)
            .await;
        assert!(
            result.is_err(),
            "UpdateRewardAddress should be rejected when Borealis is disabled"
        );
        assert_http_bad_request(&result.unwrap_err());

        node.stop().await;
        Ok(())
    }
}

#[cfg(test)]
mod peer_sync_recovery {
    use super::*;
    use irys_database::db::IrysDatabaseExt as _;

    const NUM_BLOCKS_IN_EPOCH: usize = 3;
    const NUM_EPOCHS_BEFORE_ACTIVATION: usize = 3;
    const NUM_EPOCHS_AFTER_ACTIVATION: usize = 3; // 3 epochs after Aurora
    const BLOCK_MIGRATION_DEPTH: usize = 2;
    const SECONDS_TO_WAIT: usize = 30;

    /// Tests that a peer node can sync through an Aurora hardfork activation boundary.
    /// Both genesis and peer start together, peer stakes to get partition assignments,
    /// then blocks are mined with V1 commitments before activation and V2 after.
    /// After restart with Aurora enabled, verifies peer syncs correctly through the boundary.
    #[test_log::test(tokio::test)]
    async fn spiky_slow_heavy3_test_aurora_hardfork_recovery_peer_sync() -> eyre::Result<()> {
        initialize_tracing();

        // Step 1: Setup Configuration (Aurora disabled initially)
        let block_migration_depth = BLOCK_MIGRATION_DEPTH;
        let mut genesis_config = NodeConfig::testing_with_epochs(NUM_BLOCKS_IN_EPOCH);
        genesis_config.consensus.get_mut().chunk_size = 32;
        genesis_config.consensus.get_mut().block_migration_depth =
            block_migration_depth.try_into()?;
        genesis_config.consensus.get_mut().hardforks = IrysHardforkConfig {
            frontier: default_test_frontier(),
            aurora: None, // Disabled initially
            borealis: None,
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };

        // Fund signers: 9 for V1 (3 epochs * 3 blocks), 9 for V2 (3 epochs * 3 blocks), 1 for peer
        let signers: [IrysSigner; 19] = create_funded_signers(&mut genesis_config);
        let peer_signer = &signers[18];

        // Step 2: Start Genesis and Peer
        let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
            .with_time_mode(TimeMode::Real)
            .start_and_wait_for_packing("GENESIS", SECONDS_TO_WAIT)
            .await;

        let peer_config = genesis_node.testing_peer_with_signer(peer_signer);
        let peer_node = IrysNodeTest::new(peer_config)
            .with_time_mode(TimeMode::Real)
            .start_with_name("PEER")
            .await;

        // Peer stakes and pledges to participate in the network
        let peer_stake = peer_node.post_stake_commitment(None).await?;
        let peer_pledge = peer_node.post_pledge_commitment(None).await?;

        // Wait for commitments to reach genesis mempool
        genesis_node
            .wait_for_mempool(peer_stake.id(), SECONDS_TO_WAIT)
            .await?;
        genesis_node
            .wait_for_mempool(peer_pledge.id(), SECONDS_TO_WAIT)
            .await?;

        // Mine first epoch to get peer's partition assignments
        genesis_node.mine_blocks(NUM_BLOCKS_IN_EPOCH).await?;
        peer_node
            .wait_for_block_at_height(NUM_BLOCKS_IN_EPOCH as u64, SECONDS_TO_WAIT)
            .await?;

        // Wait for peer to pack its storage module with partition data
        peer_node.wait_for_packing(SECONDS_TO_WAIT).await;
        let mut stopped_peer = peer_node.stop().await;
        info!("Peer has partition assignments and is ready");

        // Step 3: Mine epochs with V1 Commitments + Data Txs
        let mut signer_idx = 0;
        for epoch in 0..NUM_EPOCHS_BEFORE_ACTIVATION {
            for block_in_epoch in 0..NUM_BLOCKS_IN_EPOCH {
                let anchor = genesis_node.get_anchor().await?;
                let signer = &signers[signer_idx];

                // Post V1 commitment
                let v1_tx = create_stake_tx(&genesis_node, signer, TxVersion::V1).await;
                genesis_node.post_commitment_tx(&v1_tx).await?;

                // Post data tx
                let data = format!("pre-aurora-epoch{}-block{}", epoch, block_in_epoch);
                genesis_node
                    .post_data_tx(anchor, data.into_bytes(), signer)
                    .await;

                // Mine block
                genesis_node.mine_block().await?;
                signer_idx += 1;
            }
        }

        let pre_activation_height = genesis_node.get_canonical_chain_height().await;
        info!(
            "Mined {} pre-activation blocks (height: {}), block_migration_depth={}",
            NUM_EPOCHS_BEFORE_ACTIVATION * NUM_BLOCKS_IN_EPOCH,
            pre_activation_height,
            block_migration_depth
        );

        // Step 3.5: Wait for Pre-Aurora Block Migration
        // Calculate expected migrated height (current - migration_depth)
        let pre_aurora_migrated_height = pre_activation_height - block_migration_depth as u64;
        info!(
            "Waiting for block index to reach height {} (chain={} - depth={})",
            pre_aurora_migrated_height, pre_activation_height, block_migration_depth
        );
        genesis_node
            .wait_for_block_in_index_height(pre_aurora_migrated_height, SECONDS_TO_WAIT)
            .await?;
        info!(
            "Pre-Aurora blocks migrated to height {}",
            pre_aurora_migrated_height
        );

        // Validate pre-aurora blocks are in the index with PoA chunks and their txs are in DB
        let mut pre_aurora_tx_count = 0;
        for height in 1..=pre_aurora_migrated_height {
            let block = genesis_node.get_block_by_height_from_index(height, true)?;
            assert!(
                block.poa.chunk.is_some(),
                "Pre-aurora migrated block at height {} should have PoA chunk",
                height
            );
            // Verify all data txs in this block are in the database
            for tx_ids in block.get_data_ledger_tx_ids().unwrap().values() {
                for tx_id in tx_ids {
                    let tx_header = genesis_node.get_tx_header(tx_id)?;
                    assert_eq!(
                        &tx_header.id, tx_id,
                        "Data tx {} from block {} should be in DB",
                        tx_id, height
                    );
                    pre_aurora_tx_count += 1;
                }
            }
        }
        info!(
            "Validated {} pre-Aurora blocks with {} data txs in index",
            pre_aurora_migrated_height, pre_aurora_tx_count
        );

        // Step 4: Stop Both Nodes, Activate Aurora, Restart
        let mut stopped_genesis = genesis_node.stop().await;

        // Set activation in the past so all new blocks are post-activation
        let activation_timestamp = now_secs();

        // Modify genesis config to enable Aurora
        stopped_genesis.cfg.consensus.get_mut().hardforks.aurora = Some(Aurora {
            activation_timestamp: UnixTimestamp::from_secs(activation_timestamp),
            minimum_commitment_tx_version: AURORA_MIN_VERSION,
        });

        // Modify peer config to enable Aurora
        stopped_peer.cfg.consensus.get_mut().hardforks.aurora = Some(Aurora {
            activation_timestamp: UnixTimestamp::from_secs(activation_timestamp),
            minimum_commitment_tx_version: AURORA_MIN_VERSION,
        });

        // Restart genesis with Aurora enabled
        let genesis_node = stopped_genesis.start().await;

        info!("Genesis node restarted with Aurora enabled");

        // Step 5: Mine V2 Commitments + Data Txs after Aurora
        // Continue signer index from pre-Aurora
        let mut v2_signer_idx = NUM_EPOCHS_BEFORE_ACTIVATION * NUM_BLOCKS_IN_EPOCH;
        for epoch in 0..NUM_EPOCHS_AFTER_ACTIVATION {
            for block_in_epoch in 0..NUM_BLOCKS_IN_EPOCH {
                let anchor = genesis_node.get_anchor().await?;
                let signer = &signers[v2_signer_idx];

                // Post V2 commitment (V1 would be rejected now)
                let v2_tx = create_stake_tx(&genesis_node, signer, TxVersion::V2).await;
                genesis_node.post_commitment_tx(&v2_tx).await?;

                // Verify V1 is rejected after activation (only check once per epoch)
                if block_in_epoch == 0 {
                    let v1_tx = create_stake_tx(&genesis_node, signer, TxVersion::V1).await;
                    assert!(
                        genesis_node.post_commitment_tx(&v1_tx).await.is_err(),
                        "V1 should be rejected after Aurora activation"
                    );
                }

                // Post data tx
                let data = format!("post-aurora-epoch{}-block{}", epoch, block_in_epoch);
                genesis_node
                    .post_data_tx(anchor, data.into_bytes(), signer)
                    .await;

                genesis_node.mine_block().await?;
                v2_signer_idx += 1;
            }
        }

        // Mine one additional block to ensure post-Aurora blocks are pushed past migration depth
        genesis_node.mine_block().await?;

        let final_height = genesis_node.get_canonical_chain_height().await;
        info!(
            "Mined {} post-activation blocks + 1 extra (final height: {}), pre_activation_height was {}",
            NUM_EPOCHS_AFTER_ACTIVATION * NUM_BLOCKS_IN_EPOCH,
            final_height,
            pre_activation_height
        );

        // Step 5.5: Wait for Post-Aurora Block Migration
        let post_aurora_migrated_height = final_height - block_migration_depth as u64;
        info!(
            "Waiting for post-Aurora block index to reach height {} (final={} - depth={})",
            post_aurora_migrated_height, final_height, block_migration_depth
        );
        genesis_node
            .wait_for_block_in_index_height(post_aurora_migrated_height, SECONDS_TO_WAIT)
            .await?;
        info!(
            "Post-Aurora blocks migrated to height {}",
            post_aurora_migrated_height
        );

        // Validate all blocks (including post-aurora) are in the index with PoA chunks and their txs are in DB
        let mut total_tx_count = 0;
        for height in 1..=post_aurora_migrated_height {
            let block = genesis_node.get_block_by_height_from_index(height, true)?;
            assert!(
                block.poa.chunk.is_some(),
                "Migrated block at height {} should have PoA chunk",
                height
            );
            // Verify all data txs in this block are in the database
            let mut block_tx_count = 0;
            for tx_ids in block.get_data_ledger_tx_ids().unwrap().values() {
                for tx_id in tx_ids {
                    let tx_header = genesis_node.get_tx_header(tx_id)?;
                    assert_eq!(
                        &tx_header.id, tx_id,
                        "Data tx {} from block {} should be in DB",
                        tx_id, height
                    );
                    block_tx_count += 1;
                }
            }
            total_tx_count += block_tx_count;
        }
        info!(
            "Validated {} blocks with {} total data txs in genesis block index",
            post_aurora_migrated_height, total_tx_count
        );

        // Verify that we have at least one post-Aurora block migrated
        // Pre-activation height was recorded before restart, post-Aurora blocks start after that
        assert!(
            post_aurora_migrated_height > pre_aurora_migrated_height,
            "Should have at least one post-Aurora block migrated: pre={}, post={}",
            pre_aurora_migrated_height,
            post_aurora_migrated_height
        );
        info!(
            "Post-Aurora blocks validated: {} blocks migrated after pre-Aurora height {}",
            post_aurora_migrated_height - pre_aurora_migrated_height,
            pre_aurora_migrated_height
        );

        // Step 6: Wait for Peer to Sync and Verify
        let peer_node = stopped_peer.start().await;
        peer_node
            .wait_for_block_at_height(final_height, SECONDS_TO_WAIT * 2)
            .await?;
        info!("Peer synced to height {}", final_height);

        // Verify chain matches at all heights
        for height in 1..=final_height {
            let genesis_block = genesis_node.get_block_by_height(height).await?;
            let peer_block = peer_node.get_block_by_height(height).await?;
            assert_eq!(
                genesis_block.block_hash, peer_block.block_hash,
                "Block hash mismatch at height {}",
                height
            );
        }
        info!(
            "Verified all {} blocks match between genesis and peer",
            final_height
        );

        // Step 7: Wait for Peer Block Migration and Validate
        peer_node
            .wait_for_block_in_index_height(post_aurora_migrated_height, SECONDS_TO_WAIT * 2)
            .await?;
        info!(
            "Peer block index migrated to height {}",
            post_aurora_migrated_height
        );

        // Verify peer's block index matches genesis AND transactions are in DB (not mempool)
        let mut peer_data_tx_count = 0;
        let mut peer_commitment_tx_count = 0;
        for height in 1..=post_aurora_migrated_height {
            let genesis_block = genesis_node.get_block_by_height_from_index(height, true)?;
            let peer_block = peer_node.get_block_by_height_from_index(height, true)?;
            assert_eq!(
                genesis_block.block_hash, peer_block.block_hash,
                "Block index hash mismatch at height {}",
                height
            );
            assert!(
                peer_block.poa.chunk.is_some(),
                "Peer migrated block at height {} should have PoA chunk",
                height
            );
            // Verify all data txs in this block are in the peer's database (direct DB read, not mempool)
            for tx_ids in peer_block.get_data_ledger_tx_ids().unwrap().values() {
                for tx_id in tx_ids {
                    let tx_header = peer_node
                        .node_ctx
                        .db
                        .view_eyre(|tx| irys_database::tx_header_by_txid(tx, tx_id))?
                        .ok_or_else(|| {
                            eyre::eyre!(
                                "Data tx {} from block {} not found in peer's DB",
                                tx_id,
                                height
                            )
                        })?;
                    assert_eq!(
                        &tx_header.id, tx_id,
                        "Data tx {} from block {} should be in peer's DB",
                        tx_id, height
                    );
                    peer_data_tx_count += 1;
                }
            }
            // Verify all commitment txs in this block are in the peer's database
            for &tx_id in peer_block.commitment_tx_ids() {
                let commitment_tx = peer_node
                    .node_ctx
                    .db
                    .view_eyre(|tx| irys_database::commitment_tx_by_txid(tx, &tx_id))?
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "Commitment tx {} from block {} not found in peer's DB",
                            tx_id,
                            height
                        )
                    })?;
                assert_eq!(
                    commitment_tx.id(),
                    tx_id,
                    "Commitment tx {} from block {} should be in peer's DB",
                    tx_id,
                    height
                );
                peer_commitment_tx_count += 1;
            }
        }
        info!(
            "Peer block index validated for {} migrated blocks with {} data txs and {} commitment txs",
            post_aurora_migrated_height, peer_data_tx_count, peer_commitment_tx_count
        );

        // Step 8: Additional Peer Restart After Sync
        let stopped_peer = peer_node.stop().await;
        info!("Peer stopped for additional restart test");

        let peer_node = stopped_peer.start().await;
        info!("Peer restarted after sync");

        // Wait for peer to reach the same height after restart
        peer_node
            .wait_for_block_at_height(final_height, SECONDS_TO_WAIT * 2)
            .await?;
        info!("Peer synced to height {} after restart", final_height);

        peer_node.stop().await;
        genesis_node.stop().await;
        Ok(())
    }
}
