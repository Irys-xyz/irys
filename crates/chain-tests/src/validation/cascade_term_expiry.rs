use crate::utils::IrysNodeTest;
use crate::validation::next_epoch_boundary;
use irys_config::submodules::StorageSubmodulesConfig;
use irys_reth_node_bridge::irys_reth::shadow_tx::{ShadowTransaction, TransactionPacket};
use irys_types::{
    BoundedFee, DataLedger, H256, NodeConfig, U256, UnixTimestamp, hardfork_config::Cascade,
    hardfork_config::ForBlock,
};
use reth::rpc::types::TransactionTrait as _;

/// Posts one ThirtyDay data tx (`bytes` of data, first byte tagged with `tag` for
/// a unique tx id) at the fee oracle's quoted `term_fee`, and waits for it to land
/// in the mempool. Shared by the fee-model / blocked-set expiry tests.
async fn post_thirty_day(
    ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    signer: &irys_types::irys::IrysSigner,
    tag: u8,
    bytes: usize,
) -> eyre::Result<()> {
    let mut data = vec![9_u8; bytes];
    data[0] = tag;
    let price = ctx
        .get_data_price(DataLedger::ThirtyDay, bytes as u64)
        .await?;
    let tx = signer.create_transaction_with_fees(
        data,
        ctx.get_anchor().await?,
        DataLedger::ThirtyDay,
        BoundedFee::new(price.term_fee),
        None,
    )?;
    let tx = signer.sign_transaction(tx)?;
    ctx.ingest_data_tx(tx.header.clone()).await?;
    ctx.wait_for_mempool(tx.header.id, 30).await?;
    Ok(())
}

/// Consolidated Cascade term-ledger expiry lifecycle test covering:
/// 1. Distinct OneYear (8 epochs) and ThirtyDay (2 epochs) expiry rates & non-negative treasury.
/// 2. Spanning tx head/tail last-write anchoring and partial-frontier survival.
/// 3. Rescue write on an aged partial slot: `fee_set == actual_set` and `recycled ⊆ blocked`.
/// 4. Second expiry with prior-expired surplus: `recycled == {1}`, `blocked == {0, 1}`,
///    `blocked.len() > recycled.len()`, and surplus slots are `is_expired`.
#[test_log::test(tokio::test)]
async fn heavy_cascade_term_ledger_expiry_lifecycle() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2_u64;
    let activation_height = num_blocks_in_epoch;
    let one_year_epoch_length = 8_u64; // expires after 8×2 = 16 blocks
    let thirty_day_epoch_length = 2_u64; // expires after 2×2 = 4 blocks
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 10_u64;
    let expiry_blocks = thirty_day_epoch_length * num_blocks_in_epoch; // 4
    let one_year_expiry_blocks = one_year_epoch_length * num_blocks_in_epoch; // 16

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length,
            thirty_day_epoch_length,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
        // Legacy Cascade expiry layout: Fission reserve allocation replaces it.
        c.hardforks.fission = None;
    });

    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 12)?;
    let ctx = test_node.start_and_wait_for_packing("test", 30).await;

    async fn thirty_day_slots(
        ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        height: u64,
    ) -> eyre::Result<(u64, bool, u64, bool, usize, usize)> {
        let block = ctx.get_block_by_height(height).await?;
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&block.block_hash)
            .expect("epoch snapshot should exist");
        let slots = snapshot.ledgers.get_slots(DataLedger::ThirtyDay);
        Ok((
            slots[0].last_height,
            slots[0].is_expired,
            slots[1].last_height,
            slots[1].is_expired,
            slots.len(),
            snapshot.get_first_unexpired_slot_index(DataLedger::ThirtyDay),
        ))
    }

    async fn assert_fee_model_matches_recycle(
        ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        e: u64,
    ) -> eyre::Result<(
        std::collections::BTreeSet<usize>,
        std::collections::BTreeSet<usize>,
    )> {
        let epoch_block = ctx.get_block_by_height(e).await?;
        let e_total = epoch_block
            .data_ledgers
            .iter()
            .find(|dl| dl.ledger_id == DataLedger::ThirtyDay as u32)
            .map(|dl| dl.total_chunks)
            .unwrap_or(0);
        let parent_block = ctx.get_block_by_height(e - 1).await?;
        let parent_snap = {
            let tree = ctx.node_ctx.block_tree_guard.read();
            tree.get_epoch_snapshot(&parent_block.block_hash)
                .expect("parent epoch snapshot")
        };
        let mut fee_set = parent_snap
            .get_expiring_partition_info(e, DataLedger::ThirtyDay, e_total, ForBlock::active())
            .into_iter()
            .map(|p| p.slot_index)
            .collect::<Vec<_>>();
        fee_set.sort_unstable();
        fee_set.dedup();

        let mut actual_set = {
            let tree = ctx.node_ctx.block_tree_guard.read();
            let snap = tree
                .get_epoch_snapshot(&epoch_block.block_hash)
                .expect("epoch snapshot at E");
            snap.expired_partition_infos
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p.ledger_id == DataLedger::ThirtyDay)
                .map(|p| p.slot_index)
                .collect::<Vec<_>>()
        };
        actual_set.sort_unstable();
        actual_set.dedup();

        assert_eq!(
            fee_set, actual_set,
            "fee-distribution expiring set must equal actual recycle set at epoch E={e}"
        );

        let parent_total = parent_block.ledger_total_chunks(DataLedger::ThirtyDay);
        let blocked: std::collections::BTreeSet<usize> = parent_snap
            .get_all_expired_term_slot_indexes(
                DataLedger::ThirtyDay,
                e,
                ForBlock::active(),
                parent_total,
            )
            .into_iter()
            .collect();
        let recycled: std::collections::BTreeSet<usize> = actual_set.iter().copied().collect();
        assert!(
            recycled.is_subset(&blocked),
            "every recycled slot must be in the non-promotability set: recycled={recycled:?} blocked={blocked:?}"
        );
        Ok((recycled, blocked))
    }

    // Mine past the Cascade activation height
    while ctx.get_canonical_chain_height().await <= activation_height {
        ctx.mine_block().await?;
    }

    // --- Batch 1 @ E_a: 4 OneYear txs (12 chunks) + 4 ThirtyDay txs (12 chunks ->
    //     slot 0 full [0..10), slot 1 partial [10..12), 4th tx spans slot 0/1) ---
    let data = vec![9_u8; 96]; // 3 chunks of 32 bytes
    let data_size = data.len() as u64;
    for i in 0_u8..4 {
        let mut tx_data = data.clone();
        tx_data[0] = i;
        let price = ctx.get_data_price(DataLedger::OneYear, data_size).await?;
        let tx = signer.create_transaction_with_fees(
            tx_data,
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            BoundedFee::new(price.term_fee),
            None,
        )?;
        let tx = signer.sign_transaction(tx)?;
        ctx.ingest_data_tx(tx.header.clone()).await?;
        ctx.wait_for_mempool(tx.header.id, 30).await?;
    }
    for i in 0_u8..4 {
        post_thirty_day(&ctx, &signer, 100 + i, 96).await?;
    }

    let inclusion_block = ctx.mine_block().await?;
    let inclusion_height = inclusion_block.height;
    assert!(
        inclusion_block.treasury > U256::zero(),
        "Treasury should be positive after term tx inclusion (got {})",
        inclusion_block.treasury
    );

    let epoch_a = next_epoch_boundary(inclusion_height, num_blocks_in_epoch);
    while ctx.get_canonical_chain_height().await < epoch_a {
        ctx.mine_block().await?;
    }

    let (s0_la_a, s0_exp_a, s1_la_a, _s1_exp_a, slot_count, _) =
        thirty_day_slots(&ctx, epoch_a).await?;
    assert!(
        slot_count >= 3,
        "expected slots 0 and 1 to both be non-last (slot_count={slot_count})"
    );
    assert_eq!(s0_la_a, epoch_a, "head slot 0 last_height should be E_a");
    assert_eq!(
        s1_la_a, epoch_a,
        "tail slot 1 last_height should be E_a (spanning tx touched both halves)"
    );
    assert!(!s0_exp_a, "head slot 0 must not be expired at E_a");

    // --- Batch 2 @ E_b (> E_a): 1 ThirtyDay tx (3 chunks -> 15/20 in slot 1) ---
    while ctx.get_canonical_chain_height().await <= epoch_a {
        ctx.mine_block().await?;
    }
    post_thirty_day(&ctx, &signer, 110, 96).await?;
    let h2 = ctx.mine_block().await?.height;
    let epoch_b = next_epoch_boundary(h2, num_blocks_in_epoch);
    assert!(
        epoch_b > epoch_a,
        "E_b ({epoch_b}) must be after E_a ({epoch_a})"
    );
    while ctx.get_canonical_chain_height().await < epoch_b {
        ctx.mine_block().await?;
    }

    let (s0_la_b, _, s1_la_b, _, _, _) = thirty_day_slots(&ctx, epoch_b).await?;
    assert_eq!(
        s0_la_b, epoch_a,
        "head slot 0 must stay frozen at E_a after a later tail write"
    );
    assert_eq!(
        s1_la_b, epoch_b,
        "tail slot 1 should advance to its last-write epoch E_b"
    );

    // --- Check 1 @ E_a + 4 (mid_boundary): slot 0 expires, ThirtyDay expires before OneYear ---
    let mid_boundary = epoch_a + expiry_blocks;
    while ctx.get_canonical_chain_height().await < mid_boundary {
        ctx.mine_block().await?;
    }
    let (_, s0_exp_mid, _, s1_exp_mid, _, first_unexpired_mid) =
        thirty_day_slots(&ctx, mid_boundary).await?;
    assert!(
        s0_exp_mid,
        "head slot 0 must expire at E_a+{expiry_blocks}={mid_boundary}"
    );
    assert!(
        !s1_exp_mid,
        "tail slot 1 must still be ALIVE at E_a+{expiry_blocks}"
    );
    assert_eq!(first_unexpired_mid, 1);

    let mid_block = ctx.get_block_by_height(mid_boundary).await?;
    let (mid_expired, mid_td_first, mid_oy_first) = {
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&mid_block.block_hash)
            .expect("epoch snapshot at mid boundary");
        (
            snapshot.expired_partition_infos.clone().unwrap_or_default(),
            snapshot.get_first_unexpired_slot_index(DataLedger::ThirtyDay),
            snapshot.get_first_unexpired_slot_index(DataLedger::OneYear),
        )
    };
    for h in (inclusion_height + 1)..=mid_boundary {
        let block = ctx.get_block_by_height(h).await?;
        assert!(
            block.treasury >= U256::zero(),
            "Treasury must never go negative (height={h})"
        );
    }
    assert!(
        mid_expired
            .iter()
            .any(|p| p.ledger_id == DataLedger::ThirtyDay),
        "expected ThirtyDay partitions expired at height {mid_boundary}"
    );
    assert!(
        !mid_expired
            .iter()
            .any(|p| p.ledger_id == DataLedger::OneYear),
        "OneYear should not expire yet at height {mid_boundary}"
    );
    assert!(
        mid_td_first > mid_oy_first,
        "ThirtyDay should advance first unexpired slot before OneYear (td={mid_td_first}, oy={mid_oy_first})"
    );
    let _ = assert_fee_model_matches_recycle(&ctx, mid_boundary).await?;

    // --- Check 2 @ E_b + 4: partial frontier slot 1 (15/20) must NOT expire ---
    let tail_partial_check = epoch_b + expiry_blocks;
    while ctx.get_canonical_chain_height().await < tail_partial_check {
        ctx.mine_block().await?;
    }
    let (_, _, _, s1_exp_late, _, first_unexpired_late) =
        thirty_day_slots(&ctx, tail_partial_check).await?;
    assert!(
        !s1_exp_late,
        "partially written frontier slot 1 must NOT expire at E_b+{expiry_blocks}={tail_partial_check}"
    );
    assert_eq!(first_unexpired_late, 1);

    // --- Rescue write @ E_b + 6: write 3 chunks (15 -> 18/20) into aged slot 1;
    //     verify fee_set == actual_set and recycled ⊆ blocked ---
    let rescue_epoch = tail_partial_check + num_blocks_in_epoch;
    while ctx.get_canonical_chain_height().await < rescue_epoch - 1 {
        ctx.mine_block().await?;
    }
    post_thirty_day(&ctx, &signer, 111, 96).await?;
    while ctx.get_canonical_chain_height().await < rescue_epoch {
        ctx.mine_block().await?;
    }
    let (_, _, s1_la_rescue, s1_exp_rescue, _, _) = thirty_day_slots(&ctx, rescue_epoch).await?;
    assert!(!s1_exp_rescue);
    assert_eq!(s1_la_rescue, rescue_epoch);
    let _ = assert_fee_model_matches_recycle(&ctx, rescue_epoch).await?;

    // --- Batch 3 @ E_c: write 6 chunks (64B = 2 chunks + 128B = 4 chunks) filling slot 1
    //     [18..20) and spilling into slot 2 [20..24) ---
    post_thirty_day(&ctx, &signer, 112, 64).await?;
    post_thirty_day(&ctx, &signer, 113, 128).await?;
    let h3 = ctx.mine_block().await?.height;
    let epoch_c = next_epoch_boundary(h3, num_blocks_in_epoch);
    while ctx.get_canonical_chain_height().await < epoch_c {
        ctx.mine_block().await?;
    }
    let (_, _, s1_la_c, s1_exp_c, _, _) = thirty_day_slots(&ctx, epoch_c).await?;
    assert!(
        !s1_exp_c,
        "slot 1 must still be alive at its fill epoch E_c"
    );
    assert_eq!(s1_la_c, epoch_c);

    // --- Check 3 @ E_c + 4: slot 1 recycles; slot 0 is prior-expired surplus in blocked ---
    let tail_expiry = epoch_c + expiry_blocks;
    while ctx.get_canonical_chain_height().await < tail_expiry {
        ctx.mine_block().await?;
    }
    let (_, _, _, s1_exp_final, _, first_unexpired_final) =
        thirty_day_slots(&ctx, tail_expiry).await?;
    assert!(
        s1_exp_final,
        "once fully written, tail slot 1 must expire at E_c+{expiry_blocks}={tail_expiry}"
    );
    assert!(
        first_unexpired_final > 1,
        "first-unexpired ThirtyDay slot should advance past 1 (got {first_unexpired_final})"
    );

    let (recycled, blocked) = assert_fee_model_matches_recycle(&ctx, tail_expiry).await?;
    assert_eq!(
        recycled,
        std::collections::BTreeSet::from([1]),
        "slot B(1) must be the sole newly-recycled slot at {tail_expiry} (got {recycled:?})"
    );
    assert!(
        blocked.len() > recycled.len(),
        "blocked set must strictly exceed recycle set: recycled={recycled:?} blocked={blocked:?}"
    );
    let parent_block = ctx.get_block_by_height(tail_expiry - 1).await?;
    let parent_snap = {
        let tree = ctx.node_ctx.block_tree_guard.read();
        tree.get_epoch_snapshot(&parent_block.block_hash)
            .expect("parent epoch snapshot")
    };
    let parent_slots = parent_snap.ledgers.get_slots(DataLedger::ThirtyDay);
    for extra in blocked.difference(&recycled) {
        assert!(
            parent_slots[*extra].is_expired,
            "blocked slot {extra} not in recycle set must be previously expired"
        );
    }
    assert!(
        blocked.contains(&0) && !recycled.contains(&0),
        "slot A(0) must be in blocked surplus: recycled={recycled:?} blocked={blocked:?}"
    );

    // --- Late boundary: OneYear slot 0 expires ---
    let late_boundary = next_epoch_boundary(
        inclusion_height + one_year_expiry_blocks,
        num_blocks_in_epoch,
    );
    while ctx.get_canonical_chain_height().await < late_boundary {
        ctx.mine_block().await?;
    }
    let late_block = ctx.get_block_by_height(late_boundary).await?;
    let (late_expired, late_td_first, late_oy_first) = {
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&late_block.block_hash)
            .expect("epoch snapshot at late boundary");
        (
            snapshot.expired_partition_infos.clone().unwrap_or_default(),
            snapshot.get_first_unexpired_slot_index(DataLedger::ThirtyDay),
            snapshot.get_first_unexpired_slot_index(DataLedger::OneYear),
        )
    };
    for h in (mid_boundary + 1)..=late_boundary {
        let block = ctx.get_block_by_height(h).await?;
        assert!(
            block.treasury >= U256::zero(),
            "Treasury must never go negative (height={h})"
        );
    }
    assert!(
        late_expired
            .iter()
            .any(|p| p.ledger_id == DataLedger::OneYear),
        "expected OneYear partitions expired at height {late_boundary}"
    );
    assert!(
        late_oy_first > mid_oy_first,
        "OneYear first unexpired slot should advance (before={mid_oy_first}, after={late_oy_first})"
    );
    assert!(
        late_td_first >= mid_td_first,
        "ThirtyDay should remain at least as expired (before={mid_td_first}, after={late_td_first})"
    );

    ctx.stop().await;
    Ok(())
}

/// Mid-chain Cascade activation transition and indexed term-ledger expiry:
/// 1. Pre-activation (`cascade = None`): writing Submit chunks leaves `last_height = 0`
///    and `active_ledgers = 2`, and pre-activation blocks make up > half the chain.
/// 2. Stop -> set `cascade.activation_timestamp = tip + 1` -> restart:
///    `active_ledgers` becomes 4 (`OneYear` + `ThirtyDay` added).
/// 3. Post-activation Submit write advances `last_height` to the processing epoch.
/// 4. Post-activation ThirtyDay write (12 chunks -> 2 slots) expires after `expiry_window`
///    and resolves through the block index across the pre-activation ThirtyDay-less gap.
#[test_log::test(tokio::test)]
async fn slow_heavy_cascade_midchain_activation_transition_and_indexed_expiry() -> eyre::Result<()>
{
    let num_blocks_in_epoch = 2_u64;
    let one_year_epoch_length = 8_u64;
    let thirty_day_epoch_length = 2_u64; // expires 2×2 = 4 blocks after last write
    let expiry_window = thirty_day_epoch_length * num_blocks_in_epoch; // 4
    let chunk_size = 32_u64;
    // Threshold = 10 - 10/2 = 5 chunks; 3 single-chunk Submit txs stay in slot 0.
    // 12 ThirtyDay chunks overflow 10-chunk slot 0 into slot 1 so slot 0 can expire.
    let num_chunks_in_partition = 10_u64;

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.hardforks.cascade = None;
    });

    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 5)?;
    let node = test_node.start_and_wait_for_packing("test", 30).await;

    async fn post_submit_chunk(
        node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        signer: &irys_types::irys::IrysSigner,
        chunk_size: u64,
        tag: u8,
    ) -> eyre::Result<()> {
        let mut data = vec![7_u8; chunk_size as usize];
        data[0] = tag;
        let anchor = node.get_anchor().await?;
        let tx = node.post_data_tx(anchor, data, signer).await;
        node.wait_for_mempool(tx.header.id, 30).await?;
        Ok(())
    }

    async fn submit_state(
        node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    ) -> eyre::Result<(u64, usize, usize)> {
        let h = node.get_canonical_chain_height().await;
        let block = node.get_block_by_height(h).await?;
        let tree = node.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&block.block_hash)
            .expect("epoch snapshot should exist at tip");
        let slots = snapshot.ledgers.get_slots(DataLedger::Submit);
        Ok((
            slots[0].last_height,
            slots.len(),
            snapshot.ledgers.active_ledgers().len(),
        ))
    }

    // 1. Pre-activation Submit writes across 2 epochs -> last_height stays 0
    for tag in 0_u8..2 {
        post_submit_chunk(&node, &signer, chunk_size, tag).await?;
        let boundary = next_epoch_boundary(
            node.get_canonical_chain_height().await + 1,
            num_blocks_in_epoch,
        );
        while node.get_canonical_chain_height().await < boundary {
            node.mine_block().await?;
        }
    }

    let (pre_last_height, pre_slot_count, pre_ledger_count) = submit_state(&node).await?;
    assert_eq!(pre_ledger_count, 2);
    assert_eq!(pre_slot_count, 1);
    assert_eq!(pre_last_height, 0);

    // Keep pre-activation phase > half the chain at ThirtyDay expiry so index binary search
    // probes a pre-activation (ThirtyDay-less) block.
    let pre_activation_target = 18_u64;
    while node.get_canonical_chain_height().await < pre_activation_target {
        node.mine_block().await?;
    }

    // 2. Activate Cascade mid-chain via stop -> activation_timestamp = tip + 1 -> restart
    let tip_height = node.get_canonical_chain_height().await;
    let activation_timestamp = node
        .get_block_by_height(tip_height)
        .await?
        .timestamp_secs()
        .as_secs()
        + 1;
    let mut stopped = node.stop().await;
    stopped.cfg.consensus.get_mut().hardforks.cascade = Some(Cascade {
        activation_timestamp: UnixTimestamp::from_secs(activation_timestamp),
        one_year_epoch_length,
        thirty_day_epoch_length,
        annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
    });
    let node = stopped.start().await;

    for _ in 0..(2 * num_blocks_in_epoch) {
        node.mine_block().await?;
    }
    let (_, _, mid_ledger_count) = submit_state(&node).await?;
    assert_eq!(mid_ledger_count, 4);

    // 3. Post-activation Submit write advances slot 0 last_height
    post_submit_chunk(&node, &signer, chunk_size, 200).await?;
    let write_height = node.mine_block().await?.height;
    let boundary = next_epoch_boundary(write_height, num_blocks_in_epoch);
    while node.get_canonical_chain_height().await < boundary {
        node.mine_block().await?;
    }

    let (post_last_height, post_slot_count, _) = submit_state(&node).await?;
    assert_eq!(post_slot_count, 1);
    assert!(post_last_height > pre_last_height);
    assert_eq!(post_last_height, boundary);

    // 4. Post-activation ThirtyDay write (12 chunks -> 2 slots) expires and resolves through index
    for i in 0_u8..4 {
        post_thirty_day(&node, &signer, i, 96).await?;
    }
    let td_write_height = node.mine_block().await?.height;
    let td_write_epoch = next_epoch_boundary(td_write_height, num_blocks_in_epoch);
    while node.get_canonical_chain_height().await < td_write_epoch {
        node.mine_block().await?;
    }

    {
        let block = node.get_block_by_height(td_write_epoch).await?;
        let tree = node.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&block.block_hash)
            .expect("epoch snapshot should exist");
        let slots = snapshot.ledgers.get_slots(DataLedger::ThirtyDay);
        assert!(
            slots.len() >= 2 && !slots[0].is_expired,
            "ThirtyDay slot 0 must be non-last and not yet expired"
        );
    }

    let expiry_epoch = td_write_epoch + expiry_window;
    while node.get_canonical_chain_height().await < expiry_epoch {
        node.mine_block().await?;
    }
    assert!(node.get_canonical_chain_height().await >= expiry_epoch);

    {
        let block = node.get_block_by_height(expiry_epoch).await?;
        let tree = node.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&block.block_hash)
            .expect("epoch snapshot should exist");
        let slots = snapshot.ledgers.get_slots(DataLedger::ThirtyDay);
        assert!(
            slots[0].is_expired,
            "ThirtyDay slot 0 must be expired/recycled at the expiry epoch"
        );
    }

    node.stop().await;
    Ok(())
}

/// Closes the refund side of the fee/recycle alignment with the same rigor as
/// the distribution side: a Submit slot RESCUED at its expiry epoch must emit
/// neither a `TermFeeReward` nor a `PermFeeRefund` that round, and the refund
/// must instead land when the slot ACTUALLY recycles later (deferred, not lost,
/// and never doubled).
///
/// Scenario (nbe=2, submit_ledger_epoch_length=2 -> window=4, C=10):
/// 1. Epoch L: post one UNPROMOTED publish-data tx (6 chunks; chunks never
///    uploaded) -> lands in Submit slot 0, allocates empty slots so slot 0 is
///    non-last. slot 0 last_height=L; it holds an unpromoted tx (refund-eligible).
/// 2. Idle the full window so slot 0 ages to its expiry epoch E = L + 4.
/// 3. Epoch E: post another (unpromoted) tx into slot 0 -> touch rescues it.
///    Assert the epoch block at E has ZERO TermFeeReward and ZERO PermFeeRefund:
///    the rescued slot is neither settled nor refunded.
/// 4. Epoch F: post a tx that fills slot 0 exactly (10/10 chunks). Only
///    fully-written slots may recycle — a partially written frontier slot stays
///    live so later appends never land in an expired slot.
/// 5. Epoch F + 4: slot 0 (last write F) finally recycles -> the deferred
///    PermFeeRefund for its unpromoted txs lands here.
#[test_log::test(tokio::test)]
async fn heavy_cascade_rescued_slot_defers_reward_and_refund() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2_u64;
    let activation_height = num_blocks_in_epoch;
    let one_year_epoch_length = 8_u64;
    let thirty_day_epoch_length = 2_u64;
    let submit_ledger_epoch_length = 2_u64;
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 10_u64;
    let window = submit_ledger_epoch_length * num_blocks_in_epoch; // 4

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.epoch.submit_ledger_epoch_length = submit_ledger_epoch_length;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length,
            thirty_day_epoch_length,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
    });

    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 5)?;
    let ctx = test_node.start_and_wait_for_packing("test", 30).await;

    // Counts (TermFeeReward, PermFeeRefund) shadow txs in the block at `height`.
    async fn expiry_shadow_counts(
        ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        height: u64,
    ) -> eyre::Result<(usize, usize)> {
        let block = ctx.get_block_by_height(height).await?;
        let evm = ctx.wait_for_evm_block(block.evm_block_hash, 30).await?;
        let (mut rewards, mut refunds) = (0_usize, 0_usize);
        for tx in evm.body.transactions {
            let mut input = tx.input().as_ref();
            if let Ok(shadow) = ShadowTransaction::decode(&mut input)
                && let Some(packet) = shadow.as_v1()
            {
                match packet {
                    TransactionPacket::TermFeeReward(_) => rewards += 1,
                    TransactionPacket::PermFeeRefund(_) => refunds += 1,
                    _ => {}
                }
            }
        }
        Ok((rewards, refunds))
    }

    // Maps each PermFeeRefund in the block at `height` to its CL tx id -> amount.
    // Keys on the refund's `irys_ref` (the CL tx id), NOT `target`: every tx in
    // this test shares one signer, so address keying cannot tell them apart.
    // Asserts each CL tx is refunded at most once per block (no double-settlement).
    async fn refund_amounts_by_tx(
        ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        height: u64,
    ) -> eyre::Result<std::collections::HashMap<H256, U256>> {
        let block = ctx.get_block_by_height(height).await?;
        let evm = ctx.wait_for_evm_block(block.evm_block_hash, 30).await?;
        let mut refunds = std::collections::HashMap::new();
        for tx in evm.body.transactions {
            let mut input = tx.input().as_ref();
            if let Ok(shadow) = ShadowTransaction::decode(&mut input)
                && let Some(TransactionPacket::PermFeeRefund(refund)) = shadow.as_v1()
            {
                let tx_id = H256::from_slice(refund.irys_ref.as_slice());
                let amount = U256::from_le_bytes(refund.amount.to_le_bytes());
                assert!(
                    refunds.insert(tx_id, amount).is_none(),
                    "duplicate PermFeeRefund for CL tx {tx_id} in block {height}"
                );
            }
        }
        Ok(refunds)
    }

    while ctx.get_canonical_chain_height().await <= activation_height {
        ctx.mine_block().await?;
    }

    // Epoch L: one unpromoted 6-chunk publish tx -> Submit slot 0 (non-last).
    let anchor = ctx.get_anchor().await?;
    let tx1 = ctx
        .post_data_tx(anchor, vec![1_u8; 6 * chunk_size as usize], &signer)
        .await;
    ctx.wait_for_mempool(tx1.header.id, 30).await?;
    let l = next_epoch_boundary(ctx.mine_block().await?.height, num_blocks_in_epoch);
    while ctx.get_canonical_chain_height().await < l {
        ctx.mine_block().await?;
    }

    // Idle through the window so slot 0 ages to its expiry epoch E = L + window.
    let e = l + window;
    while ctx.get_canonical_chain_height().await < e - 1 {
        ctx.mine_block().await?;
    }

    // Resume in epoch E: a second (unpromoted) tx into slot 0 -> rescued.
    let anchor = ctx.get_anchor().await?;
    let tx2 = ctx
        .post_data_tx(anchor, vec![2_u8; chunk_size as usize], &signer)
        .await;
    ctx.wait_for_mempool(tx2.header.id, 30).await?;
    while ctx.get_canonical_chain_height().await < e {
        ctx.mine_block().await?;
    }

    // Phase A: the rescued slot must NOT be settled or refunded this epoch.
    let (rewards_at_e, refunds_at_e) = expiry_shadow_counts(&ctx, e).await?;
    assert_eq!(
        rewards_at_e, 0,
        "rescued Submit slot must not emit a TermFeeReward at its (skipped) expiry epoch E={e}"
    );
    assert_eq!(
        refunds_at_e, 0,
        "rescued Submit slot must not emit a PermFeeRefund at its (skipped) expiry epoch E={e}"
    );

    // Fill slot 0 exactly (chunks 7-9; total 10/10) in epoch F: only a
    // fully-written slot may recycle, and the fill refreshes its clock to F.
    let anchor = ctx.get_anchor().await?;
    let tx3 = ctx
        .post_data_tx(anchor, vec![3_u8; 3 * chunk_size as usize], &signer)
        .await;
    ctx.wait_for_mempool(tx3.header.id, 30).await?;
    let f = next_epoch_boundary(ctx.mine_block().await?.height, num_blocks_in_epoch);
    while ctx.get_canonical_chain_height().await < f {
        ctx.mine_block().await?;
    }

    // The fill must have landed: slot 0 survived the rescue window and its
    // expiry clock now counts from F — otherwise the recycle assertion below
    // would fail obliquely.
    {
        let block = ctx.get_block_by_height(f).await?;
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snapshot = tree
            .get_epoch_snapshot(&block.block_hash)
            .expect("epoch snapshot should exist");
        let slot0 = &snapshot.ledgers.get_slots(DataLedger::Submit)[0];
        assert!(!slot0.is_expired, "slot 0 must still be alive at F={f}");
        assert_eq!(
            slot0.last_height, f,
            "the fill must refresh slot 0's expiry clock to F={f}"
        );
        // Interim promotability: while live (after the rescued-slot tx was
        // appended, before the recycle epoch), slot 0 must retain a partition
        // assignment — the third bug leg (permanently non-promotable rescued
        // slot) does not recur.
        assert!(
            !slot0.partitions.is_empty(),
            "rescued slot 0 must retain its partition assignment while live at F={f}"
        );
    }

    // Phase B: when the slot ACTUALLY recycles (F + window), the deferred refund
    // for its unpromoted txs lands — proving the refund was deferred, not lost.
    let recycle = f + window;
    while ctx.get_canonical_chain_height().await < recycle {
        ctx.mine_block().await?;
    }
    // The deferred refunds settle exactly once per unpromoted tx in the rescued
    // slot, each for its full perm_fee — the outcome the fully-written-gate fix
    // preserves: charged txs are honored, never stranded, never doubled. All three
    // txs (tx1/tx2/tx3) are unpromoted here (chunks never uploaded), so each must
    // be refunded; a promoted tx would instead be absent from the refund set.
    let refunds = refund_amounts_by_tx(&ctx, recycle).await?;
    for tx in [&tx1, &tx2, &tx3] {
        let perm_fee: U256 = tx
            .header
            .perm_fee
            .expect("unpromoted data tx must carry a perm_fee")
            .into();
        let tx_id = tx.header.id;
        assert_eq!(
            refunds.get(&tx_id).copied(),
            Some(perm_fee),
            "unpromoted tx {tx_id} must be refunded exactly its perm_fee once when \
             slot 0 recycles at F+{window}={recycle}"
        );
    }
    // Exactly the three rescued-slot txs are refunded: no spurious or duplicate
    // settlement of any other tx.
    assert_eq!(
        refunds.len(),
        3,
        "exactly the three unpromoted rescued-slot txs must be refunded at recycle, \
         got {refunds:?}"
    );
    // Settlement side of the same deferral: the TermFeeReward the rescued slot was
    // denied at the skipped epoch E (Phase A asserted zero there) must now be emitted
    // when the slot actually recycles — the term fees are distributed, not lost.
    let (rewards_at_recycle, _) = expiry_shadow_counts(&ctx, recycle).await?;
    assert!(
        rewards_at_recycle >= 1,
        "the deferred TermFeeReward must be emitted when slot 0 actually recycles at \
         F+{window}={recycle} (got {rewards_at_recycle})"
    );

    ctx.stop().await;
    Ok(())
}

/// Pre-Cascade replay-identity guard for the Submit-ledger expiry-fee path.
///
/// The write-window exclusion in `get_expiring_partition_info` mirrors the
/// `last_height` touch, which is Cascade-gated. But the Submit fee path runs
/// unconditionally (Submit is always live), so the exclusion MUST be gated on
/// the block's Cascade status too. Otherwise, pre-activation, a slot that
/// actually recycles (no touch to rescue it) would be silently dropped from the
/// settled set — diverging from the original master binary and breaking
/// bit-identical replay of pre-Cascade history.
///
/// This is the pre-activation twin of
/// `heavy_cascade_term_ledger_expiry_lifecycle`: there the touch
/// RESCUES the late-filled slot, so it is excluded from BOTH sets and they match
/// at "without slot 1". Here Cascade is inactive, the slot is NOT rescued, so it
/// must appear in BOTH the fee set and the actual recycle set.
///
/// Scenario (nbe=2, submit_ledger_epoch_length=2 -> window=4, C=10 chunks), with
/// NO Cascade configured:
/// 1. Epoch L: write 12 Submit chunks -> slot 0 full, slot 1 partial (frontier);
///    extra empty slots so slot 1 is non-last. Slot 1 allocated at L.
/// 2. Idle the full window so slot 1 ages to its expiry epoch E = L + 4.
/// 3. Epoch E: write again -> lands in slot 1. Pre-Cascade there is NO touch, so
///    slot 1 still expires at E (its `last_height` stays L).
///
/// At E the fee-predicted set (parent, `cascade_active=false`) must equal the
/// actual recycle set AND contain the recycled slot. The buggy unconditional
/// exclusion (`cascade_active=true`) would instead DROP that slot — demonstrated
/// explicitly so a regression in the gate fails here.
#[test_log::test(tokio::test)]
async fn heavy_pre_cascade_submit_expiry_fee_model_matches_actual_recycle() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2_u64;
    let submit_ledger_epoch_length = 2_u64;
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 10_u64;
    let window = submit_ledger_epoch_length * num_blocks_in_epoch; // 4

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.epoch.submit_ledger_epoch_length = submit_ledger_epoch_length;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        // Cascade intentionally NOT configured: this exercises pre-activation
        // behavior, where the last_height touch is gated off.
        c.hardforks.cascade = None;
        // Legacy pre-Cascade layout: Fission reserve allocation replaces it.
        c.hardforks.fission = None;
    });

    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 5)?;
    let ctx = test_node.start_and_wait_for_packing("test", 30).await;

    // Post one unpromoted publish-data tx (chunks never uploaded) -> grows the
    // Submit ledger's `total_chunks`. `chunks` controls how many chunks it spans.
    async fn post_submit(
        ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        signer: &irys_types::irys::IrysSigner,
        chunk_size: u64,
        tag: u8,
        chunks: usize,
    ) -> eyre::Result<()> {
        let mut data = vec![7_u8; chunks * chunk_size as usize];
        data[0] = tag;
        let anchor = ctx.get_anchor().await?;
        let tx = ctx.post_data_tx(anchor, data, signer).await;
        ctx.wait_for_mempool(tx.header.id, 30).await?;
        Ok(())
    }

    // Get past genesis epoch processing into a steady state.
    while ctx.get_canonical_chain_height().await <= num_blocks_in_epoch {
        ctx.mine_block().await?;
    }

    // Epoch L: 4 txs × 3 chunks = 12 chunks -> slot 0 full, slot 1 partial frontier.
    for i in 0_u8..4 {
        post_submit(&ctx, &signer, chunk_size, i, 3).await?;
    }
    let l = next_epoch_boundary(ctx.mine_block().await?.height, num_blocks_in_epoch);
    while ctx.get_canonical_chain_height().await < l {
        ctx.mine_block().await?;
    }

    // Idle through the window so slot 1 ages to its expiry epoch E = L + window.
    let e = l + window;
    while ctx.get_canonical_chain_height().await < e - 1 {
        ctx.mine_block().await?;
    }

    // Resume exactly in epoch E: write into the (still-frontier) slot 1. No touch
    // pre-Cascade, so slot 1 still expires here.
    post_submit(&ctx, &signer, chunk_size, 200, 3).await?;
    while ctx.get_canonical_chain_height().await < e {
        ctx.mine_block().await?;
    }

    // Submit's cumulative total_chunks at the epoch block E (the value the
    // producer/validator feed to the fee calc).
    let epoch_block = ctx.get_block_by_height(e).await?;
    let e_total = epoch_block
        .data_ledgers
        .iter()
        .find(|dl| dl.ledger_id == DataLedger::Submit as u32)
        .map(|dl| dl.total_chunks)
        .unwrap_or(0);
    let parent_block = ctx.get_block_by_height(e - 1).await?;

    // Actual recycle set recorded by the NEW epoch snapshot at E.
    let mut actual_set = {
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snap = tree
            .get_epoch_snapshot(&epoch_block.block_hash)
            .expect("epoch snapshot at E");
        snap.expired_partition_infos
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.ledger_id == DataLedger::Submit)
            .map(|p| p.slot_index)
            .collect::<Vec<_>>()
    };
    actual_set.sort_unstable();
    actual_set.dedup();

    // The late-filled headroom slot MUST recycle pre-Cascade (no touch rescue).
    // If this is empty the setup failed to age a non-last slot — fail loudly
    // rather than let the equality assert pass vacuously.
    assert!(
        !actual_set.is_empty(),
        "expected a Submit slot to actually recycle at E={e} pre-Cascade \
         (got empty recycle set; setup failed to age a non-last slot)"
    );

    // Fee-predicted set with the CORRECT pre-activation gate (cascade_active=false):
    // no window exclusion, so it must equal what actually recycles.
    let mut fee_set = {
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snap = tree
            .get_epoch_snapshot(&parent_block.block_hash)
            .expect("parent epoch snapshot");
        snap.get_expiring_partition_info(e, DataLedger::Submit, e_total, ForBlock::inactive())
            .into_iter()
            .map(|p| p.slot_index)
            .collect::<Vec<_>>()
    };
    fee_set.sort_unstable();
    fee_set.dedup();

    assert_eq!(
        fee_set, actual_set,
        "pre-Cascade: fee-distribution set (cascade_active=false) must equal the \
         actual recycle set at E={e}; dropping a recycled slot diverges from the \
         original master binary and breaks pre-Cascade replay"
    );

    // Demonstrate the divergence the gate prevents: with the exclusion
    // erroneously applied pre-activation (cascade_active=true), the late-filled
    // slot is dropped from the settled set even though it recycles.
    let mut fee_set_buggy = {
        let tree = ctx.node_ctx.block_tree_guard.read();
        let snap = tree
            .get_epoch_snapshot(&parent_block.block_hash)
            .expect("parent epoch snapshot");
        snap.get_expiring_partition_info(e, DataLedger::Submit, e_total, ForBlock::active())
            .into_iter()
            .map(|p| p.slot_index)
            .collect::<Vec<_>>()
    };
    fee_set_buggy.sort_unstable();
    fee_set_buggy.dedup();

    assert_ne!(
        fee_set_buggy, actual_set,
        "sanity: the unconditional exclusion (cascade_active=true) must DROP the \
         recycled slot here — this is exactly the divergence the Cascade gate \
         prevents pre-activation"
    );

    ctx.stop().await;
    Ok(())
}

/// Cascade-active last-write expiry for the PERMANENT (Publish) ledger.
///
/// `touch_active_ledger_slots` iterates `Ledgers::active_ledgers()`, which
/// includes Publish — so when `publish_ledger_epoch_length` makes perm slots
/// expirable, the last-write touch applies to them too. The term-ledger tests
/// above never exercise this (Publish data only grows via promotion), so this
/// test pins the perm path end-to-end.
///
/// Scenario (nbe=2, publish_ledger_epoch_length=4 -> window=8, perm slot C=4):
/// 1. Promote a full slot's worth of data (4 chunks) -> fills perm slot 0; the
///    epoch allocates a headroom slot 1 (empty), stamped `last_height = a1`.
/// 2. Idle an epoch (no Publish data) so the headroom slot 1 ages unchanged.
/// 3. Promote another 4 chunks -> fills slot 1 at a LATER epoch a2; the touch
///    advances slot 1's `last_height` from its allocation epoch a1 to a2 (and
///    allocates slot 2, so slot 1 is now non-last and expiry-eligible).
/// 4. At a1 + window the slot WOULD expire if anchored to its allocation epoch;
///    with last-write anchoring it survives because its last write was a2 > a1.
///
/// On `master` (touch gated off / absent) slot 1 keeps `last_height = a1` and
/// both the step-3 advance and the step-4 retention assertions fail.
#[test_log::test(tokio::test)]
async fn heavy_cascade_publish_last_write_expiry() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2_u64;
    let activation_height = num_blocks_in_epoch;
    let one_year_epoch_length = 8_u64;
    let thirty_day_epoch_length = 2_u64;
    let publish_ledger_epoch_length = 4_u64;
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 4_u64; // perm slot capacity = 4 chunks
    let window = publish_ledger_epoch_length * num_blocks_in_epoch; // 8
    let full_slot_bytes = (num_chunks_in_partition * chunk_size) as usize; // fills one slot

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.epoch.publish_ledger_epoch_length = Some(publish_ledger_epoch_length);
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.num_chunks_in_recall_range = 1;
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length,
            thirty_day_epoch_length,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
        // Legacy Publish expiry layout: Fission reserve allocation replaces it.
        c.hardforks.fission = None;
    });

    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 5)?;
    let node = test_node.start_and_wait_for_packing("test", 30).await;

    // Post and fully promote one publish-data tx (Submit -> Publish), growing the
    // Publish ledger's `total_chunks` by `bytes`-worth of chunks.
    async fn promote_publish(
        node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
        signer: &irys_types::irys::IrysSigner,
        bytes: usize,
        tag: u8,
    ) -> eyre::Result<()> {
        let mut data = vec![7_u8; bytes];
        data[0] = tag;
        let anchor = node.get_anchor().await?;
        let tx = node.post_data_tx(anchor, data, signer).await;
        node.wait_for_mempool(tx.header.id, 30).await?;
        node.upload_chunks(&tx).await?;
        node.mine_block().await?; // confirm in Submit, trigger ingress-proof generation
        node.wait_for_ingress_proofs_no_mining(vec![tx.header.id], 30)
            .await?;
        node.mine_block().await?; // promote Submit -> Publish
        Ok(())
    }

    // Mine past Cascade activation so the perm/term expiry machinery is live.
    while node.get_canonical_chain_height().await <= activation_height {
        node.mine_block().await?;
    }

    // --- Batch 1: fill perm slot 0; epoch allocates headroom slot 1. ---
    promote_publish(&node, &signer, full_slot_bytes, 1).await?;
    node.mine_until_next_epoch().await?;
    let a1 = node.get_canonical_chain_height().await;
    let a1_slot1_last_height = {
        let snapshot = node.get_canonical_epoch_snapshot();
        let slots = snapshot.ledgers.get_slots(DataLedger::Publish);
        assert!(
            slots.len() >= 2,
            "expected >=2 perm slots after batch 1 (got {})",
            slots.len()
        );
        slots[1].last_height
    };

    // --- Idle one epoch with no Publish data: headroom slot 1 must not move. ---
    node.mine_until_next_epoch().await?;

    // --- Batch 2: fill perm slot 1 at a later epoch; touch advances its clock. ---
    promote_publish(&node, &signer, full_slot_bytes, 2).await?;
    node.mine_until_next_epoch().await?;
    let a2 = node.get_canonical_chain_height().await;
    assert!(
        a2 > a1,
        "batch 2 epoch (a2={a2}) must be after batch 1 epoch (a1={a1})"
    );
    let a2_slot1_last_height = {
        let snapshot = node.get_canonical_epoch_snapshot();
        let slots = snapshot.ledgers.get_slots(DataLedger::Publish);
        assert!(
            slots.len() >= 3,
            "expected >=3 perm slots after batch 2 (got {})",
            slots.len()
        );
        slots[1].last_height
    };

    // CORE: the Cascade touch advanced the previously-allocated headroom slot to
    // its actual write epoch. On master it would keep its allocation last_height.
    assert!(
        a2_slot1_last_height > a1_slot1_last_height,
        "Cascade touch must advance perm slot 1's last_height from its allocation \
         epoch ({a1_slot1_last_height}) to its write epoch (got {a2_slot1_last_height})"
    );

    // --- Retention: at a1 + window the slot would expire if anchored to its
    //     allocation epoch; last-write anchoring keeps it alive (last write a2). ---
    let alloc_anchored_expiry = a1 + window;
    assert!(
        a2 < alloc_anchored_expiry,
        "test setup drift: batch 2 epoch (a2={a2}) must precede a1+window ({alloc_anchored_expiry})"
    );
    while node.get_canonical_chain_height().await < alloc_anchored_expiry {
        node.mine_block().await?;
    }
    let snapshot = node.get_canonical_epoch_snapshot();
    let slots = snapshot.ledgers.get_slots(DataLedger::Publish);
    assert!(
        slots.len() >= 3,
        "slot 1 must remain non-last (expiry-eligible) at a1+window"
    );
    assert!(
        !slots[1].is_expired,
        "perm slot 1 must still be ALIVE at a1+window ({alloc_anchored_expiry}): its \
         last write was a2={a2}, so last-write anchoring retains it (allocation-anchored \
         expiry would have recycled it here)"
    );
    drop(snapshot);

    node.stop().await;
    Ok(())
}

/// NC-0042 P1 (clean-cutover, mixed-mode): a Submit tx **included before Cascade
/// activation** must be correctly perm-fee-refunded when its slot **expires after
/// activation**, and the chain must progress past that expiry epoch without a
/// §4c-induced halt. The §4c rejection + the refund/fee algorithm are
/// intentionally NOT Cascade-gated (see the CLEAN-CUTOVER note above the §4c block
/// in `block_validation`), so this exercises them across the pre→post activation
/// boundary — the coverage the all-pre-Cascade (`perm_refund`) and no-expiry
/// midchain (`slow_heavy_cascade_midchain_activation_transition_and_indexed_expiry`) tests each leave open.
///
/// A single unpromoted 16-chunk tx (512B / 32B) spans slots 0..3 with a 4-chunk
/// partition, so slot 0 is non-last (expirable) and the tx is attributed to it.
/// We activate Cascade mid-chain BEFORE slot 0's expiry, then mine until the
/// refund shadow-tx appears — the expiry height is found data-driven because the
/// allocation→fill anchoring transition at activation can shift it.
#[test_log::test(tokio::test)]
async fn slow_heavy_cascade_midchain_submit_expiry_refunds_across_activation() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2_u64;
    let submit_ledger_epoch_length = 2_u64;
    let one_year_epoch_length = 8_u64;
    let thirty_day_epoch_length = 2_u64;
    let chunk_size = 32_u64;
    // Small partition so one 16-chunk tx spans several slots ⇒ slot 0 is non-last.
    let num_chunks_in_partition = 4_u64;
    let data_size = 512_usize;

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.epoch.submit_ledger_epoch_length = submit_ledger_epoch_length;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        // Cascade intentionally NOT configured yet — activated mid-chain below.
        c.hardforks.cascade = None;
        // Cascade transition fixture: Fission would replace its slot layout.
        c.hardforks.fission = None;
    });

    let user = config.new_random_signer();
    let user_addr = user.address();
    config.fund_genesis_accounts(vec![&user]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 8)?;
    let node = test_node
        .start_and_wait_for_packing("midchain_expiry", 30)
        .await;

    // === Pre-Cascade: include one UNPROMOTED Submit tx (no chunks uploaded → never
    // promoted → refundable). Its 16 chunks span slots 0..3, so slot 0 is non-last
    // and will expire; the tx is attributed to slot 0 by its start offset. ===
    let anchor = node.get_block_by_height(0).await?.block_hash;
    let tx = node
        .post_data_tx(anchor, vec![1_u8; data_size], &user)
        .await;
    let tx_perm_fee = tx.header.perm_fee.expect("data tx must carry a perm_fee");
    node.wait_for_mempool(tx.header.id, 20).await?;
    node.mine_block().await?;
    // One epoch so the slot allocation settles while still pre-Cascade.
    node.mine_until_next_epoch().await?;
    let pre_activation_height = node.get_canonical_chain_height().await;

    // === Activate Cascade mid-chain: stop → set activation = tip+1 → restart. Anchor
    // to the chain tip's timestamp (NOT wall-clock): tip + 1s is strictly after every
    // pre-restart block (`cascade_at` activates on inclusive >=), so historical blocks
    // stay pre-activation and only newly mined blocks are cascade-active — deterministic
    // and immune to a backward CLOCK_REALTIME lurch (see block_producer::current_timestamp). ===
    let tip_height = node.get_canonical_chain_height().await;
    let activation_timestamp = node
        .get_block_by_height(tip_height)
        .await?
        .timestamp_secs()
        .as_secs()
        + 1;
    let mut stopped = node.stop().await;
    stopped.cfg.consensus.get_mut().hardforks.cascade = Some(Cascade {
        activation_timestamp: UnixTimestamp::from_secs(activation_timestamp),
        one_year_epoch_length,
        thirty_day_epoch_length,
        annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
    });
    let node = stopped.start().await;

    // === Mine post-activation until slot 0 expires and `tx` is refunded. The
    // expiry epoch is detected data-driven (scan each epoch block's shadow txs for
    // a PermFeeRefund to the user) rather than hard-coded, since the anchoring
    // transition can move it. ===
    let mut refund_amount = U256::from(0);
    let mut refund_height = 0_u64;
    const MAX_EPOCHS: usize = 16;
    'mine: for _ in 0..MAX_EPOCHS {
        let (_, height) = node.mine_until_next_epoch().await?;
        let block = node.get_block_by_height(height).await?;
        let evm_block = node.wait_for_evm_block(block.evm_block_hash, 20).await?;
        for evm_tx in evm_block.body.transactions {
            if evm_tx.input().len() < 4 {
                continue;
            }
            let Ok(shadow_tx) = ShadowTransaction::decode(&mut evm_tx.input().as_ref()) else {
                continue;
            };
            let Some(TransactionPacket::PermFeeRefund(refund)) = shadow_tx.as_v1() else {
                continue;
            };
            if refund.target == user_addr.to_alloy_address() {
                refund_amount = U256::from_le_bytes(refund.amount.to_le_bytes());
                refund_height = height;
                break 'mine;
            }
        }
    }

    // The refund settled AFTER activation (mixed-mode: pre-Cascade inclusion,
    // post-activation expiry) — the §4c/refund path ran cascade-active over a
    // pre-activation tx and did not halt.
    assert!(
        refund_height > pre_activation_height,
        "refund must settle after Cascade activation (refund_height={refund_height}, \
         pre_activation_height={pre_activation_height})"
    );
    assert_eq!(
        refund_amount, tx_perm_fee,
        "pre-Cascade-included unpromoted tx must be refunded its full perm_fee at the \
         post-activation expiry"
    );
    // Chain kept progressing past the expiry epoch (no §4c-induced stall).
    assert!(
        node.get_canonical_chain_height().await >= refund_height,
        "chain must progress past the post-activation expiry epoch"
    );

    node.stop().await;
    Ok(())
}
