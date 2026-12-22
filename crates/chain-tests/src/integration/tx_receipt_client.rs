//! The receipt client checks an untrusted node against one trusted node.

use super::tx_receipt::{
    WAIT_SECONDS, fetch_receipt, ledger_total, receipt_config, start_genesis_with_user,
};
use crate::utils::IrysNodeTest;
use irys_api_client::{
    ApiClientExt as _, HttpTrustedChain, IrysApiClient, ReceiptClientError, TrustedChain as _,
    VerifiedReceipt,
};
use irys_chain::IrysNodeCtx;
use irys_data_tree::{TxRootError, TxRootVerifyError};
use irys_macros_diag_slow::diag_slow;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, DataTransactionHeader, H256, IrysBlockHeader, TxReceipt, TxReceiptError,
    TxReceiptStatus,
};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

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

fn submit_ids(header: &IrysBlockHeader) -> eyre::Result<&[H256]> {
    header
        .get_data_ledger_tx_ids_ordered(DataLedger::Submit)
        .ok_or_else(|| eyre::eyre!("block {} has no Submit ledger", header.block_hash()))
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
    eyre::ensure!(chunk_size > 0, "chunk size must be positive");
    let parent_total = if header.height == 0 {
        0
    } else {
        ledger_total(
            &node.get_block_by_hash(&header.previous_block_hash)?,
            DataLedger::Submit,
        )?
    };
    let (mut start, mut target_range, mut summed) = (0_u64, None, parent_total);
    for id in submit_ids(header)? {
        let sz = sizes
            .get(id)
            .copied()
            .ok_or_else(|| eyre::eyre!("unknown tx {id}"))?;
        eyre::ensure!(sz > 0, "data size must be positive");
        let w = sz.div_ceil(chunk_size);
        let next = start
            .checked_add(w)
            .ok_or_else(|| eyre::eyre!("offset overflow"))?;
        if *id == tx.id {
            target_range = Some(start..next);
        }
        start = next;
        summed = summed
            .checked_add(w)
            .ok_or_else(|| eyre::eyre!("total overflow"))?;
    }
    let range = target_range.ok_or_else(|| eyre::eyre!("tx {} not in Submit ledger", tx.id))?;
    let total = ledger_total(header, DataLedger::Submit)?;
    eyre::ensure!(
        summed == total,
        "widths sum to {summed}, ledger total is {total}"
    );
    let absolute = parent_total
        .checked_add(range.start)
        .ok_or_else(|| eyre::eyre!("absolute overflow"))?;
    Ok(Offset {
        block_hash: header.block_hash(),
        height: header.height,
        tx_id: tx.id,
        data_root: tx.data_root,
        data_size: tx.data_size,
        prefix_size: tx.prefix_size,
        metadata_format: tx.metadata_format,
        parent_total,
        range,
        absolute,
    })
}

fn assert_offset(got: &VerifiedReceipt, exp: &Offset, status: TxReceiptStatus) {
    assert_eq!(got.block_hash(), exp.block_hash);
    assert_eq!(got.ledger_id(), DataLedger::Submit.get_id());
    assert_eq!(got.tx_id(), exp.tx_id);
    assert_eq!(got.data_root(), exp.data_root);
    assert_eq!(got.data_size(), exp.data_size);
    assert_eq!(got.prefix_size(), exp.prefix_size);
    assert_eq!(got.metadata_format(), exp.metadata_format);
    assert_eq!(got.block_chunk_range(), exp.range);
    assert_eq!(got.ledger_chunk_offset(), exp.absolute);
    assert_eq!(got.status(), status);
}

fn verify_error(error: ReceiptClientError) -> TxReceiptError {
    match error {
        ReceiptClientError::Verify(e) => e,
        other => panic!("expected verify error, got {other}"),
    }
}

/// Aborts a spawned background task if dropped before completion.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

async fn read_request_target(socket: &mut TcpStream) -> eyre::Result<String> {
    let (mut buf, mut tmp) = (Vec::new(), [0_u8; 2048]);
    loop {
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        eyre::ensure!(buf.len() <= 64 * 1024, "proxy request too large");
    }
    let headers = String::from_utf8(buf)?;
    let line = headers.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    eyre::ensure!(
        method == "GET" && target.starts_with('/'),
        "bad proxy request: {line}"
    );
    Ok(target.to_string())
}

async fn spawn_http_proxy<H, Fut>(handler: H) -> eyre::Result<(SocketAddr, AbortOnDrop<()>)>
where
    H: Fn(String, reqwest::Client) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = eyre::Result<(reqwest::StatusCode, Vec<u8>)>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (http, handler) = (http.clone(), Arc::clone(&handler));
            tokio::spawn(async move {
                let res: eyre::Result<()> = async {
                    let target = read_request_target(&mut sock).await?;
                    let (status, body) = handler(target, http).await?;
                    let reason = status.canonical_reason().unwrap_or("Status");
                    let hdr = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        status.as_u16(),
                        body.len()
                    );
                    sock.write_all(hdr.as_bytes()).await?;
                    sock.write_all(&body).await?;
                    Ok(())
                }
                .await;
                if let Err(error) = res {
                    tracing::error!(%error, "test proxy failed");
                }
            });
        }
    });
    Ok((addr, AbortOnDrop(Some(task))))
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
        ReceiptRewrite::Replace(r) => r,
        rw => {
            let mut r: TxReceipt = serde_json::from_slice(body)?;
            match rw {
                ReceiptRewrite::Replace(_) => unreachable!(),
                ReceiptRewrite::OtherLedger => r.proof.ledger_id = DataLedger::Publish.get_id(),
                ReceiptRewrite::FlipSiblingByte => {
                    eyre::ensure!(r.proof.tx_path.0.len() >= 40, "no sibling byte");
                    r.proof.tx_path.0[0] ^= 0xff;
                }
                ReceiptRewrite::FlipDataRoot => r.proof.data_root.0.0[0] ^= 0xff,
                ReceiptRewrite::IncrementBlockTotal => {
                    eyre::ensure!(r.proof.tx_path.0.len() >= 40, "no sibling width");
                    let n = u64::from_be_bytes(r.proof.tx_path.0[32..40].try_into().unwrap())
                        .checked_add(1)
                        .ok_or_else(|| eyre::eyre!("sibling width overflow"))?;
                    r.proof.tx_path.0[32..40].copy_from_slice(&n.to_be_bytes());
                }
                ReceiptRewrite::TruncatePath => {
                    eyre::ensure!(r.proof.tx_path.0.pop().is_some(), "empty path");
                }
                ReceiptRewrite::ExtendPath => r.proof.tx_path.0.push(0),
                ReceiptRewrite::BlockHash(h) => r.proof.block_hash = h,
                ReceiptRewrite::StatusFinal => r.status = TxReceiptStatus::Final,
            }
            r
        }
    };
    Ok(serde_json::to_vec(&receipt)?)
}

type ProxyState = Mutex<(Option<ReceiptRewrite>, Option<Vec<u8>>)>;

struct ReceiptProxy {
    addr: SocketAddr,
    state: Arc<ProxyState>,
    _task: AbortOnDrop<()>,
}

impl ReceiptProxy {
    async fn start(upstream: SocketAddr) -> eyre::Result<Self> {
        let state = Arc::new(Mutex::new((None, None)));
        let st = Arc::clone(&state);
        let (addr, _task) = spawn_http_proxy(move |target, http| {
            let st = Arc::clone(&st);
            async move {
                let resp = http
                    .get(format!("http://{upstream}{target}"))
                    .send()
                    .await?;
                let (status, mut body) = (resp.status(), resp.bytes().await?.to_vec());
                let armed = if status.is_success() && target.contains("/receipt") {
                    st.lock().expect("proxy lock").0.take()
                } else {
                    None
                };
                if let Some(armed) = armed {
                    body = apply_rewrite(&body, armed)?;
                    st.lock().expect("proxy lock").1 = Some(body.clone());
                }
                Ok((status, body))
            }
        })
        .await?;
        Ok(Self { addr, state, _task })
    }

    fn arm(&self, rewrite: ReceiptRewrite) {
        let mut g = self.state.lock().expect("proxy lock");
        *g = (Some(rewrite), None);
    }

    fn clear(&self) {
        self.state.lock().expect("proxy lock").0.take();
    }

    /// The rewrite was taken and a body was written. `clear` must not run first:
    /// it would hide a matcher that skipped the rewrite.
    fn assert_rewrite_sent(&self) {
        let g = self.state.lock().expect("proxy lock");
        assert!(g.0.is_none(), "proxy left the rewrite armed");
        assert!(g.1.is_some(), "proxy did not write a rewritten receipt");
    }

    fn sent_receipt(&self) -> TxReceipt {
        let body = self
            .state
            .lock()
            .expect("proxy lock")
            .1
            .clone()
            .expect("no rewritten body");
        serde_json::from_slice(&body).expect("rewritten receipt json")
    }
}

struct GateState {
    paths: Mutex<Vec<String>>,
    first_header: Notify,
    first_header_pending: AtomicBool,
    release: Notify,
    hold_index: AtomicBool,
}

/// Forwards one trusted node. The first block header is answered as-is; the first
/// block-index request waits until `release` so a test can migrate that block
/// before the client chooses a verifier.
struct IndexGate {
    addr: SocketAddr,
    state: Arc<GateState>,
    _task: AbortOnDrop<()>,
}

impl IndexGate {
    async fn start(upstream: SocketAddr) -> eyre::Result<Self> {
        let state = Arc::new(GateState {
            paths: Mutex::new(Vec::new()),
            first_header: Notify::new(),
            first_header_pending: AtomicBool::new(true),
            release: Notify::new(),
            hold_index: AtomicBool::new(true),
        });
        let st = Arc::clone(&state);
        let (addr, _task) = spawn_http_proxy(move |target, http| {
            let st = Arc::clone(&st);
            async move {
                st.paths.lock().expect("paths").push(target.clone());
                // `/v1/block/...` is a header; `/v1/block-index` chooses the verifier.
                let is_header = target.contains("/block/") && !target.contains("block-index");
                if target.contains("block-index") && st.hold_index.swap(false, Ordering::SeqCst) {
                    st.release.notified().await;
                }
                let resp = http
                    .get(format!("http://{upstream}{target}"))
                    .send()
                    .await?;
                let (status, body) = (resp.status(), resp.bytes().await?.to_vec());
                if is_header && st.first_header_pending.swap(false, Ordering::SeqCst) {
                    st.first_header.notify_one();
                }
                Ok((status, body))
            }
        })
        .await?;
        Ok(Self { addr, state, _task })
    }

    fn paths(&self) -> Vec<String> {
        self.state.paths.lock().expect("paths").clone()
    }
}

impl Drop for IndexGate {
    fn drop(&mut self) {
        self.state.release.notify_one();
    }
}

#[diag_slow(state = format!("tx_id={tx_id} {}", peer.sync_state_snapshot().await))]
async fn wait_for_peer_receipt(
    client: &IrysApiClient,
    peer: &IrysNodeTest<IrysNodeCtx>,
    tx_id: H256,
) -> eyre::Result<()> {
    for _ in 0..WAIT_SECONDS {
        if client
            .get_tx_receipt(peer.get_peer_addr(), tx_id, DataLedger::Submit)
            .await?
            .is_some()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    eyre::bail!("peer has no Submit receipt for {tx_id} after {WAIT_SECONDS}s")
}

async fn wait_until(
    timeout: Duration,
    poll: Duration,
    mut pred: impl FnMut() -> bool,
    msg: &str,
) -> eyre::Result<()> {
    let start = Instant::now();
    while !pred() {
        eyre::ensure!(start.elapsed() < timeout, "{msg}");
        tokio::time::sleep(poll).await;
    }
    Ok(())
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
        self.proxy.clear();
        self.client
            .fetch_verified_tx_receipt(self.proxy.addr, self.trust, tx_id, DataLedger::Submit)
            .await
    }

    async fn rewritten(
        &self,
        tx_id: H256,
        rw: ReceiptRewrite,
    ) -> Result<VerifiedReceipt, ReceiptClientError> {
        self.proxy.arm(rw);
        let res = self
            .client
            .fetch_verified_tx_receipt(self.proxy.addr, self.trust, tx_id, DataLedger::Submit)
            .await;
        // Checked before clear: a skipped matcher would still look like an honest receipt.
        self.proxy.assert_rewrite_sent();
        self.proxy.clear();
        res
    }

    async fn assert_pending(&self, off: &Offset) -> eyre::Result<()> {
        assert_offset(
            &self.verified(off.tx_id).await?,
            off,
            TxReceiptStatus::Pending,
        );
        Ok(())
    }

    async fn assert_status_lie_and_flipped_root(&self, off: &Offset) -> eyre::Result<()> {
        let lied = self
            .rewritten(off.tx_id, ReceiptRewrite::StatusFinal)
            .await?;
        assert_eq!(self.proxy.sent_receipt().status, TxReceiptStatus::Final);
        assert_offset(&lied, off, TxReceiptStatus::Pending);
        let err = self
            .rewritten(off.tx_id, ReceiptRewrite::FlipDataRoot)
            .await
            .expect_err("flipped root must fail");
        assert_eq!(
            verify_error(err),
            TxReceiptError::TransactionPath(TxRootVerifyError::TxRoot(TxRootError::RootMismatch))
        );
        Ok(())
    }

    fn ensure_not_indexed(&self, height: u64) -> eyre::Result<()> {
        eyre::ensure!(
            self.genesis
                .node_ctx
                .block_index_guard
                .read()
                .latest_height()
                < height,
            "block {height} already indexed"
        );
        Ok(())
    }

    async fn mine_posted(
        &self,
        headers: &[&DataTransactionHeader],
    ) -> eyre::Result<IrysBlockHeader> {
        for h in headers {
            self.genesis.post_data_tx_raw(h).await;
        }
        for h in headers {
            self.genesis.wait_for_mempool(h.id, WAIT_SECONDS).await?;
        }
        self.genesis.mine_block().await
    }

    async fn assert_pending_before_index(&self, off: &Offset) -> eyre::Result<()> {
        self.ensure_not_indexed(off.height)?;
        self.peer
            .wait_until_height(off.height, WAIT_SECONDS)
            .await?;
        wait_for_peer_receipt(self.client, self.peer, off.tx_id).await?;
        self.assert_pending(off).await?;
        self.assert_status_lie_and_flipped_root(off).await
    }
}

/// The block is live when the fetch starts. The first trusted header is answered then,
/// and the block-index request waits while one mined block migrates this inclusion.
/// The client must switch to the indexed anchor (next trusted request is `/network/config`,
/// not the live parent header), preserving the pre-migration offset.
async fn migration_during_one_fetch(nodes: &Nodes<'_>, off: &Offset) -> eyre::Result<()> {
    eyre::ensure!(off.height > 0, "a live parent is required");
    nodes.ensure_not_indexed(off.height)?;
    let gate = IndexGate::start(nodes.genesis.get_peer_addr()).await?;
    let header_seen = gate.state.first_header.notified();
    tokio::pin!(header_seen);
    let (server, trust_addr, client, tx_id) =
        (nodes.proxy.addr, gate.addr, nodes.client.clone(), off.tx_id);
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
    // Hold block-index until after mining migrates the block (within the 5s client budget).
    wait_until(
        Duration::from_secs(2),
        Duration::from_millis(10),
        || gate.paths().iter().any(|p| p.contains("block-index")),
        "trusted index request did not arrive",
    )
    .await?;
    let _ = nodes.genesis.mine_block().await?;
    wait_until(
        Duration::from_secs(4),
        Duration::from_millis(20),
        || {
            nodes
                .genesis
                .node_ctx
                .block_index_guard
                .read()
                .latest_height()
                >= off.height
        },
        "block did not enter index during fetch",
    )
    .await?;
    gate.state.release.notify_one();
    let got = fetch
        .0
        .take()
        .unwrap()
        .await
        .map_err(|e| eyre::eyre!("fetch stopped: {e}"))??;
    assert_offset(&got, off, TxReceiptStatus::Pending);

    let paths = gate.paths();
    let idx = paths
        .iter()
        .position(|p| p.contains("block-index"))
        .unwrap_or_else(|| panic!("no index req: {paths:?}"));
    assert!(
        paths[idx].contains(&format!("height={}&limit=1", off.height)),
        "bad index page: {}",
        paths[idx]
    );
    let next = paths.get(idx + 1).map(String::as_str).unwrap_or("");
    assert!(
        next.contains("/network/config"),
        "expected /network/config after index page; next={next}; paths={paths:?}"
    );
    Ok(())
}

/// One confirmation puts the block in the index while still Pending; verify every tamper fails.
async fn reject_bad_receipts(
    nodes: &Nodes<'_>,
    off: &Offset,
    sibling_id: H256,
) -> eyre::Result<()> {
    let conf = nodes.genesis.mine_block().await?;
    nodes
        .peer
        .wait_until_height(conf.height, WAIT_SECONDS)
        .await?;
    nodes
        .genesis
        .wait_for_block_in_index(off.height, false, WAIT_SECONDS)
        .await?;
    let stored =
        irys_domain::forkchoice_markers::stored_finalized_height(&nodes.genesis.node_ctx.db)?;
    eyre::ensure!(
        off.height > stored,
        "indexed block {} already final at {stored}",
        off.height
    );
    nodes.assert_pending(off).await?;

    let raw = fetch_receipt(nodes.client, nodes.peer, off.tx_id, DataLedger::Submit).await?;
    let path_len = raw.proof.tx_path.0.len();
    eyre::ensure!(
        path_len >= 40 && raw.proof.leaf_index + 1 == raw.proof.leaf_count,
        "unexpected raw receipt"
    );
    let sibling = fetch_receipt(nodes.client, nodes.peer, sibling_id, DataLedger::Submit).await?;
    eyre::ensure!(sibling.proof.tx_id == sibling_id);

    let path_err = |e: TxRootError| TxReceiptError::TransactionPath(TxRootVerifyError::TxRoot(e));
    for (rw, expected) in [
        (
            ReceiptRewrite::Replace(sibling),
            TxReceiptError::TxIdMismatch {
                expected: off.tx_id,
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
            path_err(TxRootError::RootMismatch),
        ),
        (
            ReceiptRewrite::IncrementBlockTotal,
            path_err(TxRootError::RootMismatch),
        ),
        (
            ReceiptRewrite::TruncatePath,
            path_err(TxRootError::InvalidProofLength {
                expected: path_len,
                actual: path_len - 1,
            }),
        ),
        (
            ReceiptRewrite::ExtendPath,
            path_err(TxRootError::InvalidProofLength {
                expected: path_len,
                actual: path_len + 1,
            }),
        ),
    ] {
        nodes.assert_pending(off).await?;
        assert_eq!(
            verify_error(nodes.rewritten(off.tx_id, rw).await.expect_err("must fail")),
            expected
        );
    }

    nodes.assert_pending(off).await?;
    nodes.assert_status_lie_and_flipped_root(off).await?;

    let fake = H256::repeat_byte(0xab);
    assert_ne!(fake, off.block_hash);
    match nodes
        .rewritten(off.tx_id, ReceiptRewrite::BlockHash(fake))
        .await
        .expect_err("unknown hash must fail")
    {
        ReceiptClientError::BlockNotCanonical { block_hash } => assert_eq!(block_hash, fake),
        other => panic!("expected BlockNotCanonical, got {other}"),
    }
    nodes.assert_pending(off).await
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
    // The receipt route snapshots the stored marker when the request starts. Read
    // that marker after each fetch, before mining and after every confirmation.
    for step in 0..=30 {
        let got = nodes.verified(second.tx_id).await?;
        let stored =
            irys_domain::forkchoice_markers::stored_finalized_height(&nodes.genesis.node_ctx.db)?;
        if got.status() == TxReceiptStatus::Final {
            eyre::ensure!(
                second.height <= stored,
                "final at {} while stored is {stored}",
                second.height
            );
            assert_offset(
                &nodes.verified(first.tx_id).await?,
                first,
                TxReceiptStatus::Final,
            );
            assert_offset(&got, second, TxReceiptStatus::Final);
            return Ok(());
        }
        assert_eq!(got.status(), TxReceiptStatus::Pending);
        if step < 30 {
            let b = nodes.genesis.mine_block().await?;
            nodes.peer.wait_until_height(b.height, WAIT_SECONDS).await?;
        }
    }
    eyre::bail!(
        "trusted receipt did not become final for height {}",
        second.height
    )
}

/// The proxy must consume `StatusFinal` and write `final`. Clearing the slot
/// afterwards must not be what makes an unsent rewrite look successful.
#[tokio::test]
async fn proxy_sends_the_armed_final_status() -> eyre::Result<()> {
    let receipt = TxReceipt {
        proof: irys_types::TxInclusionProof {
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
            header_proof: None,
        },
        status: TxReceiptStatus::Pending,
        chunk_range: None,
    };
    let body = serde_json::to_vec(&receipt)?;
    let (upstream, _up) = spawn_http_proxy(move |_, _| {
        let body = body.clone();
        async move { Ok((reqwest::StatusCode::OK, body)) }
    })
    .await?;
    let proxy = ReceiptProxy::start(upstream).await?;
    proxy.arm(ReceiptRewrite::StatusFinal);
    let got = IrysApiClient::default()
        .get_tx_receipt(proxy.addr, receipt.proof.tx_id, DataLedger::Submit)
        .await?
        .unwrap();
    proxy.assert_rewrite_sent();
    assert_eq!(
        (proxy.sent_receipt().status, got.status),
        (TxReceiptStatus::Final, TxReceiptStatus::Final)
    );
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
    // Depth 3 and migration 1 leave a block in the index before it is final.
    let config = receipt_config(Some(1), Some(3));
    let geometry = config.consensus_config().data_tree_geometry()?;
    let chunk_size = geometry.chunk_size();
    let (genesis, user) = start_genesis_with_user(config).await;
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

    let cs = usize::try_from(chunk_size).unwrap();
    let tx1 = genesis
        .create_signed_data_tx(&user, vec![1; 2 * cs])
        .await?;
    let tx2 = genesis
        .create_signed_data_tx(&user, vec![2; 2 * cs])
        .await?;
    let tx3 = genesis
        .create_signed_data_tx(&user, vec![3; 2 * cs])
        .await?;
    let sizes = HashMap::from([
        (tx1.header.id, tx1.header.data_size),
        (tx2.header.id, tx2.header.data_size),
        (tx3.header.id, tx3.header.data_size),
    ]);

    // First block: single two-chunk transaction starting at 0.
    let block1 = nodes.mine_posted(&[&tx1.header]).await?;
    eyre::ensure!(submit_ids(&block1)? == [tx1.header.id].as_slice());
    let first = expected_offset(&genesis, &block1, &tx1.header, &sizes, chunk_size)?;
    eyre::ensure!(first.range == (0..2));
    nodes.assert_pending_before_index(&first).await?;

    // Second block: two transactions so the later one has a sibling and nonzero parent total.
    let block2 = nodes.mine_posted(&[&tx2.header, &tx3.header]).await?;
    let ids = submit_ids(&block2)?;
    let (target, sibling_id) = match ids.last() {
        Some(id) if *id == tx2.header.id => (&tx2.header, tx3.header.id),
        Some(id) if *id == tx3.header.id => (&tx3.header, tx2.header.id),
        _ => eyre::bail!("second block does not end with a posted tx: {ids:?}"),
    };
    eyre::ensure!(ids.len() >= 2 && ids.contains(&sibling_id) && ids[0] != target.id);
    let second = expected_offset(&genesis, &block2, target, &sizes, chunk_size)?;
    eyre::ensure!(second.parent_total > 0 && second.range == (2..4));
    nodes.assert_pending_before_index(&second).await?;

    migration_during_one_fetch(&nodes, &second).await?;
    reject_bad_receipts(&nodes, &second, sibling_id).await?;
    wait_for_final_status(&nodes, &first, &second).await?;

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}
