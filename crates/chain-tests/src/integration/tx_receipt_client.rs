//! The receipt client checks an untrusted node against one trusted node.

use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{
    ApiClientExt as _, HttpTrustedChain, IrysApiClient, ReceiptClientError, TrustedChain as _,
    VerifiedReceipt,
};
use irys_chain::IrysNodeCtx;
use irys_data_tree::{NotedError, NotedVerifyError};
use irys_macros_diag_slow::diag_slow;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, DataTransactionHeader, H256, IrysBlockHeader, NodeConfig, TxReceipt,
    TxReceiptError, TxReceiptStatus, irys::IrysSigner,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const WAIT_SECONDS: usize = 30;

fn receipt_config() -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.num_chunks_in_partition = 8;
            consensus.num_chunks_in_recall_range = 2;
            consensus.block_migration_depth = 1;
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
            consensus.hardforks.cascade = None;
            consensus.match_fission_geometry();
        })
        .with_genesis_peer_discovery_timeout(1000)
}

fn ledger_total(header: &IrysBlockHeader, ledger: DataLedger) -> eyre::Result<u64> {
    header
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == ledger.get_id())
        .map(|entry| entry.total_chunks)
        .ok_or_else(|| eyre::eyre!("block {} has no {ledger:?} ledger", header.block_hash()))
}

/// Chunk width used by the transaction path: data size divided by the chunk size, rounding up.
fn chunk_span(data_size: u64, chunk_size: u64) -> eyre::Result<u64> {
    if chunk_size == 0 || data_size == 0 {
        eyre::bail!("chunk span needs a positive data size and chunk size");
    }
    Ok(data_size.div_ceil(chunk_size))
}

struct Offset {
    block_hash: H256,
    height: u64,
    tx_id: H256,
    data_root: irys_types::DataRoot,
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
    parent_total: u64,
    range: std::ops::Range<u64>,
    absolute: u64,
}

/// Absolute offset from the parent ledger total and the sizes of earlier transactions.
///
/// The parent header is still in the block tree here. Finality removes it, so the
/// test keeps this value and reuses it after the block is final.
fn expected_offset(
    node: &IrysNodeTest<IrysNodeCtx>,
    header: &IrysBlockHeader,
    tx: &DataTransactionHeader,
    sizes: &HashMap<H256, u64>,
    chunk_size: u64,
) -> eyre::Result<Offset> {
    let parent_total = if header.height == 0 {
        0
    } else {
        let parent = node.get_block_by_hash(&header.previous_block_hash)?;
        ledger_total(&parent, DataLedger::Submit)?
    };
    let ids = header
        .get_data_ledger_tx_ids_ordered(DataLedger::Submit)
        .ok_or_else(|| eyre::eyre!("inclusion block has no Submit ledger"))?;
    let mut start = 0_u64;
    let mut target_width = None;
    for id in ids {
        let data_size = sizes.get(id).copied().ok_or_else(|| {
            eyre::eyre!("Submit ledger contains {id}, which this test did not post")
        })?;
        let width = chunk_span(data_size, chunk_size)?;
        if *id == tx.id {
            target_width = Some(width);
            break;
        }
        start = start
            .checked_add(width)
            .ok_or_else(|| eyre::eyre!("block-relative chunk offset overflow"))?;
    }
    let width = target_width
        .ok_or_else(|| eyre::eyre!("transaction {} is not in the Submit ledger", tx.id))?;
    let end = start
        .checked_add(width)
        .ok_or_else(|| eyre::eyre!("block-relative chunk range overflow"))?;
    let absolute = parent_total
        .checked_add(start)
        .ok_or_else(|| eyre::eyre!("absolute chunk offset overflow"))?;
    let mut summed = parent_total;
    for id in ids {
        summed = summed
            .checked_add(chunk_span(sizes[id], chunk_size)?)
            .ok_or_else(|| eyre::eyre!("ledger total overflow"))?;
    }
    let block_total = ledger_total(header, DataLedger::Submit)?;
    eyre::ensure!(
        summed == block_total,
        "chunk widths sum to {summed}, ledger total is {block_total}"
    );
    Ok(Offset {
        block_hash: header.block_hash(),
        height: header.height,
        tx_id: tx.id,
        data_root: tx.data_root,
        data_size: tx.data_size,
        prefix_size: tx.prefix_size,
        metadata_format: tx.metadata_format,
        parent_total,
        range: start..end,
        absolute,
    })
}

fn assert_indexed_verifier(paths: &[String], height: u64) {
    let index_at = paths
        .iter()
        .position(|path| path.contains("block-index"))
        .unwrap_or_else(|| panic!("no block index request: {paths:?}"));
    let parent = height - 1;
    let index = &paths[index_at];
    assert!(
        index.contains(&format!("height={parent}&limit=2")),
        "the index page must be the migrated block and its parent: {index}"
    );
    let next = paths.get(index_at + 1).map(String::as_str).unwrap_or("");
    assert!(
        next.contains("/network/config"),
        "the indexed anchor does not read another header after the index page; next was {next}; paths {paths:?}"
    );
}

fn assert_offset(got: &VerifiedReceipt, expected: &Offset, status: TxReceiptStatus) {
    assert_eq!(got.block_hash(), expected.block_hash);
    assert_eq!(got.ledger_id(), DataLedger::Submit.get_id());
    assert_eq!(got.tx_id(), expected.tx_id);
    assert_eq!(got.data_root(), expected.data_root);
    assert_eq!(got.data_size(), expected.data_size);
    assert_eq!(got.prefix_size(), expected.prefix_size);
    assert_eq!(got.metadata_format(), expected.metadata_format);
    assert_eq!(got.block_chunk_range(), expected.range);
    assert_eq!(got.ledger_chunk_offset(), expected.absolute);
    assert_eq!(got.status(), status);
}

fn verify_error(error: ReceiptClientError) -> TxReceiptError {
    match error {
        ReceiptClientError::Verify(error) => error,
        other => panic!("expected a verify error, got {other}"),
    }
}

/// One rewrite of the receipt JSON the untrusted node returned.
enum ReceiptRewrite {
    Replace(TxReceipt),
    OtherLedger,
    FlipSiblingByte,
    FlipDataRoot,
    IncrementBlockTotal,
    TruncatePath,
    ExtendPath,
    BlockHash(H256),
    StatusFinal,
}

fn apply_rewrite(body: &[u8], rewrite: ReceiptRewrite) -> eyre::Result<Vec<u8>> {
    let receipt = match rewrite {
        ReceiptRewrite::Replace(replacement) => replacement,
        rewrite => {
            let mut receipt: TxReceipt = serde_json::from_slice(body)?;
            match rewrite {
                ReceiptRewrite::Replace(_) => {
                    eyre::bail!("replace is handled above");
                }
                ReceiptRewrite::OtherLedger => receipt.ledger_id = DataLedger::Publish.get_id(),
                ReceiptRewrite::FlipSiblingByte => {
                    eyre::ensure!(receipt.tx_path.0.len() > 40, "path has no sibling byte");
                    receipt.tx_path.0[40] ^= 0xff;
                }
                ReceiptRewrite::FlipDataRoot => receipt.data_root.0.0[0] ^= 0xff,
                ReceiptRewrite::IncrementBlockTotal => {
                    eyre::ensure!(receipt.tx_path.0.len() >= 40, "path has no leaf end");
                    let total = u64::from_be_bytes(receipt.tx_path.0[32..40].try_into().unwrap());
                    let next = total
                        .checked_add(1)
                        .ok_or_else(|| eyre::eyre!("block total overflow"))?;
                    receipt.tx_path.0[32..40].copy_from_slice(&next.to_be_bytes());
                }
                ReceiptRewrite::TruncatePath => {
                    eyre::ensure!(receipt.tx_path.0.pop().is_some(), "path is empty");
                }
                ReceiptRewrite::ExtendPath => receipt.tx_path.0.push(0),
                ReceiptRewrite::BlockHash(block_hash) => receipt.block_hash = block_hash,
                ReceiptRewrite::StatusFinal => receipt.status = TxReceiptStatus::Final,
            }
            receipt
        }
    };
    Ok(serde_json::to_vec(&receipt)?)
}

struct ReceiptProxy {
    addr: SocketAddr,
    rewrite: Arc<Mutex<Option<ReceiptRewrite>>>,
    /// Body written to the client after a rewrite was applied.
    sent: Arc<Mutex<Option<Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl ReceiptProxy {
    async fn start(upstream: SocketAddr) -> eyre::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let rewrite = Arc::new(Mutex::new(None));
        let sent = Arc::new(Mutex::new(None));
        let rewrite_task = Arc::clone(&rewrite);
        let sent_task = Arc::clone(&sent);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let rewrite = Arc::clone(&rewrite_task);
                let sent = Arc::clone(&sent_task);
                let http = http.clone();
                tokio::spawn(async move {
                    if let Err(error) = forward_receipt(socket, upstream, http, rewrite, sent).await
                    {
                        tracing::error!(%error, "receipt proxy failed");
                    }
                });
            }
        });
        Ok(Self {
            addr,
            rewrite,
            sent,
            task,
        })
    }

    fn arm(&self, rewrite: ReceiptRewrite) {
        *self.sent.lock().expect("sent lock") = None;
        *self.rewrite.lock().expect("rewrite lock") = Some(rewrite);
    }

    fn clear(&self) {
        self.rewrite.lock().expect("rewrite lock").take();
    }

    /// The rewrite was taken and a body was written. `clear` must not run first:
    /// it would hide a matcher that skipped the rewrite.
    fn assert_rewrite_sent(&self) {
        let armed = self.rewrite.lock().expect("rewrite lock").is_some();
        let sent = self.sent.lock().expect("sent lock").is_some();
        assert!(!armed, "proxy left the rewrite armed");
        assert!(sent, "proxy did not write a rewritten receipt");
    }

    fn sent_receipt(&self) -> TxReceipt {
        let body = self
            .sent
            .lock()
            .expect("sent lock")
            .clone()
            .expect("no rewritten body");
        serde_json::from_slice(&body).expect("rewritten receipt json")
    }
}

impl Drop for ReceiptProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Forwards one trusted node. The first block header is answered as it is.
/// The first block-index request waits until [`IndexGate::release`] so a test
/// can migrate that block before the client chooses a verifier.
struct IndexGate {
    addr: SocketAddr,
    shared: GateShared,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct GateShared {
    paths: Arc<Mutex<Vec<String>>>,
    first_header: Arc<Notify>,
    first_header_pending: Arc<AtomicBool>,
    release: Arc<Notify>,
    hold_index: Arc<AtomicBool>,
}

impl IndexGate {
    async fn start(upstream: SocketAddr) -> eyre::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shared = GateShared {
            paths: Arc::new(Mutex::new(Vec::new())),
            first_header: Arc::new(Notify::new()),
            first_header_pending: Arc::new(AtomicBool::new(true)),
            release: Arc::new(Notify::new()),
            hold_index: Arc::new(AtomicBool::new(true)),
        };
        let shared_task = shared.clone();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let shared = shared_task.clone();
                let http = http.clone();
                tokio::spawn(async move {
                    if let Err(error) = forward_gated(socket, upstream, http, shared).await {
                        tracing::error!(%error, "index gate failed");
                    }
                });
            }
        });
        Ok(Self { addr, shared, task })
    }

    fn paths(&self) -> Vec<String> {
        self.shared.paths.lock().expect("index gate paths").clone()
    }
}

impl Drop for IndexGate {
    fn drop(&mut self) {
        self.shared.release.notify_one();
        self.task.abort();
    }
}

async fn forward_gated(
    mut socket: TcpStream,
    upstream: SocketAddr,
    http: reqwest::Client,
    gate: GateShared,
) -> eyre::Result<()> {
    let headers = read_headers(&mut socket).await?;
    let target = request_target(&headers)?;
    gate.paths
        .lock()
        .expect("index gate paths")
        .push(target.clone());
    // `/v1/block/...` is a header. `/v1/block-index` is the page that chooses
    // the verifier, and it does not contain `/block/`.
    let header_request = target.contains("/block/") && !target.contains("block-index");
    if target.contains("block-index") && gate.hold_index.swap(false, Ordering::SeqCst) {
        gate.release.notified().await;
    }
    let url = format!("http://{upstream}{target}");
    let response = http.get(url).send().await?;
    let status = response.status();
    let body = response.bytes().await?.to_vec();
    let reason = status.canonical_reason().unwrap_or("Status");
    let header = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status.as_u16(),
        body.len()
    );
    socket.write_all(header.as_bytes()).await?;
    socket.write_all(&body).await?;
    if header_request && gate.first_header_pending.swap(false, Ordering::SeqCst) {
        gate.first_header.notify_one();
    }
    Ok(())
}

/// Aborts the receipt fetch if this function returns before the handle is taken.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn forward_receipt(
    mut socket: TcpStream,
    upstream: SocketAddr,
    http: reqwest::Client,
    rewrite: Arc<Mutex<Option<ReceiptRewrite>>>,
    sent: Arc<Mutex<Option<Vec<u8>>>>,
) -> eyre::Result<()> {
    let headers = read_headers(&mut socket).await?;
    let target = request_target(&headers)?;
    let url = format!("http://{upstream}{target}");
    let response = http.get(url).send().await?;
    let status = response.status();
    let mut body = response.bytes().await?.to_vec();
    let armed = {
        let mut guard = rewrite.lock().expect("rewrite lock");
        if status.is_success() && target.contains("/receipt") {
            guard.take()
        } else {
            None
        }
    };
    if let Some(armed) = armed {
        body = apply_rewrite(&body, armed)?;
        *sent.lock().expect("sent lock") = Some(body.clone());
    }
    let reason = status.canonical_reason().unwrap_or("Status");
    let header = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status.as_u16(),
        body.len()
    );
    socket.write_all(header.as_bytes()).await?;
    socket.write_all(&body).await?;
    Ok(())
}

async fn read_headers(socket: &mut TcpStream) -> eyre::Result<String> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 2048];
    loop {
        let count = socket.read(&mut tmp).await?;
        if count == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..count]);
        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        eyre::ensure!(buf.len() <= 64 * 1024, "receipt proxy request is too large");
    }
    Ok(String::from_utf8(buf)?)
}

fn request_target(headers: &str) -> eyre::Result<String> {
    let line = headers.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    eyre::ensure!(method == "GET", "receipt proxy expected GET, got {line}");
    eyre::ensure!(
        target.starts_with('/'),
        "receipt proxy expected an origin path, got {target}"
    );
    Ok(target.to_string())
}

#[diag_slow(state = format!("tx_id={tx_id} {}", peer.sync_state_snapshot().await))]
async fn wait_for_peer_receipt(
    client: &IrysApiClient,
    peer: &IrysNodeTest<IrysNodeCtx>,
    tx_id: H256,
) -> eyre::Result<()> {
    let peer_addr = peer.get_peer_addr();
    for _ in 0..WAIT_SECONDS {
        match client
            .get_tx_receipt(peer_addr, tx_id, DataLedger::Submit)
            .await?
        {
            Some(_) => return Ok(()),
            None => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
    eyre::bail!("peer has no Submit receipt for {tx_id} after {WAIT_SECONDS}s")
}

async fn fetch(
    client: &IrysApiClient,
    proxy: &ReceiptProxy,
    trust: &HttpTrustedChain,
    tx_id: H256,
) -> Result<VerifiedReceipt, ReceiptClientError> {
    proxy.clear();
    client
        .fetch_verified_tx_receipt(proxy.addr, trust, tx_id, DataLedger::Submit)
        .await
}

async fn fetch_rewritten(
    client: &IrysApiClient,
    proxy: &ReceiptProxy,
    trust: &HttpTrustedChain,
    tx_id: H256,
    rewrite: ReceiptRewrite,
) -> Result<VerifiedReceipt, ReceiptClientError> {
    proxy.arm(rewrite);
    let result = client
        .fetch_verified_tx_receipt(proxy.addr, trust, tx_id, DataLedger::Submit)
        .await;
    // Checked before clear. A skipped matcher would still look like an honest receipt.
    proxy.assert_rewrite_sent();
    proxy.clear();
    result
}

struct Nodes<'a> {
    genesis: &'a IrysNodeTest<IrysNodeCtx>,
    peer: &'a IrysNodeTest<IrysNodeCtx>,
    client: &'a IrysApiClient,
    trust: &'a HttpTrustedChain,
    proxy: &'a ReceiptProxy,
}

impl Nodes<'_> {
    async fn verified(&self, tx_id: H256) -> Result<VerifiedReceipt, ReceiptClientError> {
        fetch(self.client, self.proxy, self.trust, tx_id).await
    }

    async fn rewritten(
        &self,
        tx_id: H256,
        rewrite: ReceiptRewrite,
    ) -> Result<VerifiedReceipt, ReceiptClientError> {
        fetch_rewritten(self.client, self.proxy, self.trust, tx_id, rewrite).await
    }

    fn sent_status(&self) -> TxReceiptStatus {
        self.proxy.sent_receipt().status
    }
}

async fn mine_posted(
    genesis: &IrysNodeTest<IrysNodeCtx>,
    headers: &[&DataTransactionHeader],
) -> eyre::Result<IrysBlockHeader> {
    for header in headers {
        genesis.post_data_tx_raw(header).await;
    }
    for header in headers {
        genesis.wait_for_mempool(header.id, WAIT_SECONDS).await?;
    }
    genesis.mine_block().await
}

fn submit_ids(header: &IrysBlockHeader) -> eyre::Result<&[H256]> {
    header
        .get_data_ledger_tx_ids_ordered(DataLedger::Submit)
        .ok_or_else(|| eyre::eyre!("block {} has no Submit ledger", header.block_hash()))
}

/// The block is not in the index yet. The client still returns a pending receipt.
async fn assert_pending_before_index(nodes: &Nodes<'_>, offset: &Offset) -> eyre::Result<()> {
    eyre::ensure!(
        nodes
            .genesis
            .node_ctx
            .block_index_guard
            .read()
            .latest_height()
            < offset.height,
        "block {} is already in the block index",
        offset.height
    );
    nodes
        .peer
        .wait_until_height(offset.height, WAIT_SECONDS)
        .await?;
    wait_for_peer_receipt(nodes.client, nodes.peer, offset.tx_id).await?;
    let got = nodes.verified(offset.tx_id).await?;
    assert_offset(&got, offset, TxReceiptStatus::Pending);

    // The block is still outside the index, so this is the live header path.
    let lied = nodes
        .rewritten(offset.tx_id, ReceiptRewrite::StatusFinal)
        .await?;
    assert_eq!(nodes.sent_status(), TxReceiptStatus::Final);
    assert_offset(&lied, offset, TxReceiptStatus::Pending);
    let error = nodes
        .rewritten(offset.tx_id, ReceiptRewrite::FlipDataRoot)
        .await
        .expect_err("a live receipt with a flipped data root must fail");
    assert!(matches!(
        verify_error(error),
        TxReceiptError::TransactionPath(NotedVerifyError::EntryMismatch { .. })
    ));
    Ok(())
}

async fn include_first(
    nodes: &Nodes<'_>,
    tx: &DataTransactionHeader,
    sizes: &HashMap<H256, u64>,
    chunk_size: u64,
) -> eyre::Result<Offset> {
    let block = mine_posted(nodes.genesis, &[tx]).await?;
    let ids = submit_ids(&block)?;
    eyre::ensure!(
        ids == [tx.id].as_slice(),
        "first block Submit transactions: {ids:?}"
    );
    let offset = expected_offset(nodes.genesis, &block, tx, sizes, chunk_size)?;
    eyre::ensure!(
        offset.range.start == 0,
        "the first transaction must start at 0"
    );
    eyre::ensure!(
        offset.range.end == 2,
        "the first transaction must cover two chunks, got {:?}",
        offset.range
    );
    assert_pending_before_index(nodes, &offset).await?;
    Ok(offset)
}

async fn include_later(
    nodes: &Nodes<'_>,
    tx2: &DataTransactionHeader,
    tx3: &DataTransactionHeader,
    sizes: &HashMap<H256, u64>,
    chunk_size: u64,
) -> eyre::Result<(Offset, H256)> {
    let block = mine_posted(nodes.genesis, &[tx2, tx3]).await?;
    let ids = submit_ids(&block)?;
    let target = if ids.last() == Some(&tx2.id) {
        tx2
    } else if ids.last() == Some(&tx3.id) {
        tx3
    } else {
        eyre::bail!("second block does not end with a posted transaction: {ids:?}");
    };
    let sibling_id = if target.id == tx2.id { tx3.id } else { tx2.id };
    eyre::ensure!(
        ids.contains(&sibling_id),
        "second block split the two transactions: {ids:?}"
    );
    eyre::ensure!(
        ids.len() >= 2 && ids[0] != target.id,
        "target transaction is not a later transaction in the block: {ids:?}"
    );
    let offset = expected_offset(nodes.genesis, &block, target, sizes, chunk_size)?;
    eyre::ensure!(
        offset.parent_total > 0,
        "the later block has a zero parent total"
    );
    eyre::ensure!(
        offset.range.start == 2 && offset.range.end == 4,
        "the later transaction must follow a two-chunk span and cover two chunks, got {:?}",
        offset.range
    );
    assert_pending_before_index(nodes, &offset).await?;
    Ok((offset, sibling_id))
}

fn path_error(error: NotedError) -> TxReceiptError {
    TxReceiptError::TransactionPath(NotedVerifyError::Noted(error))
}

fn rewrite_cases(
    sibling: TxReceipt,
    sibling_id: H256,
    target_id: H256,
    path_len: usize,
) -> Vec<(ReceiptRewrite, TxReceiptError)> {
    vec![
        (
            ReceiptRewrite::Replace(sibling),
            TxReceiptError::TxIdMismatch {
                expected: target_id,
                actual: sibling_id,
            },
        ),
        (
            ReceiptRewrite::OtherLedger,
            TxReceiptError::LedgerIdMismatch {
                receipt: DataLedger::Publish.get_id(),
                anchor: DataLedger::Submit.get_id(),
            },
        ),
        (
            ReceiptRewrite::FlipSiblingByte,
            path_error(NotedError::RootMismatch),
        ),
        (
            ReceiptRewrite::IncrementBlockTotal,
            path_error(NotedError::RootMismatch),
        ),
        (
            ReceiptRewrite::TruncatePath,
            path_error(NotedError::InvalidProofLength {
                expected: path_len,
                actual: path_len - 1,
            }),
        ),
        (
            ReceiptRewrite::ExtendPath,
            path_error(NotedError::InvalidProofLength {
                expected: path_len,
                actual: path_len + 1,
            }),
        ),
    ]
}

/// The block is live when the fetch starts. The first trusted header is
/// answered then, and the block-index request waits. One mined block migrates
/// this inclusion before that page is released. The client has to use the
/// indexed anchor: the next trusted request is the consensus config, not the
/// live parent header. The offset stays the one computed before the migration.
async fn migration_during_one_fetch(nodes: &Nodes<'_>, offset: &Offset) -> eyre::Result<()> {
    eyre::ensure!(offset.height > 0, "a live parent is required");
    eyre::ensure!(
        nodes
            .genesis
            .node_ctx
            .block_index_guard
            .read()
            .latest_height()
            < offset.height,
        "block {} is already in the index",
        offset.height
    );
    let gate = IndexGate::start(nodes.genesis.get_peer_addr()).await?;
    let header_seen = gate.shared.first_header.notified();
    tokio::pin!(header_seen);
    let server = nodes.proxy.addr;
    let trust_addr = gate.addr;
    let client = nodes.client.clone();
    let tx_id = offset.tx_id;
    nodes.proxy.clear();
    let mut fetch = AbortOnDrop(Some(tokio::spawn(async move {
        let trust = HttpTrustedChain::new(client.clone(), trust_addr);
        client
            .fetch_verified_tx_receipt(server, &trust, tx_id, DataLedger::Submit)
            .await
    })));
    tokio::time::timeout(Duration::from_secs(5), header_seen)
        .await
        .map_err(|_| eyre::eyre!("trusted header request did not arrive"))?;
    // The block-index request is recorded, then held, before mining. It
    // stays held while this block migrates. Release is after that, so the
    // trusted lookup reads the indexed row. The receipt client's five-second
    // budget covers the hold.
    let index_wait = Instant::now();
    while !gate.paths().iter().any(|path| path.contains("block-index")) {
        eyre::ensure!(
            index_wait.elapsed() < Duration::from_secs(2),
            "trusted index request did not arrive"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _confirmation = nodes.genesis.mine_block().await?;
    let migrated = Instant::now();
    while nodes
        .genesis
        .node_ctx
        .block_index_guard
        .read()
        .latest_height()
        < offset.height
    {
        eyre::ensure!(
            migrated.elapsed() < Duration::from_secs(4),
            "block {} did not enter the index during the fetch",
            offset.height
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    gate.shared.release.notify_one();
    let got = fetch
        .0
        .take()
        .expect("fetch handle")
        .await
        .map_err(|error| eyre::eyre!("receipt fetch task stopped: {error}"))??;
    assert_offset(&got, offset, TxReceiptStatus::Pending);
    assert_indexed_verifier(&gate.paths(), offset.height);
    Ok(())
}

/// One confirmation puts the block in the index. It is not final yet.
async fn reject_bad_receipts(
    nodes: &Nodes<'_>,
    offset: &Offset,
    sibling_id: H256,
) -> eyre::Result<()> {
    let confirmation = nodes.genesis.mine_block().await?;
    nodes
        .peer
        .wait_until_height(confirmation.height, WAIT_SECONDS)
        .await?;
    nodes
        .genesis
        .wait_for_block_in_index(offset.height, false, WAIT_SECONDS)
        .await?;
    let stored =
        irys_domain::forkchoice_markers::stored_finalized_height(&nodes.genesis.node_ctx.db)?;
    eyre::ensure!(
        offset.height > stored,
        "indexed block {} is already final at stored height {stored}",
        offset.height
    );
    let indexed = nodes.verified(offset.tx_id).await?;
    assert_offset(&indexed, offset, TxReceiptStatus::Pending);

    let raw = nodes
        .client
        .get_tx_receipt(nodes.peer.get_peer_addr(), offset.tx_id, DataLedger::Submit)
        .await?
        .ok_or_else(|| eyre::eyre!("peer lost the later receipt"))?;
    let path_len = raw.tx_path.0.len();
    eyre::ensure!(
        path_len > 40,
        "two transactions produced a path of {path_len} bytes"
    );
    eyre::ensure!(
        raw.leaf_index + 1 == raw.leaf_count,
        "target leaf {} is not the last of {}",
        raw.leaf_index,
        raw.leaf_count
    );
    let sibling = nodes
        .client
        .get_tx_receipt(nodes.peer.get_peer_addr(), sibling_id, DataLedger::Submit)
        .await?
        .ok_or_else(|| eyre::eyre!("peer has no sibling receipt"))?;
    eyre::ensure!(
        sibling.tx_id == sibling_id,
        "sibling receipt is for {}, not {sibling_id}",
        sibling.tx_id
    );

    for (rewrite, expected) in rewrite_cases(sibling, sibling_id, offset.tx_id, path_len) {
        let honest = nodes.verified(offset.tx_id).await?;
        assert_offset(&honest, offset, TxReceiptStatus::Pending);
        let error = nodes
            .rewritten(offset.tx_id, rewrite)
            .await
            .expect_err("rewritten receipt must fail");
        assert_eq!(verify_error(error), expected);
    }

    let honest = nodes.verified(offset.tx_id).await?;
    assert_offset(&honest, offset, TxReceiptStatus::Pending);
    let flipped = nodes
        .rewritten(offset.tx_id, ReceiptRewrite::FlipDataRoot)
        .await
        .expect_err("flipped data root must fail");
    assert!(matches!(
        verify_error(flipped),
        TxReceiptError::TransactionPath(NotedVerifyError::EntryMismatch { .. })
    ));

    let honest = nodes.verified(offset.tx_id).await?;
    assert_offset(&honest, offset, TxReceiptStatus::Pending);
    let lied = nodes
        .rewritten(offset.tx_id, ReceiptRewrite::StatusFinal)
        .await?;
    assert_eq!(nodes.sent_status(), TxReceiptStatus::Final);
    assert_offset(&lied, offset, TxReceiptStatus::Pending);

    let fake_hash = H256::repeat_byte(0xab);
    assert_ne!(fake_hash, offset.block_hash);
    let unknown = nodes
        .rewritten(offset.tx_id, ReceiptRewrite::BlockHash(fake_hash))
        .await
        .expect_err("unknown block hash must fail");
    match unknown {
        ReceiptClientError::BlockNotCanonical { block_hash } => assert_eq!(block_hash, fake_hash),
        other => panic!("expected a block that is not canonical, got {other}"),
    }
    let honest = nodes.verified(offset.tx_id).await?;
    assert_offset(&honest, offset, TxReceiptStatus::Pending);
    Ok(())
}

#[diag_slow(state = format!(
    "second_height={} genesis={} peer={}",
    second.height,
    nodes.genesis.sync_state_snapshot().await,
    nodes.peer.sync_state_snapshot().await
))]
async fn wait_for_final_status(
    nodes: &Nodes<'_>,
    first: &Offset,
    second: &Offset,
) -> eyre::Result<()> {
    // The receipt route snapshots the stored marker when the request
    // starts. Read that marker after each fetch. Check before mining, and
    // again after every confirmation, including the last. A fetch error
    // stops the wait. An already-final receipt returns before any mine.
    for step in 0..=30 {
        let got = nodes.verified(second.tx_id).await?;
        let stored =
            irys_domain::forkchoice_markers::stored_finalized_height(&nodes.genesis.node_ctx.db)?;
        if got.status() == TxReceiptStatus::Final {
            eyre::ensure!(
                second.height <= stored,
                "client reports final at height {} while the stored marker is {stored}",
                second.height
            );
            let final_first = nodes.verified(first.tx_id).await?;
            assert_offset(&final_first, first, TxReceiptStatus::Final);
            assert_offset(&got, second, TxReceiptStatus::Final);
            return Ok(());
        }
        assert_eq!(
            got.status(),
            TxReceiptStatus::Pending,
            "height {} is pending at stored marker {stored}",
            second.height
        );
        if step == 30 {
            break;
        }
        let block = nodes.genesis.mine_block().await?;
        nodes
            .peer
            .wait_until_height(block.height, WAIT_SECONDS)
            .await?;
    }
    let stored =
        irys_domain::forkchoice_markers::stored_finalized_height(&nodes.genesis.node_ctx.db)?;
    eyre::bail!(
        "trusted receipt did not become final for height {}: stored {stored}",
        second.height
    )
}

fn pending_receipt() -> TxReceipt {
    TxReceipt {
        block_hash: H256::repeat_byte(0x44),
        ledger_id: DataLedger::Submit.get_id(),
        tx_id: H256::repeat_byte(0x01),
        leaf_index: 0,
        leaf_count: 1,
        data_root: irys_types::DataRoot(H256::repeat_byte(0x07)),
        data_size: 1,
        prefix_size: 0,
        metadata_format: 0,
        tx_path: irys_types::Base64(Vec::new()),
        status: TxReceiptStatus::Pending,
    }
}

async fn serve_receipt_once(body: Vec<u8>) -> eyre::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 1024];
        loop {
            let Ok(count) = socket.read(&mut tmp).await else {
                return;
            };
            if count == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..count]);
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(header.as_bytes()).await;
        let _ = socket.write_all(&body).await;
    });
    Ok(addr)
}

/// The proxy must consume `StatusFinal` and write `final`. Clearing the slot
/// afterwards must not be what makes an unsent rewrite look successful.
#[tokio::test]
async fn proxy_sends_the_armed_final_status() -> eyre::Result<()> {
    let receipt = pending_receipt();
    let upstream = serve_receipt_once(serde_json::to_vec(&receipt)?).await?;
    let proxy = ReceiptProxy::start(upstream).await?;
    proxy.arm(ReceiptRewrite::StatusFinal);
    let got = IrysApiClient::default()
        .get_tx_receipt(proxy.addr, receipt.tx_id, DataLedger::Submit)
        .await?
        .expect("rewritten receipt");
    proxy.assert_rewrite_sent();
    assert_eq!(proxy.sent_receipt().status, TxReceiptStatus::Final);
    assert_eq!(got.status, TxReceiptStatus::Final);
    Ok(())
}

/// Two nodes: A is trusted, B serves the receipt through a rewriting proxy.
///
/// The absolute offsets are computed from the parent ledger total and the
/// posted data sizes, then kept. Later checks reuse them after the parent has
/// left the block tree.
#[test_log::test(tokio::test)]
async fn slow_heavy_untrusted_receipt_is_checked_against_one_trusted_node() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = receipt_config();
    // Depth 3 and migration 1 leave a block in the index before it is final.
    config.consensus.get_mut().block_tree_depth = 3;
    let geometry = config.consensus_config().data_tree_geometry()?;
    let chunk_size = geometry.chunk_size();
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);

    let genesis = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", WAIT_SECONDS)
        .await;
    let peer = IrysNodeTest::new(genesis.testing_peer())
        .start_with_name("PEER")
        .await;
    let client = IrysApiClient::default();
    let trust = HttpTrustedChain::new(client.clone(), genesis.get_peer_addr());
    let proxy = ReceiptProxy::start(peer.get_peer_addr()).await?;
    assert_eq!(trust.geometry().await?, geometry);
    let nodes = Nodes {
        genesis: &genesis,
        peer: &peer,
        client: &client,
        trust: &trust,
        proxy: &proxy,
    };

    let chunks = |byte: u8, count: usize| -> Vec<u8> {
        vec![
            byte;
            usize::try_from(chunk_size)
                .unwrap()
                .checked_mul(count)
                .expect("chunk bytes fit")
        ]
    };
    let tx1 = genesis.create_signed_data_tx(&user, chunks(1, 2)).await?;
    let tx2 = genesis.create_signed_data_tx(&user, chunks(2, 2)).await?;
    let tx3 = genesis.create_signed_data_tx(&user, chunks(3, 2)).await?;
    let sizes = HashMap::from([
        (tx1.header.id, tx1.header.data_size),
        (tx2.header.id, tx2.header.data_size),
        (tx3.header.id, tx3.header.data_size),
    ]);

    let first = include_first(&nodes, &tx1.header, &sizes, chunk_size).await?;
    let (second, sibling_id) =
        include_later(&nodes, &tx2.header, &tx3.header, &sizes, chunk_size).await?;
    migration_during_one_fetch(&nodes, &second).await?;
    reject_bad_receipts(&nodes, &second, sibling_id).await?;
    wait_for_final_status(&nodes, &first, &second).await?;

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}
