//! Integration tests for `GET /v1/mempool/txs`.

use crate::utils::IrysNodeTest;
use irys_api_server::routes::mempool::{MempoolTxItem, MempoolTxsPage};
use irys_types::{H256, IrysTransactionResponse, NodeConfig, irys::IrysSigner};
use reqwest::StatusCode;
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::time::sleep;

async fn fetch_mempool_txs(
    client: &reqwest::Client,
    base: &str,
    limit: Option<usize>,
    cursor: Option<&str>,
) -> eyre::Result<(StatusCode, MempoolTxsPage)> {
    let mut params = Vec::new();
    if let Some(n) = limit {
        params.push(format!("limit={n}"));
    }
    if let Some(c) = cursor {
        // Cursor is base58-safe; no extra encoding required.
        params.push(format!("cursor={c}"));
    }
    let url = if params.is_empty() {
        format!("{base}/v1/mempool/txs")
    } else {
        format!("{base}/v1/mempool/txs?{}", params.join("&"))
    };
    let response = client.get(&url).send().await?;
    let status = response.status();
    let body = response.json::<MempoolTxsPage>().await?;
    Ok((status, body))
}

/// Drain all pages via `next_cursor`; assert no dups and stable ascending ids.
async fn collect_all_pages(
    client: &reqwest::Client,
    base: &str,
    limit: usize,
) -> eyre::Result<(Vec<H256>, Vec<H256>)> {
    let mut data_ids = Vec::new();
    let mut commit_ids = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..64 {
        let (st, page) = fetch_mempool_txs(client, base, Some(limit), cursor.as_deref()).await?;
        assert_eq!(st, StatusCode::OK);
        assert!(page.items.len() <= limit);
        for item in &page.items {
            match item {
                MempoolTxItem::Data { id, .. } => data_ids.push(*id),
                MempoolTxItem::Commitment { id, .. } => commit_ids.push(*id),
            }
        }

        if page.next_cursor.is_none() {
            break;
        }
        let next = page.next_cursor.expect("next page cursor");
        cursor = Some(next);
    }

    let mut data_sorted = data_ids.clone();
    data_sorted.sort();
    data_sorted.dedup();
    assert_eq!(
        data_ids, data_sorted,
        "data pages must be ascending, no dups"
    );

    let mut commit_sorted = commit_ids.clone();
    commit_sorted.sort();
    commit_sorted.dedup();
    assert_eq!(
        commit_ids, commit_sorted,
        "commitment pages must be ascending, no dups"
    );

    Ok((data_ids, commit_ids))
}

#[test_log::test(tokio::test)]
async fn test_mempool_txs_lifecycle_and_mixed_paging() -> eyre::Result<()> {
    let mut config = NodeConfig::testing();
    let data_signer = IrysSigner::random_signer(&config.consensus_config());
    let stake_signers: Vec<_> = (0..3)
        .map(|_| IrysSigner::random_signer(&config.consensus_config()))
        .collect();
    let mut all_signers = vec![&data_signer];
    all_signers.extend(stake_signers.iter());
    config.fund_genesis_accounts(all_signers);
    // Fast confirmation so included_height lands quickly after mine.
    config.consensus.get_mut().block_migration_depth = 1;

    let node = IrysNodeTest::new_genesis(config).start().await;
    node.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;

    let base = format!(
        "http://127.0.0.1:{}",
        node.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();

    // 1. Empty mempool → 200 + an empty page (not 404).
    let (status, empty) = fetch_mempool_txs(&client, &base, None, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(empty.items.is_empty());
    assert!(empty.next_cursor.is_none());

    // Status endpoint still works and is independent of the list.
    let status_resp = client
        .get(format!("{base}/v1/mempool/status"))
        .send()
        .await?;
    assert_eq!(status_resp.status(), StatusCode::OK);

    // 2. Submit a data tx → id appears; counts and entry metadata match.
    let data = vec![1_u8; 64];
    let data_size = data.len() as u64;
    let anchor = node.get_anchor().await?;
    let tx = node.post_data_tx(anchor, data, &data_signer).await;
    let tx_id = tx.header.id;
    node.wait_for_mempool(tx_id, 10).await?;

    let (status, pending) = fetch_mempool_txs(&client, &base, None, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        pending
            .items
            .iter()
            .any(|item| matches!(item, MempoolTxItem::Data { id, .. } if *id == tx_id)),
        "posted data tx should appear in mempool list: {pending:?}"
    );
    let entry = pending
        .items
        .iter()
        .find(|item| matches!(item, MempoolTxItem::Data { id, .. } if *id == tx_id))
        .expect("entry");
    match entry {
        MempoolTxItem::Data {
            byte_size,
            chunks,
            data_root,
            ..
        } => {
            assert_eq!(*byte_size, data_size);
            assert!(*chunks >= 1);
            assert_eq!(*data_root, tx.header.data_root.0);
        }
        MempoolTxItem::Commitment { .. } => unreachable!(),
    }

    // 3. Interleave data & stake txs + extra data txs; verify full set & limit=1 dual-cursor paging.
    let mut expected_data = BTreeSet::from([tx_id]);
    let mut expected_commit = BTreeSet::new();
    for i in 0..3_u8 {
        let anchor = node.get_anchor().await?;
        let dtx = node
            .post_data_tx(anchor, vec![50 + i; 32 + i as usize], &data_signer)
            .await;
        node.wait_for_mempool(dtx.header.id, 10).await?;
        expected_data.insert(dtx.header.id);

        let stake = node
            .post_stake_commitment_with_signer(&stake_signers[i as usize])
            .await?;
        node.wait_for_mempool_commitment_txs(vec![stake.id()], 10)
            .await?;
        expected_commit.insert(stake.id());
    }
    // Extra data so data list is longer than commitment (lists exhaust at different rates).
    for i in 0..3_u8 {
        let anchor = node.get_anchor().await?;
        let dtx = node
            .post_data_tx(anchor, vec![200 + i; 48 + i as usize], &data_signer)
            .await;
        node.wait_for_mempool(dtx.header.id, 10).await?;
        expected_data.insert(dtx.header.id);
    }

    let (_, full) = fetch_mempool_txs(&client, &base, Some(500), None).await?;
    let full_data: BTreeSet<_> = full
        .items
        .iter()
        .filter_map(|item| match item {
            MempoolTxItem::Data { id, .. } => Some(*id),
            MempoolTxItem::Commitment { .. } => None,
        })
        .collect();
    let full_commit: BTreeSet<_> = full
        .items
        .iter()
        .filter_map(|item| match item {
            MempoolTxItem::Commitment { id, .. } => Some(*id),
            MempoolTxItem::Data { .. } => None,
        })
        .collect();
    assert_eq!(full_data, expected_data);
    assert_eq!(full_commit, expected_commit);
    assert!(full_data.len() >= 7);
    assert_eq!(full_commit.len(), 3);

    // limit=1 forces many pages; dual cursor must still cover both lists fully.
    let (paged_data, paged_commit) = collect_all_pages(&client, &base, 1).await?;
    assert_eq!(
        paged_data.into_iter().collect::<BTreeSet<_>>(),
        full_data,
        "mixed paging must not omit/dup data txs"
    );
    assert_eq!(
        paged_commit.into_iter().collect::<BTreeSet<_>>(),
        full_commit,
        "mixed paging must not omit/dup commitment txs"
    );

    // 4. Invalid cursor → 400; GET /v1/txs/{tx_id} succeeds for a listed pending id.
    let bad = client
        .get(format!("{base}/v1/mempool/txs?cursor=not-a-valid-cursor"))
        .send()
        .await?;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let tx_resp = client.get(format!("{base}/v1/txs/{tx_id}")).send().await?;
    assert_eq!(tx_resp.status(), StatusCode::OK);
    let fetched: IrysTransactionResponse = tx_resp.json().await?;
    match fetched {
        IrysTransactionResponse::Storage(header) => {
            assert_eq!(header.id, tx_id);
        }
        IrysTransactionResponse::Commitment(_) => {
            panic!("expected storage tx for listed data id");
        }
    }

    // 5. After inclusion → id leaves the list on subsequent poll.
    node.mine_block().await?;
    node.wait_for_tx_included(&tx_id, 15).await?;

    let mut left = false;
    for _ in 0..50 {
        let (_, after) = fetch_mempool_txs(&client, &base, None, None).await?;
        if !after
            .items
            .iter()
            .any(|item| matches!(item, MempoolTxItem::Data { id, .. } if *id == tx_id))
        {
            left = true;
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(
        left,
        "included data tx should leave the pending list after confirmation"
    );

    for _ in 0..3 {
        let (status, _) = fetch_mempool_txs(&client, &base, Some(100), None).await?;
        assert_eq!(status, StatusCode::OK);
    }

    let status_json: serde_json::Value = client
        .get(format!("{base}/v1/mempool/status"))
        .send()
        .await?
        .json()
        .await?;
    assert!(status_json.get("dataTxCount").is_some());
    assert!(status_json.get("commitmentTxCount").is_some());
    assert!(status_json.get("pendingChunksCount").is_some());

    node.stop().await;
    Ok(())
}
