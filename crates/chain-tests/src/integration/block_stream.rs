//! Integration tests for the node-internal block-stream contract (`/internal/blocks/*`).
//!
//! These drive a real node and exercise the producer through the shared `BlockStreamHandle`
//! (`observed`, `finalized`, `reorged`) and the canonical read endpoints over HTTP.

use crate::utils::{IrysNodeTest, TimeMode};
use alloy_core::primitives::ruint::aliases::U256;
use alloy_genesis::GenesisAccount;
use eyre::OptionExt as _;
use irys_actors::block_stream_service::BlockStreamHandle;
use irys_types::block_stream::{StreamEvent, StreamFrame};
use irys_types::irys::IrysSigner;
use irys_types::{DataLedger, H256, LedgerChunkOffset, NodeConfig, TxChunkOffset};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::Receiver;

const TEST_USER_BALANCE_IRYS: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);

/// Receives frames until `predicate` matches, or times out.
async fn next_frame_for(
    live: &mut Receiver<Arc<StreamFrame>>,
    predicate: impl Fn(&StreamFrame) -> bool,
) -> eyre::Result<Arc<StreamFrame>> {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(30), live.recv())
            .await?
            .ok_or_eyre("block-stream channel closed")?;
        if predicate(&frame) {
            return Ok(frame);
        }
    }
}

fn collect_replay(
    handle: &BlockStreamHandle,
    start: u64,
    end: u64,
) -> eyre::Result<Vec<StreamFrame>> {
    let mut cursor = start;
    let mut frames = Vec::new();
    while let Some((next, page)) = handle.replay_page(cursor, end)? {
        frames.extend(page);
        cursor = next;
    }
    Ok(frames)
}

/// Reads `count` frames from the real `/internal/blocks/stream?from_seq=` SSE endpoint over HTTP,
/// decoding each `data: {json}\n\n` event to JSON. The durable replay prefix is gapless and ordered,
/// so the first `count` frames are stable against any frame appended afterwards.
async fn read_sse_frames(
    address: &str,
    from_seq: u64,
    count: usize,
) -> eyre::Result<Vec<serde_json::Value>> {
    use futures::StreamExt as _;

    if count == 0 {
        return Ok(Vec::new());
    }
    let mut stream = reqwest::Client::new()
        .get(format!(
            "{address}/internal/blocks/stream?from_seq={from_seq}"
        ))
        .send()
        .await?
        .bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut frames = Vec::new();
    while frames.len() < count {
        let chunk = tokio::time::timeout(Duration::from_secs(30), stream.next())
            .await?
            .ok_or_eyre("SSE stream ended before all frames arrived")??;
        buf.extend_from_slice(&chunk);
        // Compact JSON carries no newlines, so each `data: {json}\n\n` event ends at the first `\n\n`.
        while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
            let raw: Vec<u8> = buf.drain(..end + 2).collect();
            let event = std::str::from_utf8(&raw)?
                .strip_prefix("data: ")
                .and_then(|s| s.strip_suffix("\n\n"))
                .ok_or_eyre("malformed SSE frame")?;
            frames.push(serde_json::from_str::<serde_json::Value>(event)?);
            if frames.len() == count {
                break;
            }
        }
    }
    Ok(frames)
}

/// Combined single-node test covering `/internal/chunks`, `observed` before `finalized` ordering,
/// `observed` with `data_roots` + replay/dedup, `/internal/blocks/{height}` & range queries,
/// `/internal/blocks/events` cursor regimes, and HTTP SSE parity over the same range.
#[test_log::test(tokio::test)]
async fn block_stream_single_node_lifecycle_and_endpoints() -> eyre::Result<()> {
    // pin Real: accelerated block production races the SSE consumer, so an
    // expected "finalized" frame over the polled range can be missed.
    let chunk_size = 32_u64;
    let mut node = IrysNodeTest::default_async().with_time_mode(TimeMode::Real);
    node.cfg.consensus.get_mut().chunk_size = chunk_size;
    node.cfg.consensus.get_mut().num_chunks_in_partition = 10;
    node.cfg.consensus.get_mut().num_chunks_in_recall_range = 2;
    node.cfg.consensus.get_mut().num_partitions_per_slot = irys_types::ReplicaCount::new(1);
    node.cfg.consensus.get_mut().entropy_packing_iterations = 1_000;
    // Finalise quickly: a block migrates once the tip is this many blocks ahead.
    node.cfg.consensus.get_mut().block_migration_depth = 2;
    node.cfg.storage.num_writes_before_sync = 1;
    let user = IrysSigner::random_signer(&node.cfg.consensus_config());
    node.cfg.consensus.extend_genesis_accounts(vec![(
        user.address(),
        GenesisAccount {
            balance: TEST_USER_BALANCE_IRYS,
            ..Default::default()
        },
    )]);
    let node = node.start().await;
    node.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;

    let address = format!(
        "http://127.0.0.1:{}",
        node.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();
    let handle = node.node_ctx.block_stream_handle.clone();
    // Subscribe before producing so live receives every frame from the start.
    let (_, _, mut live) = handle.subscribe(0)?;

    // === Phase A (`/internal/chunks`) — MUST run first so Submit offsets are [0, 3) ===
    {
        // 2 full chunks + 1 byte: the tail chunk must come back trimmed to the data, not padded to
        // chunk_size by the unpack.
        let data: Vec<u8> = (0..(2 * chunk_size + 1)).map(|i| i as u8).collect();
        let tx = node
            .post_data_tx(node.get_anchor().await?, data.clone(), &user)
            .await;
        node.wait_for_mempool(tx.header.id, 20).await?;
        node.upload_chunks(&tx).await?;
        let inclusion_block = node.mine_block().await?;
        // block_migration_depth = 2 → mine 2 more blocks so inclusion_block migrates.
        node.mine_blocks(2).await?;
        node.wait_for_block_in_index_height(inclusion_block.height, 20)
            .await?;
        // Sole data tx on the chain so far, Submit ledger: absolute offsets [0, 3).
        node.wait_for_chunk_in_storage(DataLedger::Submit, LedgerChunkOffset::from(2_u64), 30)
            .await?;

        #[derive(Debug, serde::Deserialize)]
        struct ChunkRead {
            ledger_id: u32,
            offset: u64,
            tx_offset: u32,
            data_root: irys_types::DataRoot,
            #[serde(with = "irys_types::string_u64")]
            data_size: u64,
            bytes: Vec<u8>,
            proof: Vec<u8>,
        }

        let submit_id = DataLedger::Submit.get_id();
        let chunks: Vec<ChunkRead> = client
            .get(format!(
                "{address}/internal/chunks?ledger={submit_id}&offset=0-2"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(chunks.len(), 3, "all three stored chunks are served");
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.ledger_id, submit_id);
            assert_eq!(chunk.offset, i as u64);
            assert_eq!(chunk.tx_offset, u32::try_from(i)?);
            assert_eq!(chunk.data_root, tx.header.data_root);
            assert_eq!(chunk.data_size, tx.header.data_size);
            let start = i * chunk_size as usize;
            let end = (start + chunk_size as usize).min(data.len());
            assert_eq!(
                chunk.bytes,
                &data[start..end],
                "unpacked bytes at offset {i} match the uploaded data"
            );
            assert_eq!(
                chunk.proof,
                tx.chunk_proof(TxChunkOffset::from(u32::try_from(i)?))?.0,
                "data_path at offset {i}"
            );
            irys_types::data_tree::verify_data_chunk(
                &node.node_ctx.config.data_tree_geometry(),
                tx.header
                    .data_commitment(&node.node_ctx.config.data_tree_geometry()),
                tx.header.data_size,
                TxChunkOffset::from(u32::try_from(i)?),
                &chunk.bytes,
                &chunk.proof,
            )?;
        }

        // Short read: unstored offsets omitted, not erred.
        let short: Vec<ChunkRead> = client
            .get(format!(
                "{address}/internal/chunks?ledger={submit_id}&offset=0-7"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(short.len(), 3, "unstored offsets are omitted, not erred");
        let empty: Vec<ChunkRead> = client
            .get(format!(
                "{address}/internal/chunks?ledger={submit_id}&offset=5-7"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert!(empty.is_empty(), "a fully unstored span is an empty page");

        // Malformed requests are 400s, distinguishable from absence.
        for bad in [
            format!("{address}/internal/chunks?ledger={submit_id}&offset=2-1"),
            format!("{address}/internal/chunks?ledger={submit_id}&offset=abc"),
            format!("{address}/internal/chunks?ledger={submit_id}&offset=0-64"),
            format!("{address}/internal/chunks?ledger=999&offset=0-2"),
            format!("{address}/internal/chunks?ledger={submit_id}"),
        ] {
            let status = client.get(&bad).send().await?.status();
            assert_eq!(status, 400, "GET {bad} must be a bad request");
        }
    }

    // === Phase B (`observed` precedes `finalized` for the same block) ===
    {
        let blk = node.mine_block().await?;
        node.wait_until_height(blk.height, 10).await?;

        let observed = next_frame_for(&mut live, |f| {
            f.kind() == "observed" && f.block_hash() == Some(blk.block_hash)
        })
        .await?;
        assert_eq!(observed.kind(), "observed");

        node.mine_blocks(3).await?;
        node.wait_until_block_index_height(blk.height, 30).await?;

        let finalized = next_frame_for(&mut live, |f| {
            f.kind() == "finalized" && f.block_hash() == Some(blk.block_hash)
        })
        .await?;
        assert_eq!(finalized.kind(), "finalized");
        assert_eq!(finalized.block_hash(), Some(blk.block_hash));

        assert!(
            observed.seq < finalized.seq,
            "Confirmed/observed must precede Finalized for the same block: observed.seq={}, finalized.seq={}",
            observed.seq,
            finalized.seq
        );
    }

    // === Phase C (`observed` emitted with `data_roots`, late replay & dedup) ===
    {
        node.post_publish_data_tx(&user, b"alpha".to_vec()).await?;
        node.mine_blocks(2).await?;

        let frame = next_frame_for(&mut live, |f| {
            f.kind() == "observed" && !f.data_roots().is_empty()
        })
        .await?;
        assert_eq!(frame.kind(), "observed");
        assert!(
            frame.block_hash().is_some(),
            "observed frame carries a block_hash"
        );
        let seq_with_data = frame.seq;

        let (start, end, _live_late) = handle.subscribe(0)?;
        let replay_late = collect_replay(&handle, start, end)?;
        assert!(
            replay_late.iter().any(|f| f.seq == seq_with_data),
            "replay must include the earlier frame at its original seq"
        );
        let seqs: Vec<u64> = replay_late.iter().map(|f| f.seq).collect();
        assert!(
            seqs.windows(2).all(|w| w[1] == w[0] + 1),
            "replayed seqs are contiguous and monotonic: {seqs:?}"
        );
        let mut observed_hashes: Vec<_> = replay_late
            .iter()
            .filter(|f| f.kind() == "observed")
            .filter_map(StreamFrame::block_hash)
            .collect();
        let total = observed_hashes.len();
        observed_hashes.sort();
        observed_hashes.dedup();
        assert_eq!(
            total,
            observed_hashes.len(),
            "observed emitted once per block"
        );
    }

    // === Phase D (`/internal/blocks/{height}` and `/internal/blocks` range) ===
    {
        node.post_publish_data_tx(&user, b"gamma".to_vec()).await?;
        let blk2 = node.mine_block().await?;
        node.wait_until_height(blk2.height, 10).await?;
        let migration_depth = node.node_ctx.config.consensus.block_migration_depth as u64;
        let finalized_height = blk2.height.saturating_sub(migration_depth);
        node.wait_until_block_index_height(finalized_height, 15)
            .await?;
        let finalized_hash = node.get_block_by_height(finalized_height).await?.block_hash;

        // Wait until both `observed(blk2)` and `finalized(blk2.height - migration_depth)`
        // have landed in the stream log so neither in-flight frame can race Phase E's
        // caught-up empty-page check.
        let mut saw_observed = false;
        let mut saw_finalized = false;
        while !saw_observed || !saw_finalized {
            let f = next_frame_for(&mut live, |f| {
                (!saw_observed && f.kind() == "observed" && f.block_hash() == Some(blk2.block_hash))
                    || (!saw_finalized
                        && f.kind() == "finalized"
                        && f.block_hash() == Some(finalized_hash))
            })
            .await?;
            if f.kind() == "observed" && f.block_hash() == Some(blk2.block_hash) {
                saw_observed = true;
            }
            if f.kind() == "finalized" && f.block_hash() == Some(finalized_hash) {
                saw_finalized = true;
            }
        }

        let resp = client
            .get(format!("{address}/internal/blocks/{}", blk2.height))
            .send()
            .await?;
        assert_eq!(resp.status(), 200);
        let event: serde_json::Value = resp.json().await?;
        assert_eq!(event["header"]["height"].as_u64(), Some(blk2.height));
        let expected_txs: usize = blk2.data_ledgers.iter().map(|l| l.tx_ids.0.len()).sum();
        assert_eq!(
            event["txs"].as_array().expect("txs array").len(),
            expected_txs
        );

        let resp = client
            .get(format!(
                "{address}/internal/blocks?from_height=0&to_height={}",
                blk2.height
            ))
            .send()
            .await?;
        assert_eq!(resp.status(), 200);
        let events: serde_json::Value = resp.json().await?;
        let heights: Vec<u64> = events
            .as_array()
            .expect("events array")
            .iter()
            .map(|e| e["header"]["height"].as_u64().expect("height"))
            .collect();
        assert!(!heights.is_empty());
        assert!(
            heights.windows(2).all(|w| w[0] < w[1]),
            "range is ascending: {heights:?}"
        );

        assert_eq!(
            client
                .get(format!("{address}/internal/blocks/99999"))
                .send()
                .await?
                .status(),
            404
        );
        assert_eq!(
            client
                .get(format!(
                    "{address}/internal/blocks?from_height=0&to_height=5000"
                ))
                .send()
                .await?
                .status(),
            400
        );
        assert_eq!(
            client
                .get(format!(
                    "{address}/internal/blocks?from_height=3&to_height=1"
                ))
                .send()
                .await?
                .status(),
            400
        );
    }

    // === Phase E (`/internal/blocks/events` cursor regimes & SSE parity) ===
    {
        let mut from = 0_u64;
        let mut seqs = Vec::new();
        loop {
            let page: serde_json::Value = client
                .get(format!(
                    "{address}/internal/blocks/events?from_seq={from}&limit=2"
                ))
                .send()
                .await?
                .json()
                .await?;
            for f in page["frames"].as_array().expect("frames array") {
                seqs.push(f["seq"].as_u64().expect("seq"));
            }
            from = page["next_seq"].as_u64().expect("next_seq");
            if !page["has_more"].as_bool().expect("has_more") {
                break;
            }
        }
        let logical_len = from;
        assert_eq!(seqs.first(), Some(&0), "log starts at seq 0");
        assert!(
            seqs.windows(2).all(|w| w[1] == w[0] + 1),
            "contiguous, each seq visited once: {seqs:?}"
        );
        assert!(logical_len >= 1);

        // Caught-up (from_seq == logical_len): a normal empty page, not a clamp.
        let resp = client
            .get(format!(
                "{address}/internal/blocks/events?from_seq={logical_len}"
            ))
            .send()
            .await?;
        assert_eq!(resp.status(), 200);
        let page: serde_json::Value = resp.json().await?;
        assert!(page["frames"].as_array().unwrap().is_empty());
        assert_eq!(page["next_seq"].as_u64(), Some(logical_len));
        assert_eq!(page["has_more"].as_bool(), Some(false));
        assert_eq!(page["truncated"].as_bool(), Some(false));

        // Beyond tip (from_seq > logical_len): clamp to floor 0, truncated false, not empty.
        let page: serde_json::Value = client
            .get(format!(
                "{address}/internal/blocks/events?from_seq={}",
                logical_len + 5
            ))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            page["frames"].as_array().unwrap().first().unwrap()["seq"].as_u64(),
            Some(0)
        );
        assert_eq!(page["truncated"].as_bool(), Some(false));

        // Over-size limit is clamped, not rejected; malformed query → 400.
        assert_eq!(
            client
                .get(format!(
                    "{address}/internal/blocks/events?from_seq=0&limit=100000"
                ))
                .send()
                .await?
                .status(),
            200
        );
        assert_eq!(
            client
                .get(format!("{address}/internal/blocks/events?from_seq=abc"))
                .send()
                .await?
                .status(),
            400
        );

        // `events` is the literal route, not captured as `{height}`: valid page shape proves it.
        let page: serde_json::Value = client
            .get(format!(
                "{address}/internal/blocks/events?from_seq=0&limit=1"
            ))
            .send()
            .await?
            .json()
            .await?;
        assert!(
            page["frames"].is_array()
                && page["next_seq"].is_u64()
                && page["lowest_retained_seq"].is_u64()
        );

        // Poll vs SSE byte-identical parity across observed + finalized frames.
        let mut poll_frames: Vec<serde_json::Value> = Vec::new();
        let mut from = 0_u64;
        loop {
            let page: serde_json::Value = client
                .get(format!(
                    "{address}/internal/blocks/events?from_seq={from}&limit=3"
                ))
                .send()
                .await?
                .json()
                .await?;
            for f in page["frames"].as_array().expect("frames array") {
                poll_frames.push(f.clone());
            }
            from = page["next_seq"].as_u64().expect("next_seq");
            if !page["has_more"].as_bool().expect("has_more") {
                break;
            }
        }

        let sse_frames = read_sse_frames(&address, 0, poll_frames.len()).await?;
        for (i, poll) in poll_frames.iter().enumerate() {
            assert_eq!(
                *poll, sse_frames[i],
                "poll frame {i} must be byte-identical to the SSE frame"
            );
        }
        assert!(
            poll_frames
                .iter()
                .any(|f| f["kind"].as_str() == Some("observed")),
            "expected an observed frame"
        );
        assert!(
            poll_frames
                .iter()
                .any(|f| f["kind"].as_str() == Some("finalized")),
            "expected a finalized frame"
        );
    }

    node.stop().await;
    Ok(())
}

/// Combined two-node reorg test: verifies `/internal/blocks` canonical range consistency after
/// a fork switch (single parent-linked winning fork, never orphaned), AND verifies a single
/// batched `reorged` frame matching `ReorgEvent`, contiguous seqs, and no duplicate `observed`
/// frames for winning-fork blocks.
#[test_log::test(tokio::test)]
async fn reorged_emitted_and_canonical_range_consistent_after_fork_switch() -> eyre::Result<()> {
    let seconds_to_wait = 20_usize;
    // Epoch size 10 (matching the other isolated-fork reorg tests) avoids epoch-boundary races
    // while the two nodes mine competing forks in isolation.
    let mut genesis_config = NodeConfig::testing_with_epochs(10);
    genesis_config.consensus.get_mut().chunk_size = 32;

    let peer_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&peer_signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config)
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    let peer_config = genesis_node.testing_peer_with_signer(&peer_signer);
    let peer_node = genesis_node
        .testing_peer_with_assignments_and_name(peer_config, "PEER")
        .await?;

    // Subscribe to the genesis node's stream before the fork; setup frames are already durable, so
    // only post-subscribe frames arrive live.
    let handle = genesis_node.node_ctx.block_stream_handle.clone();
    let (_, _, mut live) = handle.subscribe(0)?;

    // Isolate both nodes so each builds an independent fork from the same base.
    genesis_node.gossip_disable();
    peer_node.gossip_disable();
    let base_height = genesis_node.get_canonical_chain_height().await;

    // Genesis mines the soon-to-be-orphaned block; capture it before the reorg replaces it.
    genesis_node.mine_blocks_without_gossip(1).await?;
    genesis_node
        .wait_until_height(base_height + 1, seconds_to_wait)
        .await?;
    let orphan_block = genesis_node.get_block_by_height(base_height + 1).await?;

    peer_node.mine_blocks_without_gossip(3).await?;
    peer_node
        .wait_until_height(base_height + 3, seconds_to_wait)
        .await?;
    let peer_block_1 = Arc::new(peer_node.get_block_by_height(base_height + 1).await?);
    let peer_block_2 = Arc::new(peer_node.get_block_by_height(base_height + 2).await?);
    let peer_block_3 = Arc::new(peer_node.get_block_by_height(base_height + 3).await?);
    assert_ne!(
        orphan_block.block_hash, peer_block_1.block_hash,
        "the orphan and the winning fork must genuinely diverge at the fork height"
    );

    // Arm reorg detection, then re-enable gossip and feed genesis the winning chain in order.
    let reorg_future = genesis_node.wait_for_reorg(seconds_to_wait);
    genesis_node.gossip_enable();
    peer_node.gossip_enable();
    for block in [&peer_block_1, &peer_block_2, &peer_block_3] {
        peer_node.gossip_block_to_peers(block)?;
        genesis_node
            .wait_for_block(&block.block_hash, seconds_to_wait)
            .await?;
    }
    let reorg_event = reorg_future.await?;
    genesis_node
        .wait_until_height(base_height + 3, seconds_to_wait)
        .await?;

    // 1. Canonical range spanning the fork point is one parent-linked winning fork.
    let address = format!(
        "http://127.0.0.1:{}",
        genesis_node.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();
    let to_height = base_height + 3;
    let resp = client
        .get(format!(
            "{address}/internal/blocks?from_height={base_height}&to_height={to_height}"
        ))
        .send()
        .await?;
    assert_eq!(resp.status(), 200, "a settled canonical range resolves");
    let events: serde_json::Value = resp.json().await?;
    let events = events.as_array().expect("events array");

    let heights: Vec<u64> = events
        .iter()
        .map(|e| e["header"]["height"].as_u64().expect("height"))
        .collect();
    assert_eq!(
        heights,
        (base_height..=to_height).collect::<Vec<_>>(),
        "range is the full contiguous height span: {heights:?}"
    );
    for pair in events.windows(2) {
        assert_eq!(
            pair[1]["header"]["previous_block_hash"], pair[0]["header"]["block_hash"],
            "block at height {} must link to its predecessor",
            pair[1]["header"]["height"]
        );
    }
    for (height, winner) in [
        (base_height + 1, &peer_block_1),
        (base_height + 2, &peer_block_2),
        (base_height + 3, &peer_block_3),
    ] {
        let block = events
            .iter()
            .find(|e| e["header"]["height"].as_u64() == Some(height))
            .expect("block at forked height present");
        assert_eq!(
            block["header"]["block_hash"],
            serde_json::to_value(winner.block_hash)?,
            "height {height} must reflect the winning fork",
        );
    }
    let at_fork = events
        .iter()
        .find(|e| e["header"]["height"].as_u64() == Some(base_height + 1))
        .expect("block at fork height present");
    assert_ne!(
        at_fork["header"]["block_hash"],
        serde_json::to_value(orphan_block.block_hash)?,
        "the forked height must never resolve to the orphaned block",
    );

    // 2. Durable `reorged` frame mirrors ReorgEvent and winning-fork blocks are not re-emitted as observed.
    let _ = next_frame_for(&mut live, |f| f.kind() == "reorged").await?;

    let flush = genesis_node.mine_block().await?;
    let _ = next_frame_for(&mut live, |f| {
        f.kind() == "observed" && f.block_hash() == Some(flush.block_hash)
    })
    .await?;

    let (start, end, _live_snapshot) = handle.subscribe(0)?;
    let log = collect_replay(&handle, start, end)?;

    let reorged: Vec<&StreamFrame> = log.iter().filter(|f| f.kind() == "reorged").collect();
    assert_eq!(
        reorged.len(),
        1,
        "exactly one reorged frame for one fork switch"
    );

    let StreamEvent::Reorged {
        fork_parent,
        orphaned,
        new_fork,
    } = &reorged[0].event
    else {
        unreachable!("filtered to reorged frames");
    };

    assert_eq!(fork_parent.height, reorg_event.fork_parent.height);
    assert_eq!(fork_parent.block_hash, reorg_event.fork_parent.block_hash);
    let orphaned_hashes: Vec<H256> = orphaned.iter().map(|b| b.header.block_hash).collect();
    let old_fork_hashes: Vec<H256> = reorg_event
        .old_fork
        .iter()
        .map(|b| b.header().block_hash)
        .collect();
    assert_eq!(
        orphaned_hashes, old_fork_hashes,
        "orphaned == old fork, ascending"
    );
    let new_fork_hashes: Vec<H256> = new_fork.iter().map(|b| b.header.block_hash).collect();
    let new_fork_event_hashes: Vec<H256> = reorg_event
        .new_fork
        .iter()
        .map(|b| b.header().block_hash)
        .collect();
    assert_eq!(
        new_fork_hashes, new_fork_event_hashes,
        "new_fork == winning fork, ascending"
    );

    let seqs: Vec<u64> = log.iter().map(|f| f.seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[1] == w[0] + 1),
        "seqs contiguous across the reorg: {seqs:?}"
    );

    let winning: HashSet<H256> = new_fork_hashes.into_iter().collect();
    let duplicate = log
        .iter()
        .filter(|f| f.kind() == "observed")
        .filter_map(StreamFrame::block_hash)
        .find(|h| winning.contains(h));
    assert!(
        duplicate.is_none(),
        "winning-fork block must not be re-emitted as observed: {duplicate:?}"
    );

    tokio::join!(genesis_node.stop(), peer_node.stop());
    Ok(())
}

/// The `/internal/chunks` contract the gateway's verification pipeline relies on: unpacked bytes
/// plus the `data_path` proof per stored chunk of an inclusive absolute-offset span, short reads
/// (not errors) for offsets the node does not hold, and 400s for malformed requests.
#[test_log::test(tokio::test)]
async fn internal_chunks_serves_unpacked_proven_range_with_short_reads() -> eyre::Result<()> {
    let chunk_size = 32_u64;
    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = 10;
        c.num_chunks_in_recall_range = 2;
        c.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
        c.entropy_packing_iterations = 1_000;
        c.block_migration_depth = 1;
    });
    config.storage.num_writes_before_sync = 1;
    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer]);

    let node = IrysNodeTest::new_genesis(config).start().await;
    node.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;

    // 2 full chunks + 1 byte: the tail chunk must come back trimmed to the data, not padded to
    // chunk_size by the unpack.
    let data: Vec<u8> = (0..(2 * chunk_size + 1)).map(|i| i as u8).collect();
    let tx = node
        .post_data_tx(node.get_anchor().await?, data.clone(), &signer)
        .await;
    node.wait_for_mempool(tx.header.id, 20).await?;
    node.upload_chunks(&tx).await?;
    let inclusion_block = node.mine_block().await?;
    node.mine_block().await?;
    node.wait_for_block_in_index_height(inclusion_block.height, 20)
        .await?;
    // Sole data tx on the chain, Submit ledger: absolute offsets [0, 3). Wait for the last chunk
    // to land in a storage module so the range read below is deterministic.
    node.wait_for_chunk_in_storage(DataLedger::Submit, LedgerChunkOffset::from(2_u64), 30)
        .await?;

    let address = format!(
        "http://127.0.0.1:{}",
        node.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();

    // Mirrors the gateway's decode: bytes/proof as plain u8 arrays. A base64-string regression
    // fails deserialization here, exactly as it would on the gateway.
    #[derive(Debug, serde::Deserialize)]
    struct ChunkRead {
        ledger_id: u32,
        offset: u64,
        tx_offset: u32,
        data_root: irys_types::DataRoot,
        #[serde(with = "irys_types::string_u64")]
        data_size: u64,
        bytes: Vec<u8>,
        proof: Vec<u8>,
    }

    let submit_id = DataLedger::Submit.get_id();
    let chunks: Vec<ChunkRead> = client
        .get(format!(
            "{address}/internal/chunks?ledger={submit_id}&offset=0-2"
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(chunks.len(), 3, "all three stored chunks are served");
    for (i, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk.ledger_id, submit_id);
        assert_eq!(chunk.offset, i as u64);
        assert_eq!(chunk.tx_offset, u32::try_from(i).unwrap());
        assert_eq!(chunk.data_root, tx.header.data_root);
        assert_eq!(chunk.data_size, tx.header.data_size);
        let start = i * chunk_size as usize;
        let end = (start + chunk_size as usize).min(data.len());
        assert_eq!(
            chunk.bytes,
            &data[start..end],
            "unpacked bytes at offset {i} match the uploaded data"
        );
        // The served proof is the stored data_path, byte-identical to the one the signer built,
        // and it validates against the tx's committed data_root at this chunk's byte position.
        assert_eq!(
            chunk.proof,
            tx.chunk_proof(TxChunkOffset::from(u32::try_from(i).unwrap()))
                .unwrap()
                .0,
            "data_path at offset {i}"
        );
        irys_types::data_tree::verify_data_chunk(
            &node.node_ctx.config.data_tree_geometry(),
            tx.header
                .data_commitment(&node.node_ctx.config.data_tree_geometry()),
            tx.header.data_size,
            TxChunkOffset::from(u32::try_from(i).unwrap()),
            &chunk.bytes,
            &chunk.proof,
        )?;
    }

    // Short read: a span reaching past the stored data returns only the stored chunks (the
    // gateway reads the shortfall as "this node lacks the rest" and fails over — never a 4xx).
    let short: Vec<ChunkRead> = client
        .get(format!(
            "{address}/internal/chunks?ledger={submit_id}&offset=0-7"
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(short.len(), 3, "unstored offsets are omitted, not erred");
    let empty: Vec<ChunkRead> = client
        .get(format!(
            "{address}/internal/chunks?ledger={submit_id}&offset=5-7"
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(empty.is_empty(), "a fully unstored span is an empty page");

    // Malformed requests are 400s, distinguishable from absence.
    for bad in [
        format!("{address}/internal/chunks?ledger={submit_id}&offset=2-1"),
        format!("{address}/internal/chunks?ledger={submit_id}&offset=abc"),
        format!("{address}/internal/chunks?ledger={submit_id}&offset=0-64"),
        format!("{address}/internal/chunks?ledger=999&offset=0-2"),
        format!("{address}/internal/chunks?ledger={submit_id}"),
    ] {
        let status = client.get(&bad).send().await?.status();
        assert_eq!(status, 400, "GET {bad} must be a bad request");
    }

    node.stop().await;
    Ok(())
}
