//! The receipt client checks an untrusted node against one trusted node.

use super::tx_receipt::{
    WAIT_SECONDS, fetch_receipt, ledger_total, receipt_config, start_genesis_with_user,
};
use crate::utils::{IrysNodeTest, TimeMode};
use irys_api_client::{
    ApiClientExt as _, HttpTrustedChain, IrysApiClient, ReceiptClientError, TrustedChain as _,
    VerifiedReceipt,
};
use irys_chain::IrysNodeCtx;
use irys_data_tree::{TxRootError, TxRootVerifyError};
use irys_macros_diag_slow::diag_slow;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    DataLedger, DataTransactionHeader, H256, IrysBlockHeader, NodeConfig, TxReceipt,
    TxReceiptError, TxReceiptStatus, irys::IrysSigner,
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
    /// Flip one byte of the first chunk body this proxy returns.
    FlipChunkByte,
    /// Flip one byte of a chunk-range proof.
    DamageRangeProof,
    /// Return a proof whose range is not the range the client asked for.
    OtherRangeProof,
    /// Drop one byte from a chunk body.
    TruncateLastChunk,
    /// Answer 404 for this one chunk index.
    MissingChunk {
        index: u32,
    },
    /// Even chunk indexes are unpacked. Odd indexes are packed. Stays armed.
    ForceMixed {
        chain_id: u64,
        chunk_size: usize,
        iterations: u32,
    },
}

impl ReceiptRewrite {
    fn is_plain_receipt(&self) -> bool {
        !matches!(
            self,
            Self::FlipChunkByte
                | Self::TruncateLastChunk
                | Self::DamageRangeProof
                | Self::OtherRangeProof
                | Self::MissingChunk { .. }
                | Self::ForceMixed { .. }
        )
    }
}

fn flip_one_chunk_byte(body: &[u8]) -> eyre::Result<Vec<u8>> {
    let mut chunk: irys_types::ChunkFormat = serde_json::from_slice(body)?;
    let bytes = match &mut chunk {
        irys_types::ChunkFormat::Unpacked(chunk) => &mut chunk.bytes.0,
        irys_types::ChunkFormat::Packed(chunk) => &mut chunk.bytes.0,
    };
    let byte = bytes
        .first_mut()
        .ok_or_else(|| eyre::eyre!("chunk has no bytes"))?;
    *byte ^= 0xff;
    Ok(serde_json::to_vec(&chunk)?)
}

fn truncate_chunk_bytes(body: &[u8]) -> eyre::Result<Vec<u8>> {
    let mut chunk: irys_types::ChunkFormat = serde_json::from_slice(body)?;
    match &mut chunk {
        irys_types::ChunkFormat::Unpacked(chunk) => {
            eyre::ensure!(chunk.bytes.0.pop().is_some(), "chunk has no bytes");
        }
        // The packed tail is entropy padding. Drop the last data byte, not that tail.
        irys_types::ChunkFormat::Packed(chunk) => {
            eyre::ensure!(!chunk.bytes.0.is_empty(), "packed chunk has no bytes");
            let slot = chunk.bytes.0.len();
            let offset = usize::try_from(chunk.tx_offset.0).unwrap_or(usize::MAX);
            let start = offset.saturating_mul(slot);
            let data_size = usize::try_from(chunk.data_size).unwrap_or(usize::MAX);
            let prefix = data_size.saturating_sub(start).min(slot);
            chunk.bytes.0.truncate(prefix.saturating_sub(1));
        }
    }
    Ok(serde_json::to_vec(&chunk)?)
}

fn apply_rewrite(body: &[u8], rewrite: ReceiptRewrite) -> eyre::Result<Vec<u8>> {
    if matches!(rewrite, ReceiptRewrite::FlipChunkByte) {
        return flip_one_chunk_byte(body);
    }
    if matches!(rewrite, ReceiptRewrite::TruncateLastChunk) {
        return truncate_chunk_bytes(body);
    }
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
                ReceiptRewrite::DamageRangeProof => {
                    let proof = r
                        .chunk_range
                        .as_mut()
                        .ok_or_else(|| eyre::eyre!("ranged receipt has no chunk range proof"))?;
                    eyre::ensure!(!proof.proof.0.is_empty(), "range proof is empty");
                    proof.proof.0[0] ^= 0xff;
                }
                ReceiptRewrite::OtherRangeProof => {
                    eyre::bail!("an other-range proof is fetched upstream, not relabeled");
                }
                ReceiptRewrite::FlipChunkByte | ReceiptRewrite::TruncateLastChunk => {
                    eyre::bail!("chunk body rewrite is handled above");
                }
                ReceiptRewrite::MissingChunk { .. } | ReceiptRewrite::ForceMixed { .. } => {
                    eyre::bail!("this rewrite is handled by the proxy");
                }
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
    /// Every path the client requested, before any upstream rewrite.
    paths: Arc<Mutex<Vec<String>>>,
    /// Wire `type` of each 200 chunk body, by chunk index.
    chunk_formats: Arc<Mutex<HashMap<u32, String>>>,
    _task: AbortOnDrop<()>,
}

impl ReceiptProxy {
    async fn start(upstream: SocketAddr) -> eyre::Result<Self> {
        let state = Arc::new(Mutex::new((None, None)));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let chunk_formats = Arc::new(Mutex::new(HashMap::new()));
        let st = Arc::clone(&state);
        let paths_task = Arc::clone(&paths);
        let formats_task = Arc::clone(&chunk_formats);
        let (addr, _task) = spawn_http_proxy(move |target, http| {
            let st = Arc::clone(&st);
            let paths = Arc::clone(&paths_task);
            let chunk_formats = Arc::clone(&formats_task);
            async move {
                paths.lock().expect("proxy paths").push(target.clone());
                let is_chunk = target.contains("/chunk/");
                let is_receipt = target.contains("/receipt");
                let is_ranged_receipt = is_receipt && target.contains("chunk_start=");

                // Decide upstream target or immediate 404 under the lock.
                let fetch_target = {
                    let mut guard = st.lock().expect("proxy lock");
                    match guard.0.as_ref() {
                        Some(ReceiptRewrite::MissingChunk { index })
                            if is_chunk && chunk_index(&target) == Some(*index) =>
                        {
                            guard.0.take();
                            guard.1 = Some(Vec::new());
                            return Ok((reqwest::StatusCode::NOT_FOUND, Vec::new()));
                        }
                        // Fetch a real proof for another range. Relabeling the bounds keeps
                        // the original proof bytes, so a range check can fail before those
                        // bytes matter.
                        Some(ReceiptRewrite::OtherRangeProof) if is_ranged_receipt => {
                            other_range_target(&target).unwrap_or_else(|| target.clone())
                        }
                        _ => target.clone(),
                    }
                };
                let resp = http
                    .get(format!("http://{upstream}{fetch_target}"))
                    .send()
                    .await?;
                let (status, mut body) = (resp.status(), resp.bytes().await?.to_vec());

                let action = {
                    let mut guard = st.lock().expect("proxy lock");
                    match guard.0.as_ref() {
                        Some(&ReceiptRewrite::ForceMixed {
                            chain_id,
                            chunk_size,
                            iterations,
                        }) if is_chunk && status.is_success() => Some(ReceiptRewrite::ForceMixed {
                            chain_id,
                            chunk_size,
                            iterations,
                        }),
                        Some(ReceiptRewrite::OtherRangeProof)
                            if fetch_target != target && status.is_success() =>
                        {
                            guard.0.take();
                            guard.1 = Some(body.clone());
                            None
                        }
                        Some(ReceiptRewrite::FlipChunkByte | ReceiptRewrite::TruncateLastChunk)
                            if is_chunk && status.is_success() =>
                        {
                            guard.0.take()
                        }
                        Some(ReceiptRewrite::DamageRangeProof)
                            if is_ranged_receipt && status.is_success() =>
                        {
                            guard.0.take()
                        }
                        Some(rw) if is_receipt && status.is_success() && rw.is_plain_receipt() => {
                            guard.0.take()
                        }
                        _ => None,
                    }
                };

                match action {
                    Some(ReceiptRewrite::ForceMixed {
                        chain_id,
                        chunk_size,
                        iterations,
                    }) => {
                        let index = chunk_index(&target).unwrap_or(0);
                        body = force_chunk_format(&body, index, chain_id, chunk_size, iterations)?;
                        st.lock().expect("proxy lock").1 = Some(body.clone());
                    }
                    Some(rewrite) => {
                        body = apply_rewrite(&body, rewrite)?;
                        st.lock().expect("proxy lock").1 = Some(body.clone());
                    }
                    None => {}
                }
                record_written_chunk(&chunk_formats, &target, status.as_u16(), &body);
                Ok((status, body))
            }
        })
        .await?;
        Ok(Self {
            addr,
            state,
            paths,
            chunk_formats,
            _task,
        })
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

    fn paths(&self) -> Vec<String> {
        self.paths.lock().expect("proxy paths").clone()
    }

    fn chunk_formats(&self) -> HashMap<u32, String> {
        self.chunk_formats.lock().expect("chunk formats").clone()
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

/// A different nonempty range. `0..1` unless that is the request, then `1..2`.
fn other_range_target(target: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(&format!("http://localhost{target}")).ok()?;
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let start: u32 = pairs
        .iter()
        .find(|(k, _)| k == "chunk_start")?
        .1
        .parse()
        .ok()?;
    pairs
        .iter()
        .find(|(k, _)| k == "chunk_end")?
        .1
        .parse::<u32>()
        .ok()?;
    let (new_start, new_end) = if start == 0 { ("1", "2") } else { ("0", "1") };
    {
        let mut q = url.query_pairs_mut();
        q.clear();
        for (k, v) in pairs {
            let val = match k.as_str() {
                "chunk_start" => new_start,
                "chunk_end" => new_end,
                _ => v.as_str(),
            };
            q.append_pair(&k, val);
        }
    }
    Some(
        url.query()
            .map_or_else(|| url.path().to_string(), |q| format!("{}?{q}", url.path())),
    )
}

/// Remember the wire `type` of a chunk body the proxy actually writes.
fn record_written_chunk(
    formats: &Mutex<HashMap<u32, String>>,
    target: &str,
    status: u16,
    body: &[u8],
) {
    if status != 200 || !target.contains("/chunk/") {
        return;
    }
    let Ok(chunk) = serde_json::from_slice::<irys_types::ChunkFormat>(body) else {
        return;
    };
    let kind = match chunk {
        irys_types::ChunkFormat::Packed(_) => "packed",
        irys_types::ChunkFormat::Unpacked(_) => "unpacked",
    };
    let Some(index) = chunk_index(target) else {
        return;
    };
    formats
        .lock()
        .expect("chunk formats")
        .insert(index, kind.to_owned());
}

fn chunk_index(target: &str) -> Option<u32> {
    target
        .split('?')
        .next()?
        .trim_end_matches('/')
        .rsplit('/')
        .next()?
        .parse()
        .ok()
}

fn force_chunk_format(
    body: &[u8],
    index: u32,
    chain_id: u64,
    chunk_size: usize,
    iterations: u32,
) -> eyre::Result<Vec<u8>> {
    let chunk: irys_types::ChunkFormat = serde_json::from_slice(body)?;
    let want_packed = index % 2 == 1;
    let next = match (want_packed, chunk) {
        (false, irys_types::ChunkFormat::Unpacked(chunk)) => {
            irys_types::ChunkFormat::Unpacked(chunk)
        }
        (false, irys_types::ChunkFormat::Packed(packed)) => {
            irys_types::ChunkFormat::Unpacked(irys_packing::unpack(&packed, chunk_size, chain_id)?)
        }
        (true, irys_types::ChunkFormat::Packed(packed)) => irys_types::ChunkFormat::Packed(packed),
        (true, irys_types::ChunkFormat::Unpacked(unpacked)) => irys_types::ChunkFormat::Packed(
            pack_unpacked(unpacked, chain_id, chunk_size, iterations)?,
        ),
    };
    Ok(serde_json::to_vec(&next)?)
}

fn pack_unpacked(
    unpacked: irys_types::UnpackedChunk,
    chain_id: u64,
    chunk_size: usize,
    iterations: u32,
) -> eyre::Result<irys_types::PackedChunk> {
    let packing = irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations };
    let address = irys_types::IrysAddress::repeat_byte(0xab);
    let partition_hash = H256::repeat_byte(0xcd);
    let mut entropy = Vec::new();
    irys_packing::compute_entropy(
        packing,
        address,
        3,
        partition_hash,
        chunk_size,
        &mut entropy,
        chain_id,
    );
    let packed = irys_packing::packing_xor_vec_u8(entropy, &unpacked.bytes.0)?;
    Ok(irys_types::PackedChunk {
        data_root: unpacked.data_root,
        data_size: unpacked.data_size,
        data_path: unpacked.data_path,
        bytes: irys_types::Base64(packed),
        packing_address: address,
        partition_offset: irys_types::storage::PartitionChunkOffset(3),
        tx_offset: unpacked.tx_offset,
        partition_hash,
        packing,
    })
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

struct MigratedTx {
    genesis: IrysNodeTest<IrysNodeCtx>,
    peer: IrysNodeTest<IrysNodeCtx>,
    client: IrysApiClient,
    data: Vec<u8>,
    tx_id: H256,
    data_root: irys_types::DataRoot,
    chunk_size: u64,
}

impl MigratedTx {
    async fn stop(self) {
        self.peer.stop().await;
        self.genesis.stop().await;
    }
}

/// Post one unaligned transaction, store its chunks, and mine until both
/// ledger blocks are in the block index.
async fn migrate_unaligned_tx() -> eyre::Result<MigratedTx> {
    let config = receipt_config(Some(1), None);
    let chunk_len = usize::try_from(config.consensus_config().data_tree_geometry()?.chunk_size())?;
    let data: Vec<u8> = (0..(2 * chunk_len + 13))
        .map(|index| u8::try_from(index % 251).expect("byte"))
        .collect();
    migrate_data(config, data, WAIT_SECONDS).await
}

async fn verified_range(
    migrated: &MigratedTx,
    trust: SocketAddr,
    start: u64,
    len: u64,
) -> Result<irys_api_client::VerifiedDataRange, ReceiptClientError> {
    let trusted = HttpTrustedChain::new(migrated.client.clone(), trust);
    migrated
        .client
        .fetch_verified_chunk_range(
            migrated.genesis.get_peer_addr(),
            &trusted,
            migrated.tx_id,
            DataLedger::Publish,
            start,
            len,
        )
        .await
}

async fn assert_range(
    migrated: &MigratedTx,
    start: u64,
    len: u64,
    chunks: std::ops::Range<u64>,
) -> eyre::Result<()> {
    let from = usize::try_from(start)?;
    let to = usize::try_from(start + len)?;
    for trust in [
        migrated.genesis.get_peer_addr(),
        migrated.peer.get_peer_addr(),
    ] {
        let got = verified_range(migrated, trust, start, len)
            .await
            .map_err(|error| eyre::eyre!("chunk range {start}+{len} failed: {error}"))?;
        assert_eq!(got.byte_start(), start);
        assert_eq!(got.bytes(), &migrated.data[from..to]);
        assert_eq!(got.chunk_range(), chunks);
        assert_eq!(got.receipt().tx_id(), migrated.tx_id);
        assert_eq!(got.receipt().data_root(), migrated.data_root);
        assert_eq!(
            got.receipt().data_size(),
            u64::try_from(migrated.data.len()).expect("len")
        );
        assert_eq!(got.receipt().ledger_id(), DataLedger::Publish.get_id());
    }
    Ok(())
}

async fn assert_chunk_tamper(
    migrated: &MigratedTx,
    proxy: &ReceiptProxy,
    rewrite: ReceiptRewrite,
    start: u64,
    len: u64,
) -> eyre::Result<String> {
    proxy.arm(rewrite);
    let trusted = HttpTrustedChain::new(migrated.client.clone(), migrated.peer.get_peer_addr());
    let got = migrated
        .client
        .fetch_verified_chunk_range(
            proxy.addr,
            &trusted,
            migrated.tx_id,
            DataLedger::Publish,
            start,
            len,
        )
        .await;
    proxy.assert_rewrite_sent();
    match got {
        Err(ReceiptClientError::ChunkVerify(error)) => Ok(error.to_string()),
        other => eyre::bail!("expected a chunk verification error, got {other:?}"),
    }
}

/// Consolidated E2E verification over one migrated unaligned transaction:
/// verified Publish receipts and byte ranges (single-chunk, spanning, tail,
/// full-tx, nested), plus proxy-injected tamper, missing-chunk, and
/// mixed-format faults.
#[test_log::test(tokio::test)]
async fn slow_heavy_migrated_tx_chunk_ranges_and_faults() -> eyre::Result<()> {
    initialize_tracing();
    let migrated = migrate_unaligned_tx().await?;
    let len = u64::try_from(migrated.data.len())?;
    let start = migrated.chunk_size - 12;

    // 1. Publish receipt after migration (against both genesis and peer trust).
    for trust in [
        migrated.genesis.get_peer_addr(),
        migrated.peer.get_peer_addr(),
    ] {
        let trusted = HttpTrustedChain::new(migrated.client.clone(), trust);
        let got = migrated
            .client
            .fetch_verified_tx_receipt(
                migrated.genesis.get_peer_addr(),
                &trusted,
                migrated.tx_id,
                DataLedger::Publish,
            )
            .await?;
        assert_eq!(got.tx_id(), migrated.tx_id);
        assert_eq!(got.ledger_id(), DataLedger::Publish.get_id());
        assert_eq!(got.data_root(), migrated.data_root);
        assert_eq!(got.data_size(), len);
        assert_eq!(got.block_chunk_range(), 0..3);
    }

    // 2. Verified byte ranges: inside one chunk, spanning two chunks, last
    // chunk, whole tx, and nested inner range.
    for (r_start, r_len, chunks) in [
        (4, 10, 0..1),
        (start, 20, 0..2),
        (len - 7, 7, 2..3),
        (0, len, 0..3),
        (start + 4, 8, 0..1),
    ] {
        assert_range(&migrated, r_start, r_len, chunks).await?;
    }

    // 3. Proxy-injected tamper & fault scenarios against the same migrated tx.
    let proxy = ReceiptProxy::start(migrated.genesis.get_peer_addr()).await?;
    let trusted = HttpTrustedChain::new(migrated.client.clone(), migrated.peer.get_peer_addr());
    let fetch_proxy = |r_start, r_len| {
        migrated.client.fetch_verified_chunk_range(
            proxy.addr,
            &trusted,
            migrated.tx_id,
            DataLedger::Publish,
            r_start,
            r_len,
        )
    };

    // Flipped chunk byte and damaged range proof fail.
    for rewrite in [
        ReceiptRewrite::FlipChunkByte,
        ReceiptRewrite::DamageRangeProof,
    ] {
        assert_chunk_tamper(&migrated, &proxy, rewrite, 4, 10).await?;
    }

    // Other-range proof fails before any chunk GET.
    let before = proxy.paths().len();
    proxy.arm(ReceiptRewrite::OtherRangeProof);
    let got = fetch_proxy(len - 7, 7).await;
    proxy.assert_rewrite_sent();
    let paths = &proxy.paths()[before..];
    assert_eq!(
        paths.iter().filter(|p| p.contains("/chunk/")).count(),
        0,
        "{paths:?}"
    );
    match got {
        Err(ReceiptClientError::ChunkVerify(error)) => {
            let text = error.to_string();
            eyre::ensure!(text.contains("chunk range proof covers"), "{text}");
        }
        other => eyre::bail!("expected a range mismatch, got {other:?}"),
    }

    // Short last chunk fails on length, not root mismatch.
    let text = assert_chunk_tamper(
        &migrated,
        &proxy,
        ReceiptRewrite::TruncateLastChunk,
        len - 7,
        7,
    )
    .await?;
    eyre::ensure!(
        text.contains("does not prove data size") || text.contains("length"),
        "{text}"
    );
    eyre::ensure!(!text.contains("do not match"), "{text}");

    // Missing chunk is Incomplete.
    proxy.arm(ReceiptRewrite::MissingChunk { index: 1 });
    let two_chunks = migrated.chunk_size * 2;
    let got = fetch_proxy(0, two_chunks).await;
    proxy.assert_rewrite_sent();
    assert!(
        matches!(got, Err(ReceiptClientError::Incomplete(_))),
        "a missing chunk must not return a prefix: {got:?}"
    );

    // Mixed unpacked/packed bodies match.
    let consensus = migrated.genesis.cfg.consensus_config();
    let before = proxy.paths().len();
    proxy.arm(ReceiptRewrite::ForceMixed {
        chain_id: consensus.chain_id,
        chunk_size: usize::try_from(migrated.chunk_size)?,
        iterations: consensus.entropy_packing_iterations,
    });
    let got = fetch_proxy(0, two_chunks).await.map_err(range_error)?;
    proxy.clear();
    let end = usize::try_from(two_chunks)?;
    assert_eq!(got.bytes(), &migrated.data[..end]);
    // Break: one wire type for every chunk, or no record of the written body.
    let formats = proxy.chunk_formats();
    assert_eq!(
        formats.get(&0).map(String::as_str),
        Some("unpacked"),
        "{formats:?}"
    );
    assert_eq!(
        formats.get(&1).map(String::as_str),
        Some("packed"),
        "{formats:?}"
    );
    assert!(
        proxy.paths()[before..]
            .iter()
            .any(|path| path.contains("format=prefer-unpacked")),
        "{:?}",
        &proxy.paths()[before..]
    );

    migrated.stop().await;
    Ok(())
}

fn fixture_config(chunk_size: u64, segments: u32, partition_chunks: u64) -> NodeConfig {
    NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.chunk_size = chunk_size;
            consensus.segments_per_chunk = segments;
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.num_chunks_in_partition = partition_chunks;
            consensus.num_chunks_in_recall_range = 8;
            consensus.block_migration_depth = 1;
            consensus.entropy_packing_iterations = 1;
            if let Some(fission) = consensus.hardforks.fission.as_mut() {
                fission.entropy_packing_iterations = 1;
            }
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
            consensus.hardforks.cascade = None;
            consensus.match_fission_geometry();
        })
        .with_genesis_peer_discovery_timeout(1000)
}

/// Post `data` as one transaction and mine until both ledger blocks are indexed.
async fn migrate_data(
    mut config: NodeConfig,
    data: Vec<u8>,
    packing_wait: usize,
) -> eyre::Result<MigratedTx> {
    let geometry = config.consensus_config().data_tree_geometry()?;
    let chunk_size = geometry.chunk_size();
    let user = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&user]);

    let genesis = IrysNodeTest::new_genesis(config)
        .with_time_mode(TimeMode::Accelerated)
        .start_and_wait_for_packing("GENESIS", packing_wait)
        .await;
    let peer = IrysNodeTest::new(genesis.testing_peer())
        .start_with_name("PEER")
        .await;

    let tx = genesis.create_signed_data_tx(&user, data.clone()).await?;
    let tx_id = tx.header.id;
    let data_root = tx.header.data_root;
    genesis.post_data_tx_raw(&tx.header).await;
    let client = IrysApiClient::default();
    let submit = genesis
        .future_or_mine_on_timeout(
            genesis.wait_for_block_containing_tx(tx_id, DataLedger::Submit, WAIT_SECONDS),
            Duration::from_secs(5),
        )
        .await??;
    client.upload_chunks(genesis.get_peer_addr(), &tx).await?;
    genesis
        .wait_for_ingress_proofs(vec![tx_id], WAIT_SECONDS)
        .await?;
    let publish = genesis
        .future_or_mine_on_timeout(
            genesis.wait_for_block_containing_tx(tx_id, DataLedger::Publish, WAIT_SECONDS),
            Duration::from_secs(5),
        )
        .await??;
    let confirmation = genesis.mine_block().await?;
    peer.wait_until_height(confirmation.height, WAIT_SECONDS)
        .await?;
    genesis
        .wait_for_block_in_index(submit.height, false, WAIT_SECONDS)
        .await?;
    genesis
        .wait_for_block_in_index(publish.height, false, WAIT_SECONDS)
        .await?;
    peer.wait_for_block_in_index(publish.height, false, WAIT_SECONDS)
        .await?;

    Ok(MigratedTx {
        genesis,
        peer,
        client,
        data,
        tx_id,
        data_root,
        chunk_size,
    })
}

fn range_error(error: ReceiptClientError) -> eyre::Report {
    eyre::eyre!("{error:#}")
}

#[derive(serde::Deserialize)]
struct FixtureRanges {
    blob_sha256: String,
    ranges: Vec<FixtureRange>,
}

#[derive(serde::Deserialize)]
struct FixtureRange {
    name: String,
    start: u64,
    len: u64,
    sha256: String,
}

async fn assert_fixture_ranges(
    chunk_size: u64,
    segments: u32,
    partition_chunks: u64,
    blob: &'static [u8],
    ranges_json: &str,
) -> eyre::Result<()> {
    let file: FixtureRanges = serde_json::from_str(ranges_json)?;
    let blob_hash = hex::encode(irys_types::hash_sha256(blob));
    assert_eq!(blob_hash, file.blob_sha256);
    let migrated = migrate_data(
        fixture_config(chunk_size, segments, partition_chunks),
        blob.to_vec(),
        120,
    )
    .await?;
    // Wait on the serving node (outside the recording proxy) until storage
    // migration has indexed the path windows needed for ranges that exceed
    // the chunk-cache fallback limit, failing immediately on non-Incomplete errors.
    let trusted = HttpTrustedChain::new(migrated.client.clone(), migrated.peer.get_peer_addr());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(WAIT_SECONDS as u64);
    for range in &file.ranges {
        let chunks = irys_api_client::chunk_range_for_bytes(
            range.start,
            range.len,
            chunk_size,
            u64::try_from(blob.len())?,
        )?;
        if chunks.end - chunks.start <= u64::from(irys_domain::MAX_CACHED_CHUNK_RECEIPT_CHUNKS) {
            continue;
        }
        loop {
            match migrated
                .client
                .fetch_verified_chunk_range(
                    migrated.genesis.get_peer_addr(),
                    &trusted,
                    migrated.tx_id,
                    DataLedger::Publish,
                    range.start,
                    range.len,
                )
                .await
            {
                Ok(_) => break,
                Err(ReceiptClientError::Incomplete(err)) => {
                    if tokio::time::Instant::now() >= deadline {
                        eyre::bail!(
                            "serving node did not index path windows for {} within {WAIT_SECONDS}s: {err}",
                            range.name
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(other) => return Err(range_error(other)),
            }
        }
    }

    let proxy = ReceiptProxy::start(migrated.genesis.get_peer_addr()).await?;
    for range in &file.ranges {
        let before = proxy.paths().len();
        let got = migrated
            .client
            .fetch_verified_chunk_range(
                proxy.addr,
                &trusted,
                migrated.tx_id,
                DataLedger::Publish,
                range.start,
                range.len,
            )
            .await
            .map_err(range_error)?;
        let got_hash = hex::encode(irys_types::hash_sha256(got.bytes()));
        assert_eq!(got_hash, range.sha256, "{}", range.name);
        let block_hash = got.receipt().block_hash();
        let header = migrated.genesis.get_block_by_hash(&block_hash)?;
        let indexed = migrated
            .genesis
            .get_block_by_height_from_index(header.height, false)?;
        assert_eq!(indexed.block_hash(), block_hash, "{}", range.name);
        if chunk_size == 32 && range.name == "inner_bundle" {
            let proofs = proxy.paths()[before..]
                .iter()
                .filter(|path| path.contains("chunk_start="))
                .count();
            assert!(
                proofs > 1,
                "the inner range uses more than one proof window: {:?}",
                &proxy.paths()[before..]
            );
        }
    }
    migrated.stop().await;
    Ok(())
}

#[test_log::test(tokio::test)]
async fn slow_heavy_fixture_chunk_262144_ranges_match() -> eyre::Result<()> {
    initialize_tracing();
    assert_fixture_ranges(
        262_144,
        64,
        16,
        include_bytes!("../../fixtures/e2e-receipt/chunk-262144-seg-64/blob.bin"),
        include_str!("../../fixtures/e2e-receipt/chunk-262144-seg-64/ranges.json"),
    )
    .await
}

#[test_log::test(tokio::test)]
async fn slow_heavy_fixture_chunk_32_ranges_match() -> eyre::Result<()> {
    initialize_tracing();
    assert_fixture_ranges(
        32,
        4,
        320,
        include_bytes!("../../fixtures/e2e-receipt/chunk-32-seg-4/blob.bin"),
        include_str!("../../fixtures/e2e-receipt/chunk-32-seg-4/ranges.json"),
    )
    .await
}
