//! endpoint tests

use crate::{api::price_endpoint_request, utils::IrysNodeTest};
use actix_web::http::header::ContentType;
use irys_api_server::routes::price::PriceInfo;
use irys_types::{
    DataLedger, U256, UnixTimestamp,
    storage_pricing::{calculate_perm_fee_from_config, calculate_term_fee_from_config},
};

#[test_log::test(tokio::test)]
async fn pricing_endpoint_default_queries() -> eyre::Result<()> {
    // setup
    let ctx = IrysNodeTest::default_async().start().await;
    let address = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    let chunk_size = ctx.node_ctx.config.consensus.chunk_size;

    // 1. A lot of data (5 * chunk_size)
    {
        let data_size_bytes = chunk_size * 5;
        let replica_count = ctx
            .node_ctx
            .config
            .publish_replica_count_at(UnixTimestamp::from_secs(0));
        let expected_term_fee = calculate_term_fee_from_config(
            data_size_bytes,
            &ctx.node_ctx.config.consensus,
            replica_count,
            ctx.node_ctx.config.consensus.genesis.genesis_price,
            UnixTimestamp::from_secs(0),
        )?;
        let expected_perm_fee = calculate_perm_fee_from_config(
            data_size_bytes,
            &ctx.node_ctx.config.consensus,
            replica_count,
            ctx.node_ctx
                .config
                .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), expected_term_fee)?,
            ctx.node_ctx.config.consensus.genesis.genesis_price,
            UnixTimestamp::from_secs(0),
        )?;

        let response = price_endpoint_request(&address, DataLedger::Publish, data_size_bytes).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            &ContentType::json().to_string()
        );
        let price_info = response.json::<PriceInfo>().await?;
        assert_eq!(price_info.perm_fee, expected_perm_fee.amount);
        assert_eq!(price_info.term_fee, expected_term_fee);
        assert_eq!(price_info.ledger, 0);
        assert_eq!(price_info.bytes, data_size_bytes);
        assert!(
            data_size_bytes > chunk_size,
            "for the test to be accurate, the requested size must be larger to the configs chunk size"
        );
    }

    // 2. Small data (4 bytes, rounds up to chunk_size)
    {
        let data_size_bytes = 4_u64;
        let expected_base_fee = {
            let epochs_for_storage = ctx
                .node_ctx
                .config
                .consensus
                .years_to_epochs(ctx.node_ctx.config.consensus.safe_minimum_number_of_years);
            let cost_per_chunk_per_epoch = ctx
                .node_ctx
                .config
                .consensus
                .cost_per_chunk_per_epoch_at(UnixTimestamp::from_secs(0))?;
            let epochs_per_year =
                irys_types::U256::from(ctx.node_ctx.config.consensus.epochs_per_year());
            let decay_rate_per_epoch =
                irys_types::storage_pricing::Amount::new(irys_types::storage_pricing::safe_div(
                    ctx.node_ctx.config.consensus.decay_rate.amount,
                    epochs_per_year,
                )?);
            let cost_per_chunk_duration_adjusted = cost_per_chunk_per_epoch
                .cost_per_replica(epochs_for_storage, decay_rate_per_epoch)?
                .replica_count(
                    ctx.node_ctx
                        .config
                        .publish_replica_count_at(UnixTimestamp::from_secs(0)),
                )?;

            cost_per_chunk_duration_adjusted.base_network_fee(
                U256::from(chunk_size),
                chunk_size,
                ctx.node_ctx.config.consensus.genesis.genesis_price,
            )?
        };
        let replica_count = ctx
            .node_ctx
            .config
            .publish_replica_count_at(UnixTimestamp::from_secs(0));
        let expected_term_fee = calculate_term_fee_from_config(
            chunk_size,
            &ctx.node_ctx.config.consensus,
            replica_count,
            ctx.node_ctx.config.consensus.genesis.genesis_price,
            UnixTimestamp::from_secs(0),
        )?;
        let expected_perm_fee = expected_base_fee.amount
            + ctx
                .node_ctx
                .config
                .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), expected_term_fee)?;

        let response = price_endpoint_request(&address, DataLedger::Publish, data_size_bytes).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            &ContentType::json().to_string()
        );
        let price_info = response.json::<PriceInfo>().await?;
        assert_eq!(price_info.perm_fee, expected_perm_fee);
        assert_eq!(price_info.term_fee, expected_term_fee);
        assert_eq!(price_info.ledger, 0);
        assert_eq!(price_info.bytes, chunk_size);
        assert!(
            data_size_bytes < chunk_size,
            "for the test to be accurate, the requested size must be smaller to the configs chunk size"
        );
    }

    // 3. Submit ledger is not user-targetable → 400
    {
        let response = price_endpoint_request(&address, DataLedger::Submit, chunk_size).await;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    // 4. Max tx size boundary & u64::MAX overflow guard
    {
        let max_bytes = ctx.node_ctx.config.consensus.mempool.max_data_tx_chunks * chunk_size;

        let response = price_endpoint_request(&address, DataLedger::Publish, max_bytes).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let response = price_endpoint_request(&address, DataLedger::Publish, max_bytes + 1).await;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

        let response = price_endpoint_request(&address, DataLedger::Publish, u64::MAX).await;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

        let response = price_endpoint_request(&address, DataLedger::Publish, chunk_size).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    // 5. Round data chunk up (chunk_size + 1 → 2 * chunk_size)
    {
        let data_size_bytes = chunk_size + 1;
        let expected_base_fee = {
            let epochs_for_storage = ctx
                .node_ctx
                .config
                .consensus
                .years_to_epochs(ctx.node_ctx.config.consensus.safe_minimum_number_of_years);
            let cost_per_chunk_per_epoch = ctx
                .node_ctx
                .config
                .consensus
                .cost_per_chunk_per_epoch_at(UnixTimestamp::from_secs(0))?;
            let epochs_per_year =
                irys_types::U256::from(ctx.node_ctx.config.consensus.epochs_per_year());
            let decay_rate_per_epoch =
                irys_types::storage_pricing::Amount::new(irys_types::storage_pricing::safe_div(
                    ctx.node_ctx.config.consensus.decay_rate.amount,
                    epochs_per_year,
                )?);
            let cost_per_chunk_duration_adjusted = cost_per_chunk_per_epoch
                .cost_per_replica(epochs_for_storage, decay_rate_per_epoch)?
                .replica_count(
                    ctx.node_ctx
                        .config
                        .publish_replica_count_at(UnixTimestamp::from_secs(0)),
                )?;

            cost_per_chunk_duration_adjusted.base_network_fee(
                U256::from(chunk_size * 2),
                chunk_size,
                ctx.node_ctx.config.consensus.genesis.genesis_price,
            )?
        };
        let replica_count = ctx
            .node_ctx
            .config
            .publish_replica_count_at(UnixTimestamp::from_secs(0));
        let expected_term_fee = calculate_term_fee_from_config(
            chunk_size * 2,
            &ctx.node_ctx.config.consensus,
            replica_count,
            ctx.node_ctx.config.consensus.genesis.genesis_price,
            UnixTimestamp::from_secs(0),
        )?;
        let expected_perm_fee = expected_base_fee.amount
            + ctx
                .node_ctx
                .config
                .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), expected_term_fee)?;

        let response = price_endpoint_request(&address, DataLedger::Publish, data_size_bytes).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            &ContentType::json().to_string()
        );
        let price_info = response.json::<PriceInfo>().await?;
        assert_eq!(price_info.perm_fee, expected_perm_fee);
        assert_eq!(price_info.term_fee, expected_term_fee);
        assert_eq!(price_info.ledger, 0);
        assert_eq!(price_info.bytes, chunk_size * 2);
        assert_ne!(
            data_size_bytes, chunk_size,
            "for the test to be accurate, the requested size must not be equal to the configs chunk size"
        );
    }

    ctx.stop().await;
    Ok(())
}

// Ensure correct behavior when EMA trend is increasing.
// We expect the pricing endpoint to choose the LOWER of the two EMAs
// during the last quarter. This yields lower IRYS amounts (higher USD price -> lower IRYS).
#[test_log::test(tokio::test)]
async fn pricing_ema_switches_at_last_quarter_boundary() -> eyre::Result<()> {
    // Setup: Configure with interval of 4 blocks
    // Last 25% = 1 block (tip height % interval == 3)
    let price_adjustment_interval = 4;
    let mut config = crate::utils::IrysNodeTest::<()>::default_async().cfg;
    crate::utils::set_ema_price_adjustment_interval(
        config.consensus.get_mut(),
        price_adjustment_interval,
    );

    // Configure mock oracle with consistent price increases (smoothing_interval = 999999).
    // This ensures ema_price_1_interval_ago > ema_price_2_intervals_ago throughout the test.
    config.oracles = vec![irys_types::OracleConfig::Mock {
        initial_price: irys_types::storage_pricing::Amount::token(rust_decimal_macros::dec!(1.0))
            .unwrap(),
        incremental_change: irys_types::storage_pricing::Amount::token(rust_decimal_macros::dec!(
            0.05
        ))
        .unwrap(),
        smoothing_interval: 999999,
        initial_direction_up: true,
        poll_interval_ms: 500,
    }];

    // Fund a test signer so we can submit a tx using the quoted price
    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let ctx = crate::utils::IrysNodeTest::new_genesis(config)
        .start()
        .await;
    let address = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    let data_size_bytes = ctx.node_ctx.config.consensus.chunk_size;

    // mine 2 full intervals so public pricing diverges from genesis
    ctx.mine_two_ema_intervals(price_adjustment_interval)
        .await?;

    // Stage 1: NOT in last quarter (interval=4)
    let mut last_block = ctx
        .ema_mine_until_tip_not_in_last_quarter(price_adjustment_interval)
        .await?;

    let ema_stage1 = ctx
        .node_ctx
        .block_tree_guard
        .read()
        .get_ema_snapshot(&last_block.block_hash)
        .expect("EMA snapshot should exist");

    assert!(
        ema_stage1.ema_price_1_interval_ago.amount > ema_stage1.ema_price_2_intervals_ago.amount,
        "With consistent price increases, newer EMA should be higher"
    );

    verify_pricing_uses_ema(
        &ctx,
        &address,
        data_size_bytes,
        ema_stage1.ema_price_2_intervals_ago, // Standard pricing (lower EMA)
        "(NOT in last quarter): should use lower ema_price_2_intervals_ago",
    )
    .await?;

    // Stage 2: First block of last quarter (interval=4)
    last_block = ctx
        .ema_mine_until_tip_in_last_quarter(price_adjustment_interval)
        .await?;

    let ema_stage2 = ctx
        .node_ctx
        .block_tree_guard
        .read()
        .get_ema_snapshot(&last_block.block_hash)
        .expect("EMA snapshot should exist");

    assert!(
        ema_stage2.ema_price_1_interval_ago.amount > ema_stage2.ema_price_2_intervals_ago.amount,
        "With consistent price increases, newer EMA should be higher"
    );

    // Last quarter uses the LOWER of the two EMAs for public pricing
    verify_pricing_uses_ema(
        &ctx,
        &address,
        data_size_bytes,
        ema_stage2.ema_price_2_intervals_ago,
        "Last quarter: should use lower-of-two (ema_price_2_intervals_ago)",
    )
    .await?;

    let data = vec![1_u8; 1024];
    ctx.post_publish_data_tx(&signer, data)
        .await
        .expect("Tx using API price at last-quarter boundary was not accepted");

    ctx.stop().await;
    Ok(())
}

// Same boundary test when EMA trend is decreasing, plus verifying a quote obtained
// on the last tip before an interval roll stays valid across the roll.
#[test_log::test(tokio::test)]
async fn pricing_ema_switches_at_last_quarter_boundary_decreasing_and_quote_survives_roll()
-> eyre::Result<()> {
    // Configure with interval of 4 blocks
    let price_adjustment_interval = 4;
    let mut config = crate::utils::IrysNodeTest::<()>::default_async().cfg;
    crate::utils::set_ema_price_adjustment_interval(
        config.consensus.get_mut(),
        price_adjustment_interval,
    );

    // Configure mock oracle with an initially decreasing trend
    config.oracles = vec![irys_types::OracleConfig::Mock {
        initial_price: irys_types::storage_pricing::Amount::token(rust_decimal_macros::dec!(1.0))
            .unwrap(),
        incremental_change: irys_types::storage_pricing::Amount::token(rust_decimal_macros::dec!(
            0.05
        ))
        .unwrap(),
        smoothing_interval: 999999,
        initial_direction_up: false,
        poll_interval_ms: 500,
    }];

    // Fund a test signer so we can submit txs using the quoted price
    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    let ctx = crate::utils::IrysNodeTest::new_genesis(config)
        .start()
        .await;
    let address = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    let data_size_bytes = ctx.node_ctx.config.consensus.chunk_size;

    // mine 2 full intervals so public pricing diverges from genesis
    ctx.mine_two_ema_intervals(price_adjustment_interval)
        .await?;

    // Stage 1: NOT in last quarter (interval=4)
    let mut last_block = ctx
        .ema_mine_until_tip_not_in_last_quarter(price_adjustment_interval)
        .await?;

    let ema_stage1 = ctx
        .node_ctx
        .block_tree_guard
        .read()
        .get_ema_snapshot(&last_block.block_hash)
        .expect("EMA snapshot should exist");

    verify_pricing_uses_ema(
        &ctx,
        &address,
        data_size_bytes,
        ema_stage1.ema_price_2_intervals_ago,
        "(NOT in last quarter): should use lower ema_price_2_intervals_ago",
    )
    .await?;

    // Stage 2: First block of last quarter (interval=4, tip_height % 4 == 3)
    last_block = ctx
        .ema_mine_until_tip_in_last_quarter(price_adjustment_interval)
        .await?;
    let tip_height = last_block.height;
    assert_eq!(
        tip_height % price_adjustment_interval,
        price_adjustment_interval - 1
    );
    let ema_stage2 = ctx
        .node_ctx
        .block_tree_guard
        .read()
        .get_ema_snapshot(&last_block.block_hash)
        .expect("EMA snapshot should exist");

    // Ensure we're in the decreasing scenario
    assert!(
        ema_stage2.ema_price_1_interval_ago.amount < ema_stage2.ema_price_2_intervals_ago.amount,
        "Expected newer EMA to be lower (decreasing trend)"
    );

    verify_pricing_uses_ema(
        &ctx,
        &address,
        data_size_bytes,
        ema_stage2.ema_price_1_interval_ago,
        "Last quarter: should use lower-of-two (ema_price_1_interval_ago)",
    )
    .await?;

    // Submit a tx priced via the API at the last-quarter boundary and ensure acceptance
    let data = vec![2_u8; 1024];
    ctx.post_publish_data_tx(&signer, data)
        .await
        .expect("Tx using API price in decreasing last-quarter scenario was not accepted");

    // Capture quote at the last tip before the interval roll, then roll the interval
    let quote = ctx
        .get_data_price(DataLedger::Publish, data_size_bytes)
        .await?;

    let roll_block = ctx.mine_block().await?;
    assert_eq!(roll_block.height, tip_height + 1);
    assert!(roll_block.height.is_multiple_of(price_adjustment_interval));
    let ema_after_roll = ctx
        .get_ema_snapshot(&roll_block.block_hash)
        .expect("EMA snapshot should exist");
    assert_eq!(
        ema_after_roll.ema_for_public_pricing(),
        ema_stage2.ema_price_1_interval_ago,
        "The roll should move ema_price_1_interval_ago into public pricing"
    );

    let tx = signer.create_publish_transaction(
        vec![3_u8; data_size_bytes as usize],
        ctx.get_anchor().await?,
        quote.perm_fee.into(),
        quote.term_fee.into(),
    )?;
    let tx = signer.sign_transaction(tx)?;
    // Panics with the response body if the mempool rejects the quoted fees.
    ctx.post_data_tx_raw(&tx.header).await;

    let replica_count = ctx
        .node_ctx
        .config
        .publish_replica_count_at(UnixTimestamp::from_secs(0));
    let expected_term_fee = calculate_term_fee_from_config(
        data_size_bytes,
        &ctx.node_ctx.config.consensus,
        replica_count,
        ema_stage2.ema_price_1_interval_ago,
        UnixTimestamp::from_secs(0),
    )?;
    let expected_perm_fee = calculate_perm_fee_from_config(
        data_size_bytes,
        &ctx.node_ctx.config.consensus,
        replica_count,
        ctx.node_ctx
            .config
            .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), expected_term_fee)?,
        ema_stage2.ema_price_1_interval_ago,
        UnixTimestamp::from_secs(0),
    )?;
    assert_eq!(
        (quote.term_fee, quote.perm_fee),
        (expected_term_fee, expected_perm_fee.amount),
        "Last tip before roll: quote should use lower-of-two (ema_price_1_interval_ago)"
    );

    ctx.stop().await;
    Ok(())
}

/// Helper function to verify pricing API uses the expected EMA value
async fn verify_pricing_uses_ema(
    ctx: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    address: &str,
    data_size_bytes: u64,
    expected_ema: irys_types::IrysTokenPrice,
    block_description: &str,
) -> eyre::Result<()> {
    // Calculate expected fees using the provided EMA
    let replica_count = ctx
        .node_ctx
        .config
        .publish_replica_count_at(UnixTimestamp::from_secs(0));
    let expected_term_fee = calculate_term_fee_from_config(
        data_size_bytes,
        &ctx.node_ctx.config.consensus,
        replica_count,
        expected_ema,
        UnixTimestamp::from_secs(0),
    )?;

    let expected_perm_fee = calculate_perm_fee_from_config(
        data_size_bytes,
        &ctx.node_ctx.config.consensus,
        replica_count,
        ctx.node_ctx
            .config
            .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), expected_term_fee)?,
        expected_ema,
        UnixTimestamp::from_secs(0),
    )?;

    // Query the pricing API
    let response = price_endpoint_request(address, DataLedger::Publish, data_size_bytes).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let price_info = response.json::<PriceInfo>().await?;

    // Validate the API response matches our expected calculation
    assert_eq!(
        price_info.perm_fee, expected_perm_fee.amount,
        "{} - perm_fee mismatch",
        block_description
    );
    assert_eq!(
        price_info.term_fee, expected_term_fee,
        "{} - term_fee mismatch",
        block_description
    );

    Ok(())
}

#[test_log::test(tokio::test)]
async fn cascade_pricing_endpoint_term_ledgers_and_higher_annual_cost() -> eyre::Result<()> {
    use irys_types::hardfork_config::Cascade;
    use irys_types::ledger_expiry::calculate_submit_ledger_expiry;
    use irys_types::storage_pricing::calculate_term_fee;
    use rust_decimal_macros::dec;

    let num_blocks_in_epoch = 4_u64;

    let config = IrysNodeTest::<()>::default_async()
        .cfg
        .with_consensus(|consensus| {
            consensus.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
            consensus.hardforks.cascade = Some(Cascade {
                activation_timestamp: UnixTimestamp::from_secs(0),
                one_year_epoch_length: 365,
                thirty_day_epoch_length: 30,
                annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
            });
            // Disable minimum term fee so calculated fees reflect actual epoch-length / cost-basis differences
            consensus.minimum_term_fee_usd =
                irys_types::storage_pricing::Amount::token(dec!(0)).unwrap();
        });

    let ctx = IrysNodeTest::new_genesis(config).start().await;
    let address = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    let consensus = &ctx.node_ctx.config.consensus;
    let chunk_size = consensus.chunk_size;

    // 1. OneYear & ThirtyDay term ledgers (perm_fee = 0, term_fee > 0, OneYear > ThirtyDay)
    let one_year_after = price_endpoint_request(&address, DataLedger::OneYear, chunk_size).await;
    assert_eq!(one_year_after.status(), reqwest::StatusCode::OK);
    let one_year_price = one_year_after.json::<PriceInfo>().await?;
    assert_eq!(one_year_price.perm_fee, U256::from(0));
    assert!(one_year_price.term_fee > U256::from(0));

    let thirty_day_after =
        price_endpoint_request(&address, DataLedger::ThirtyDay, chunk_size).await;
    assert_eq!(thirty_day_after.status(), reqwest::StatusCode::OK);
    let thirty_day_price = thirty_day_after.json::<PriceInfo>().await?;
    assert_eq!(thirty_day_price.perm_fee, U256::from(0));
    assert!(thirty_day_price.term_fee > U256::from(0));

    assert!(
        one_year_price.term_fee > thirty_day_price.term_fee,
        "OneYear term_fee should be higher than ThirtyDay term_fee"
    );

    // 2. Publish pricing at post-Cascade height (tip = 0 -> next_height = 1) uses Cascade annual_cost_per_gb
    let data_size_bytes = chunk_size * 100;
    let response_after =
        price_endpoint_request(&address, DataLedger::Publish, data_size_bytes).await;
    assert_eq!(response_after.status(), reqwest::StatusCode::OK);
    let price_after = response_after.json::<PriceInfo>().await?;

    let next_height = ctx.get_canonical_chain_height().await + 1;
    let replica_count = ctx
        .node_ctx
        .config
        .publish_replica_count_at(UnixTimestamp::from_secs(0));
    let epochs_for_storage = calculate_submit_ledger_expiry(
        next_height,
        consensus.epoch.num_blocks_in_epoch,
        consensus.epoch.submit_ledger_epoch_length,
    );
    let expected_term_fee = calculate_term_fee(
        data_size_bytes,
        epochs_for_storage,
        consensus,
        replica_count,
        consensus.genesis.genesis_price,
        UnixTimestamp::from_secs(0),
    )?;
    assert!(
        expected_term_fee > U256::from(0),
        "Fee at height 1 with Cascade active should be non-zero"
    );
    assert_eq!(
        price_after.term_fee, expected_term_fee,
        "API term_fee should match manual calculation at post-Cascade height"
    );
    assert!(
        price_after.perm_fee > U256::from(0),
        "Post-Cascade perm_fee ({}) should be non-zero",
        price_after.perm_fee,
    );

    ctx.stop().await;
    Ok(())
}
