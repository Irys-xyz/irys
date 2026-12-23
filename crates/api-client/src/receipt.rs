//! Fetch a transaction receipt from one node and check it against another.
//!
//! The server is untrusted. The [`TrustedChain`] supplies the geometry, the
//! canonical block, and that node's own receipt. Finality comes from the
//! trusted receipt: the node reads its stored finalized height before it
//! looks up the inclusion. A caller never receives a receipt that skipped
//! those checks.

use crate::{ApiClient as _, ApiClientExt as _, IrysApiClient, Method};
use eyre::eyre;
use irys_types::canonical::Canonical;
use irys_types::data_tree::Geometry;
use irys_types::partition_packing::PartitionPacking;
use irys_types::{
    BlockIndexItem, BlockIndexQuery, ChunkFormat, ConsensusConfig, DataLedger, H256,
    IrysBlockHeader, LedgerIndexItem, TxChunkOffset, TxReceipt, TxReceiptError, TxReceiptStatus,
    TxRootAnchor, VerifiedTxReceipt, verify_chunk_range_proof, verify_tx_receipt,
    verify_tx_receipt_against_anchor, verify_tx_receipt_with_header_proof,
};
use std::fmt;
use std::net::SocketAddr;

/// Chain data the caller trusts.
///
/// The HTTP implementation reads one node. A later quorum can implement the
/// same methods.
#[async_trait::async_trait]
pub trait TrustedChain: Send + Sync {
    /// One read of the trusted consensus values (geometry, chain id, and
    /// optional packed-chunk support).
    async fn consensus(&self) -> Result<TrustedConsensus, ReceiptClientError>;

    /// Data-tree geometry from the trusted consensus config.
    async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
        Ok(self.consensus().await?.geometry)
    }

    /// Chain id from the trusted consensus config.
    async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
        Ok(self.consensus().await?.chain_id)
    }

    /// Canonical view of `block_hash` for `ledger`.
    ///
    /// `Ok(None)` means the hash is not on the trusted canonical chain.
    async fn canonical_block(
        &self,
        block_hash: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError>;

    /// Light canonical view of `block_hash` for `ledger` when the receipt
    /// carries a version 2 [`irys_types::BlockHeaderProof`].
    ///
    /// Implementations that track trusted canonical block hashes without
    /// fetching full headers can override this to return
    /// `Ok(Some(TrustedCanonicalBlock::HeaderProof { block_hash }))`.
    /// The default delegates to [`Self::canonical_block`].
    async fn canonical_block_for_header_proof(
        &self,
        block_hash: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
        self.canonical_block(block_hash, ledger).await
    }

    /// Receipt the trusted node serves for this transaction and ledger.
    ///
    /// `Ok(None)` means that node has no canonical inclusion. The node's route
    /// reads the stored finalized height before the lookup, so `status` cannot
    /// run ahead of the height that node has stored.
    async fn trusted_receipt(
        &self,
        tx_id: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedReceipt>, ReceiptClientError>;
}

/// Geometry and chain id from one trusted read, plus packed-chunk support when
/// the source has it.
#[derive(Clone, Debug)]
pub struct TrustedConsensus {
    pub geometry: Geometry,
    /// Used when verifying a live version 2 header or unpacking a packed chunk.
    pub chain_id: u64,
    /// Set when this source can check a packed body. Absent means a packed
    /// body is [`ReceiptClientError::MissingTrustedData`].
    pub packing: Option<TrustedPacking>,
}

/// Packing counts for one packed body.
///
/// The list is the legacy count plus a distinct Fission count from the same
/// trusted config. The configured maximum iteration count is the bound.
#[derive(Clone, Debug)]
pub struct TrustedPacking {
    pub packings: Vec<PartitionPacking>,
}

/// Block hash and finality from the trusted node's receipt route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustedReceipt {
    pub block_hash: H256,
    pub status: TxReceiptStatus,
}

/// One canonical block, either migrated or still in the live tree.
#[derive(Clone, Debug)]
pub enum TrustedCanonicalBlock {
    /// The block is in the trusted block index.
    Indexed { height: u64, anchor: TxRootAnchor },
    /// The block is canonical and not yet in the block index.
    ///
    /// Height is `header.height`. A second height field could disagree with
    /// the header the signature check binds. The header is boxed because a
    /// full block carries the PoA chunk.
    Live { header: Box<IrysBlockHeader> },
    /// Only the canonical block hash is trusted, without fetching the full
    /// block header or parent ledger total.
    ///
    /// The caller's trusted `block_hash` must already be canonical for this
    /// `chain_id`. Requires a version 2 receipt with `header_proof` present;
    /// `previous_total_chunks` is derived from `total_chunks - total_width`
    /// where `total_width` is opened from the Merkle sum tree `tx_path`.
    HeaderProof { block_hash: H256 },
}

/// Receipt values that passed the trusted check, plus finality from that chain.
///
/// The checked values and the status stay private. A caller reads them through
/// the getters and cannot replace a value the verifier bound.
///
/// ```compile_fail
/// use irys_api_client::VerifiedReceipt;
/// fn peek(receipt: &VerifiedReceipt) -> irys_types::TxReceiptStatus {
///     receipt.status
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedReceipt {
    verified: VerifiedTxReceipt,
    /// Final only when the trusted receipt names this block and says final.
    ///
    /// This is not the `status` field from the serving node.
    status: TxReceiptStatus,
}

impl VerifiedReceipt {
    pub fn block_hash(&self) -> H256 {
        self.verified.block_hash()
    }

    pub fn ledger_id(&self) -> u32 {
        self.verified.ledger_id()
    }

    pub fn tx_id(&self) -> H256 {
        self.verified.tx_id()
    }

    pub fn data_root(&self) -> irys_types::DataRoot {
        self.verified.data_root()
    }

    pub fn data_size(&self) -> u64 {
        self.verified.data_size()
    }

    pub fn prefix_size(&self) -> u64 {
        self.verified.prefix_size()
    }

    pub fn metadata_format(&self) -> u8 {
        self.verified.metadata_format()
    }

    pub fn block_chunk_range(&self) -> std::ops::Range<u64> {
        self.verified.block_chunk_range()
    }

    pub fn ledger_chunk_offset(&self) -> u64 {
        self.verified.ledger_chunk_offset()
    }

    /// Finality from the trusted node's receipt, not from the serving node.
    ///
    /// `Pending` means the proof was valid against the trusted chain when it
    /// was read, and that node has not confirmed the transaction as final in
    /// that block. The gap can be temporary: the inclusion is not seen yet,
    /// or a reorg is in progress.
    pub fn status(&self) -> TxReceiptStatus {
        self.status
    }
}

/// Verified bytes for one requested range, plus the receipt they were checked against.
///
/// The fields stay private. A caller reads them through the getters and cannot
/// replace a value the chunk checks bound.
///
/// ```compile_fail
/// use irys_api_client::VerifiedDataRange;
/// fn peek(range: &VerifiedDataRange) -> u64 {
///     range.byte_start
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedDataRange {
    byte_start: u64,
    bytes: Vec<u8>,
    receipt: VerifiedReceipt,
    chunk_range: std::ops::Range<u64>,
}

impl VerifiedDataRange {
    /// First byte of the request. The same value the caller passed.
    pub fn byte_start(&self) -> u64 {
        self.byte_start
    }

    /// Verified bytes for `[byte_start, byte_start + len)`.
    ///
    /// Bytes outside that range are dropped after the chunk check, not before.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Receipt the chunk roots were opened against.
    pub fn receipt(&self) -> &VerifiedReceipt {
        &self.receipt
    }

    /// Half-open chunk indexes that cover the request.
    pub fn chunk_range(&self) -> std::ops::Range<u64> {
        self.chunk_range.clone()
    }
}

/// A byte range cannot be mapped onto chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteRangeError {
    /// `byte_len` is 0.
    Empty,
    /// `byte_start + byte_len` overflows, or a chunk index does not fit `u32`.
    Overflow,
    /// The range ends past `data_size`.
    PastEnd,
    /// `chunk_size` is 0. Division would panic.
    ChunkSizeZero,
}

impl fmt::Display for ByteRangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "byte range is empty"),
            Self::Overflow => write!(formatter, "byte range overflows"),
            Self::PastEnd => write!(formatter, "byte range passes the data size"),
            Self::ChunkSizeZero => write!(formatter, "chunk size is zero"),
        }
    }
}

impl std::error::Error for ByteRangeError {}

/// The receipt could not be fetched or could not be checked.
#[derive(Debug)]
pub enum ReceiptClientError {
    /// The serving node could not be asked, or it rejected the request.
    Fetch(eyre::Report),
    /// The serving node has no receipt for this transaction and ledger.
    NotFound,
    /// The receipt does not bind to the trusted chain data.
    Verify(TxReceiptError),
    /// The receipt names a block that is not canonical on the trusted node.
    BlockNotCanonical { block_hash: H256 },
    /// The trusted node did not return a value the check needs.
    MissingTrustedData(eyre::Report),
    /// The byte range cannot be mapped onto chunks.
    InvalidByteRange(ByteRangeError),
    /// A chunk proof, a chunk root, or a chunk body did not match the verified transaction.
    ChunkVerify(eyre::Report),
    /// The node stopped before the range was complete. Try another node or a shorter range.
    Incomplete(eyre::Report),
}

impl fmt::Display for ReceiptClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => {
                write!(formatter, "cannot fetch the transaction receipt: {error}")
            }
            Self::NotFound => write!(formatter, "the transaction receipt was not found"),
            Self::Verify(error) => write!(formatter, "{error}"),
            Self::BlockNotCanonical { block_hash } => {
                write!(
                    formatter,
                    "block {block_hash} is not on the trusted canonical chain"
                )
            }
            Self::MissingTrustedData(error) => {
                write!(formatter, "trusted chain data is missing: {error}")
            }
            Self::InvalidByteRange(error) => write!(formatter, "{error}"),
            Self::ChunkVerify(error) => {
                write!(formatter, "chunk range verification failed: {error}")
            }
            Self::Incomplete(error) => write!(
                formatter,
                "chunk range is incomplete, try another node or a shorter range: {error}"
            ),
        }
    }
}

impl std::error::Error for ReceiptClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch(error) | Self::MissingTrustedData(error) => Some(error.as_ref()),
            Self::Verify(error) => Some(error),
            Self::InvalidByteRange(error) => Some(error),
            Self::ChunkVerify(error) | Self::Incomplete(error) => Some(error.as_ref()),
            Self::NotFound | Self::BlockNotCanonical { .. } => None,
        }
    }
}

impl From<TxReceiptError> for ReceiptClientError {
    fn from(error: TxReceiptError) -> Self {
        Self::Verify(error)
    }
}

impl IrysApiClient {
    /// Fetch a receipt from `server` and check it against `trust`.
    ///
    /// Returns a verified receipt, or an error. It does not return an
    /// unchecked receipt. `status` comes from the trusted node's receipt,
    /// not from the server and not from a height derived here.
    pub async fn fetch_verified_tx_receipt(
        &self,
        server: SocketAddr,
        trust: &impl TrustedChain,
        tx_id: H256,
        ledger: DataLedger,
    ) -> Result<VerifiedReceipt, ReceiptClientError> {
        Ok(self
            .verified_tx_receipt(server, trust, tx_id, ledger)
            .await?
            .0)
    }

    async fn verified_tx_receipt(
        &self,
        server: SocketAddr,
        trust: &impl TrustedChain,
        tx_id: H256,
        ledger: DataLedger,
    ) -> Result<(VerifiedReceipt, TrustedConsensus), ReceiptClientError> {
        let _ = crate::receipt_ledger_name(ledger).map_err(ReceiptClientError::Fetch)?;

        let receipt = self
            .get_tx_receipt(server, tx_id, ledger)
            .await
            .map_err(ReceiptClientError::Fetch)?
            .ok_or(ReceiptClientError::NotFound)?;

        let canonical = if receipt.proof.header_proof.is_some() {
            trust
                .canonical_block_for_header_proof(receipt.proof.block_hash, ledger)
                .await?
        } else {
            trust
                .canonical_block(receipt.proof.block_hash, ledger)
                .await?
        };
        let Some(canonical) = canonical else {
            return Err(ReceiptClientError::BlockNotCanonical {
                block_hash: receipt.proof.block_hash,
            });
        };
        // After the canonical lookup. A 404, a 500, or a bad receipt body
        // returns before this read, so a config failure cannot mask them.
        let consensus = trust.consensus().await?;
        let geometry = &consensus.geometry;
        let verified = match canonical {
            TrustedCanonicalBlock::Indexed { anchor, .. } => {
                if anchor.ledger_id != u32::from(ledger) {
                    return Err(missing(eyre!(
                        "trusted anchor ledger {} is not the requested {ledger} ledger",
                        anchor.ledger_id
                    )));
                }
                verify_tx_receipt_against_anchor(tx_id, &receipt.proof, &anchor, geometry)?
            }
            TrustedCanonicalBlock::Live { header, .. } => verify_tx_receipt(
                tx_id,
                ledger,
                &receipt.proof,
                &header,
                consensus.chain_id,
                geometry,
            )?,
            TrustedCanonicalBlock::HeaderProof { block_hash } => {
                let header_proof = receipt
                    .proof
                    .header_proof
                    .as_ref()
                    .ok_or(TxReceiptError::Version2HeaderRequired)?;
                verify_tx_receipt_with_header_proof(
                    tx_id,
                    ledger,
                    &receipt.proof,
                    header_proof,
                    block_hash,
                    geometry,
                )?
            }
        };
        // Asked after the proof check. A reorg in between cannot turn the
        // orphan into Final: the trusted receipt names the block it stored.
        let status = status_from_trusted_receipt(
            verified.block_hash(),
            trust.trusted_receipt(tx_id, ledger).await?,
        )?;
        Ok((VerifiedReceipt { verified, status }, consensus))
    }
    /// Fetch a receipt from `server` and verify it against a trusted version 2
    /// block hash and static `geometry` using the receipt's `header_proof`
    /// (without fetching a full block header or parent ledger total).
    ///
    /// Returns a [`VerifiedTxReceipt`] on success, or an error. Does not query
    /// a trusted node for finality; callers that also need trusted finality
    /// should use [`Self::fetch_verified_tx_receipt`].
    pub async fn fetch_verified_tx_receipt_with_header_proof(
        &self,
        server: SocketAddr,
        tx_id: H256,
        ledger: DataLedger,
        trusted_block_hash: H256,
        geometry: &Geometry,
    ) -> Result<VerifiedTxReceipt, ReceiptClientError> {
        if !matches!(ledger, DataLedger::Submit | DataLedger::Publish) {
            return Err(ReceiptClientError::Fetch(eyre!(
                "transaction receipts support only Submit and Publish"
            )));
        }

        let receipt = self
            .get_tx_receipt(server, tx_id, ledger)
            .await
            .map_err(ReceiptClientError::Fetch)?
            .ok_or(ReceiptClientError::NotFound)?;

        let header_proof = receipt
            .proof
            .header_proof
            .as_ref()
            .ok_or(TxReceiptError::Version2HeaderRequired)?;

        verify_tx_receipt_with_header_proof(
            tx_id,
            ledger,
            &receipt.proof,
            header_proof,
            trusted_block_hash,
            geometry,
        )
        .map_err(ReceiptClientError::Verify)
    }

    /// Fetch `byte_len` bytes at `byte_start` and check them against `trust`.
    ///
    /// The receipt check is [`Self::fetch_verified_tx_receipt`]. Chunk roots come
    /// from that verified data root and data size. Chunk bytes are checked
    /// after that, including the length of the last chunk when the range
    /// includes it. Bytes outside the request are dropped after those checks.
    ///
    /// This is a bounded-slice API capped at [`MAX_VERIFIED_CHUNK_RANGE_BYTES`]
    /// (64 MiB) per call so a single request cannot trigger an unbounded memory
    /// allocation. Callers reading larger ranges should iterate in windows of at
    /// most [`MAX_VERIFIED_CHUNK_RANGE_BYTES`] bytes.
    pub async fn fetch_verified_chunk_range(
        &self,
        server: SocketAddr,
        trust: &impl TrustedChain,
        tx_id: H256,
        ledger: DataLedger,
        byte_start: u64,
        byte_len: u64,
    ) -> Result<VerifiedDataRange, ReceiptClientError> {
        let (verified, consensus) = self
            .verified_tx_receipt(server, trust, tx_id, ledger)
            .await?;
        let geometry = &consensus.geometry;
        let data_size = verified.data_size();
        let chunk_size = geometry.chunk_size();
        let range = chunk_range_for_bytes(byte_start, byte_len, chunk_size, data_size)
            .map_err(ReceiptClientError::InvalidByteRange)?;
        if byte_len > MAX_VERIFIED_CHUNK_RANGE_BYTES {
            return Err(ReceiptClientError::ChunkVerify(eyre!(
                "requested byte range length {byte_len} exceeds maximum {MAX_VERIFIED_CHUNK_RANGE_BYTES} bytes"
            )));
        }
        let start = u32::try_from(range.start)
            .map_err(|_| ReceiptClientError::InvalidByteRange(ByteRangeError::Overflow))?;
        let end = u32::try_from(range.end)
            .map_err(|_| ReceiptClientError::InvalidByteRange(ByteRangeError::Overflow))?;
        let chunk_count = geometry.chunk_count(data_size).map_err(|error| {
            ReceiptClientError::ChunkVerify(eyre!("verified data size has no chunk count: {error}"))
        })?;
        if end > chunk_count {
            return Err(ReceiptClientError::ChunkVerify(eyre!(
                "chunk range {start}..{end} passes the transaction chunk count {chunk_count}"
            )));
        }
        let roots =
            collect_chunk_roots(self, server, tx_id, ledger, &verified, geometry, start, end)
                .await?;
        let bytes = collect_range_bytes(
            self,
            server,
            &consensus,
            ledger,
            &verified,
            chunk_count,
            start..end,
            &roots,
            byte_start,
            byte_len,
        )
        .await?;
        Ok(VerifiedDataRange {
            byte_start,
            bytes,
            receipt: verified,
            chunk_range: range,
        })
    }
}

/// The receipt route accepts at most this many chunks in one proof.
const MAX_RECEIPT_CHUNK_SPAN: u32 = 256;

/// Maximum byte length accepted by [`IrysApiClient::fetch_verified_chunk_range`]
/// in a single call (64 MiB). Larger reads should chunk or stream in windows of
/// at most this many bytes.
pub const MAX_VERIFIED_CHUNK_RANGE_BYTES: u64 = 64 * 1024 * 1024;

/// Map `[byte_start, byte_start + byte_len)` onto chunk indexes.
///
/// The range does not have to start or end on a chunk boundary. The result is
/// half-open and covers every chunk the bytes touch. An empty length is
/// rejected before a zero chunk size.
pub fn chunk_range_for_bytes(
    byte_start: u64,
    byte_len: u64,
    chunk_size: u64,
    data_size: u64,
) -> Result<std::ops::Range<u64>, ByteRangeError> {
    if byte_len == 0 {
        return Err(ByteRangeError::Empty);
    }
    if chunk_size == 0 {
        return Err(ByteRangeError::ChunkSizeZero);
    }
    let end = byte_start
        .checked_add(byte_len)
        .ok_or(ByteRangeError::Overflow)?;
    if end > data_size {
        return Err(ByteRangeError::PastEnd);
    }
    let start_chunk = byte_start / chunk_size;
    let end_chunk = end.div_ceil(chunk_size);
    Ok(start_chunk..end_chunk)
}

fn envelope_error_code(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    value.get("code")?.as_str().map(str::to_owned)
}

/// Incomplete only for the two route error codes under their expected statuses.
/// The same code under another status, or inside a 200 body, stays a fetch error.
fn classify_ranged_http(status: crate::StatusCode, body: &[u8]) -> ReceiptClientError {
    let preview = std::str::from_utf8(body).unwrap_or("peer response is not valid utf-8");
    let report = eyre!("HTTP {status}: {}", crate::error_body_preview(preview));
    let code = envelope_error_code(body);
    let incomplete = (status == crate::StatusCode::SERVICE_UNAVAILABLE
        && code.as_deref() == Some(irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE))
        || (status == crate::StatusCode::BAD_REQUEST
            && code.as_deref() == Some(irys_api_server::error::CACHE_CHUNK_LIMIT_ERROR_CODE));
    if incomplete {
        ReceiptClientError::Incomplete(report)
    } else {
        ReceiptClientError::Fetch(report)
    }
}

async fn get_ranged_json<T: serde::de::DeserializeOwned>(
    client: &IrysApiClient,
    url: &crate::Url,
    cap: u64,
    on_not_found: impl FnOnce() -> ReceiptClientError,
) -> Result<T, ReceiptClientError> {
    let response = client
        .get_capped(url.as_str(), cap)
        .await
        .map_err(ReceiptClientError::Fetch)?;
    if response.status == crate::StatusCode::NOT_FOUND {
        return Err(on_not_found());
    }
    if response.status != crate::StatusCode::OK {
        return Err(classify_ranged_http(response.status, &response.body));
    }
    let text = std::str::from_utf8(&response.body)
        .map_err(|_| ReceiptClientError::Fetch(eyre!("peer response is not valid utf-8")))?;
    if text.trim().is_empty() {
        return Err(ReceiptClientError::Fetch(eyre!(
            "HTTP {}: empty body",
            response.status
        )));
    }
    serde_json::from_str(text).map_err(|_| {
        ReceiptClientError::Fetch(eyre!(
            "HTTP {}: {}",
            response.status,
            crate::error_body_preview(text)
        ))
    })
}

async fn get_chunk_range_receipt(
    client: &IrysApiClient,
    server: SocketAddr,
    tx_id: H256,
    ledger: DataLedger,
    chunk_start: u32,
    chunk_end: u32,
) -> Result<TxReceipt, ReceiptClientError> {
    let ledger_name = crate::receipt_ledger_name(ledger).map_err(ReceiptClientError::Fetch)?;
    let base = crate::peer_base_url(server).map_err(ReceiptClientError::Fetch)?;
    let mut url = crate::extend_url(&base, &["tx", &tx_id.to_string(), "receipt"])
        .map_err(ReceiptClientError::Fetch)?;
    url.query_pairs_mut()
        .append_pair("ledger", ledger_name)
        .append_pair("chunk_start", &chunk_start.to_string())
        .append_pair("chunk_end", &chunk_end.to_string());
    let cap = client
        .max_peer_response_bytes
        .min(crate::TX_RECEIPT_RESPONSE_CAP);
    get_ranged_json(client, &url, cap, || {
        ReceiptClientError::Fetch(eyre!("no chunk-range proof"))
    })
    .await
}

async fn collect_chunk_roots(
    client: &IrysApiClient,
    server: SocketAddr,
    tx_id: H256,
    ledger: DataLedger,
    verified: &VerifiedReceipt,
    geometry: &Geometry,
    start: u32,
    end: u32,
) -> Result<Vec<H256>, ReceiptClientError> {
    let mut roots = Vec::new();
    let mut cursor = start;
    while cursor < end {
        let window_end = cursor.saturating_add(MAX_RECEIPT_CHUNK_SPAN).min(end);
        let receipt =
            get_chunk_range_receipt(client, server, tx_id, ledger, cursor, window_end).await?;
        let proof = receipt.chunk_range.as_ref().ok_or_else(|| {
            ReceiptClientError::ChunkVerify(eyre!(
                "ranged receipt has no chunk range proof for {cursor}..{window_end}"
            ))
        })?;
        // The proof is opened under the verified receipt. Its own data root
        // and data size are not read.
        let opened =
            verify_chunk_range_proof(&verified.verified, proof, cursor, window_end, geometry)
                .map_err(|error| ReceiptClientError::ChunkVerify(eyre!(error)))?;
        let expected = usize::try_from(window_end - cursor).unwrap_or(usize::MAX);
        if opened.roots().len() != expected {
            return Err(ReceiptClientError::ChunkVerify(eyre!(
                "opened root count {} does not match {cursor}..{window_end}",
                opened.roots().len()
            )));
        }
        roots.extend_from_slice(opened.roots());
        cursor = window_end;
    }
    Ok(roots)
}

fn trusted_packings(config: &ConsensusConfig) -> Vec<PartitionPacking> {
    let legacy = PartitionPacking::legacy(config);
    let mut packings = vec![legacy];
    if let Some(fission) = config.hardforks.fission {
        let fission_packing = PartitionPacking::Sha256Matrix {
            iterations: fission.entropy_packing_iterations,
        };
        if fission_packing != legacy {
            packings.push(fission_packing);
        }
    }
    packings
}

fn check_tx_offset(index: u32, tx_offset: TxChunkOffset) -> Result<(), ReceiptClientError> {
    if u64::from(tx_offset.0) != u64::from(index) {
        return Err(ReceiptClientError::ChunkVerify(eyre!(
            "chunk {index} tx offset {} does not match the requested index",
            tx_offset.0
        )));
    }
    Ok(())
}

async fn chunk_body(
    format: ChunkFormat,
    index: u32,
    expected_len: u64,
    expected_usize: usize,
    chunk_size: usize,
    data_size: u64,
    consensus: &TrustedConsensus,
) -> Result<Vec<u8>, ReceiptClientError> {
    match format {
        ChunkFormat::Unpacked(chunk) => {
            check_tx_offset(index, chunk.tx_offset)?;
            Ok(chunk.bytes.0)
        }
        ChunkFormat::Packed(mut packed) => {
            // No packed support is missing trusted data, before the offset,
            // the length, membership, and unpack.
            let Some(trusted) = consensus.packing.as_ref() else {
                return Err(ReceiptClientError::MissingTrustedData(eyre!(
                    "trusted chain has no packed-chunk support"
                )));
            };
            // Reject a wrong offset before unpack. Unpack trims the last chunk
            // with `data_size`, so that size has to be the verified one.
            check_tx_offset(index, packed.tx_offset)?;
            // `unpack` hashes `packing.iterations` before it looks at the body.
            // A short body whose missing byte is 0 unpacks to the same plaintext.
            // The length check and the packing check both run before unpack.
            let packed_len = packed.bytes.0.len();
            if packed_len < expected_usize || packed_len > chunk_size {
                return Err(ReceiptClientError::ChunkVerify(eyre!(
                    "packed chunk {index} length {packed_len} is outside the verified chunk length {expected_len}..={chunk_size}"
                )));
            }
            // The configured maximum iteration count is the bound. This check
            // uses that list. It does not read epoch assignments.
            if !trusted.packings.contains(&packed.packing) {
                return Err(ReceiptClientError::ChunkVerify(eyre!(
                    "chunk {index} packing is not a packing from the trusted consensus config"
                )));
            }
            packed.data_size = data_size;
            let chain_id = consensus.chain_id;
            // The loop is serial. Unpack still leaves the async worker: the
            // hash cost belongs on the blocking pool.
            let unpacked = tokio::task::spawn_blocking(move || {
                irys_packing::unpack(&packed, chunk_size, chain_id)
            })
            .await
            .map_err(|error| {
                ReceiptClientError::ChunkVerify(eyre!(
                    "packed chunk {index} unpack task stopped: {error}"
                ))
            })?
            .map_err(|error| {
                ReceiptClientError::ChunkVerify(eyre!(
                    "packed chunk {index} did not unpack: {error}"
                ))
            })?;
            Ok(unpacked.bytes.0)
        }
    }
}

/// Chunk GET for a verified range. Asks for an unpacked copy first and
/// accepts a packed body. A 404 is incomplete: the range is not all present.
async fn get_range_chunk(
    client: &IrysApiClient,
    server: SocketAddr,
    ledger: DataLedger,
    commitment: irys_types::DataCommitment,
    offset: u32,
) -> Result<ChunkFormat, ReceiptClientError> {
    let base = crate::peer_base_url(server).map_err(ReceiptClientError::Fetch)?;
    let mut url = crate::extend_url(
        &base,
        &[
            "chunk",
            "data-commitment",
            &u32::from(ledger).to_string(),
            &commitment.to_string(),
            &offset.to_string(),
        ],
    )
    .map_err(ReceiptClientError::Fetch)?;
    url.query_pairs_mut()
        .append_pair("format", "prefer-unpacked");
    get_ranged_json(client, &url, client.max_peer_response_bytes, || {
        ReceiptClientError::Incomplete(eyre!("chunk {offset} was not found"))
    })
    .await
}

async fn collect_range_bytes(
    client: &IrysApiClient,
    server: SocketAddr,
    consensus: &TrustedConsensus,
    ledger: DataLedger,
    verified: &VerifiedReceipt,
    chunk_count: u32,
    chunk_range: std::ops::Range<u32>,
    roots: &[H256],
    byte_start: u64,
    byte_len: u64,
) -> Result<Vec<u8>, ReceiptClientError> {
    let geometry = &consensus.geometry;
    let chunk_size = geometry.chunk_size();
    let chunk_size_usize = usize::try_from(chunk_size)
        .map_err(|_| missing(eyre!("trusted chunk size does not fit usize")))?;
    if byte_len > MAX_VERIFIED_CHUNK_RANGE_BYTES {
        return Err(ReceiptClientError::ChunkVerify(eyre!(
            "requested byte range length {byte_len} exceeds maximum {MAX_VERIFIED_CHUNK_RANGE_BYTES} bytes"
        )));
    }
    let byte_len_usize = usize::try_from(byte_len).map_err(|_| {
        ReceiptClientError::ChunkVerify(eyre!("requested length does not fit in memory"))
    })?;
    // The commitment is derived from the verified root and size. The chunk
    // JSON does not choose it.
    let commitment = irys_types::data_tree::data_commitment(
        geometry,
        verified.data_root(),
        verified.data_size(),
    );
    let mut out = Vec::with_capacity(byte_len_usize);
    for (index, root) in chunk_range.zip(roots) {
        let expected_len = geometry
            .chunk_len(verified.data_size(), index)
            .map_err(|error| {
                ReceiptClientError::ChunkVerify(eyre!(
                    "chunk {index} has no verified length: {error}"
                ))
            })?;
        let expected_usize = usize::try_from(expected_len).map_err(|_| {
            ReceiptClientError::ChunkVerify(eyre!("chunk {index} length does not fit usize"))
        })?;
        let format = get_range_chunk(client, server, ledger, commitment, index).await?;
        let body = chunk_body(
            format,
            index,
            expected_len,
            expected_usize,
            chunk_size_usize,
            verified.data_size(),
            consensus,
        )
        .await?;
        // Spec §5 and §9: the last chunk's byte length proves the data size.
        // Check the length before the root. A body of another length can share
        // a root that no honest upload of this size has.
        if body.len() != expected_usize {
            if index + 1 == chunk_count {
                return Err(ReceiptClientError::ChunkVerify(eyre!(
                    "last chunk {index} length {} does not prove data size {}",
                    body.len(),
                    verified.data_size()
                )));
            }
            return Err(ReceiptClientError::ChunkVerify(eyre!(
                "chunk {index} length {} is not the verified chunk length {expected_len}",
                body.len()
            )));
        }
        let opened = irys_data_tree::chunk_root(geometry, &body).map_err(|error| {
            ReceiptClientError::ChunkVerify(eyre!("chunk {index} bytes are not a chunk: {error}"))
        })?;
        if H256(*opened.as_bytes()) != *root {
            return Err(ReceiptClientError::ChunkVerify(eyre!(
                "chunk {index} bytes do not match the verified chunk root"
            )));
        }
        let chunk_start = u64::from(index) * chunk_size;
        let from = byte_start.saturating_sub(chunk_start) as usize;
        let to = ((byte_start + byte_len).min(chunk_start + expected_len) - chunk_start) as usize;
        out.extend_from_slice(&body[from..to]);
    }
    if out.len() != byte_len_usize {
        return Err(ReceiptClientError::ChunkVerify(eyre!(
            "verified bytes are {} bytes, not the requested {byte_len}",
            out.len()
        )));
    }
    Ok(out)
}

/// Final only when the trusted receipt names `block_hash` and says final.
///
/// A different block hash is not canonical. No trusted receipt, or a pending
/// one for this block, stays pending. The proof was already valid against the
/// chain that was read. Absence can be temporary: the trusted node has not
/// seen the transaction in that block yet, or a reorg is in progress.
fn status_from_trusted_receipt(
    block_hash: H256,
    trusted: Option<TrustedReceipt>,
) -> Result<TxReceiptStatus, ReceiptClientError> {
    match trusted {
        Some(trusted) if trusted.block_hash != block_hash => {
            Err(ReceiptClientError::BlockNotCanonical { block_hash })
        }
        Some(trusted) if trusted.status == TxReceiptStatus::Final => Ok(TxReceiptStatus::Final),
        _ => Ok(TxReceiptStatus::Pending),
    }
}

/// Trust source that reads one node's public HTTP API.
#[derive(Clone, Debug)]
pub struct HttpTrustedChain {
    client: IrysApiClient,
    peer: SocketAddr,
}

impl HttpTrustedChain {
    /// `peer` is the API address of the trusted node.
    pub fn new(mut client: IrysApiClient, peer: SocketAddr) -> Self {
        // Trusted geometry, header, and block-index reads must not follow
        // redirects even when the caller replaced the public `client` field.
        client.client = client.receipt_client.clone();
        Self { client, peer }
    }

    async fn consensus_config(&self) -> Result<ConsensusConfig, ReceiptClientError> {
        self.client
            .make_request::<Canonical<ConsensusConfig>, ()>(
                self.peer,
                Method::GET,
                "/network/config",
                None,
            )
            .await
            .map_err(missing)?
            .map(|config| config.0)
            .ok_or_else(|| missing(eyre!("trusted node returned an empty consensus config")))
    }

    async fn header_by_hash(
        &self,
        block_hash: H256,
        with_poa: bool,
    ) -> Result<Option<IrysBlockHeader>, ReceiptClientError> {
        Ok(self
            .client
            .get_block_by_hash(self.peer, block_hash, with_poa)
            .await
            .map_err(missing)?
            .map(|block| block.irys))
    }

    async fn header_at_height(
        &self,
        height: u64,
    ) -> Result<Option<IrysBlockHeader>, ReceiptClientError> {
        Ok(self
            .client
            .get_block_by_height(self.peer, height, false)
            .await
            .map_err(missing)?
            .map(|block| block.irys))
    }

    async fn index_range(
        &self,
        height: u64,
        limit: usize,
    ) -> Result<Vec<BlockIndexItem>, ReceiptClientError> {
        let query_height = usize::try_from(height).map_err(|_| {
            missing(eyre!(
                "block height {height} does not fit in a block-index query"
            ))
        })?;
        self.client
            .get_block_index(
                self.peer,
                BlockIndexQuery {
                    height: query_height,
                    limit,
                },
            )
            .await
            .map_err(missing)
    }

    /// Look up the block-index entry at `header.height`.
    ///
    /// An empty page means this height is not indexed yet.
    async fn index_lookup(
        &self,
        header: &IrysBlockHeader,
        block_hash: H256,
        ledger: DataLedger,
    ) -> Result<IndexLookup, ReceiptClientError> {
        let items = self.index_range(header.height, 1).await?;
        let Some(child) = items.into_iter().next() else {
            return Ok(IndexLookup::Absent);
        };
        if child.block_hash != block_hash {
            return Ok(IndexLookup::Conflict);
        }
        let entry = index_ledger(&child, ledger)?;
        Ok(IndexLookup::Hit(TrustedCanonicalBlock::Indexed {
            height: header.height,
            anchor: TxRootAnchor {
                block_hash: child.block_hash,
                ledger_id: u32::from(ledger),
                tx_root: entry.tx_root,
                total_chunks: entry.total_chunks,
            },
        }))
    }
}

/// What the block index says about the header we already read.
enum IndexLookup {
    /// This height is not in the index yet. The live header path can run.
    Absent,
    /// The index has a row at this height, and it names another block.
    Conflict,
    Hit(TrustedCanonicalBlock),
}

#[async_trait::async_trait]
impl TrustedChain for HttpTrustedChain {
    async fn consensus(&self) -> Result<TrustedConsensus, ReceiptClientError> {
        let config = self.consensus_config().await?;
        let geometry = config
            .data_tree_geometry()
            .map_err(|error| missing(eyre!("trusted consensus geometry is invalid: {error}")))?;
        Ok(TrustedConsensus {
            geometry,
            chain_id: config.chain_id,
            packing: Some(TrustedPacking {
                packings: trusted_packings(&config),
            }),
        })
    }

    async fn canonical_block(
        &self,
        block_hash: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
        let Some(header) = self.header_by_hash(block_hash, false).await? else {
            return Ok(None);
        };
        if header.block_hash() != block_hash {
            return Err(missing(eyre!(
                "trusted header hash does not match the requested block"
            )));
        }
        // A hash hit followed by no height row is a lookup gap, not proof
        // that the block left the chain. A different hash at that height is.
        let Some(canonical) = self.header_at_height(header.height).await? else {
            return Err(missing(eyre!(
                "trusted node has block {block_hash} but no header at height {}",
                header.height
            )));
        };
        if canonical.block_hash() != block_hash {
            return Ok(None);
        }

        match self.index_lookup(&header, block_hash, ledger).await? {
            IndexLookup::Hit(indexed) => return Ok(Some(indexed)),
            // A different block already occupies this height. Do not verify
            // the replaced header as if it were still live.
            IndexLookup::Conflict => return Ok(None),
            IndexLookup::Absent => {}
        }

        // A version 1 header signs the PoA chunk, so the live path reads /full
        // and checks it is the same block. Version 2 leaves the chunk out of
        // the signing preimage, so the header already read is enough.
        let full_header = if matches!(header, IrysBlockHeader::V1(_)) {
            let Some(full_header) = self.header_by_hash(block_hash, true).await? else {
                return Err(missing(eyre!(
                    "trusted node no longer has live block {block_hash}"
                )));
            };
            if full_header.block_hash() != block_hash
                || full_header.height != header.height
                || full_header.previous_block_hash != header.previous_block_hash
            {
                return Err(missing(eyre!(
                    "trusted full header for {block_hash} does not match the header at its height"
                )));
            }
            full_header
        } else {
            header
        };
        ledger_total(&full_header, ledger)?;
        Ok(Some(TrustedCanonicalBlock::Live {
            header: Box::new(full_header),
        }))
    }

    async fn trusted_receipt(
        &self,
        tx_id: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
        let Some(receipt) = self
            .client
            .get_tx_receipt(self.peer, tx_id, ledger)
            .await
            .map_err(missing)?
        else {
            return Ok(None);
        };
        // The route fills both fields from the request. A reply that names
        // another transaction or ledger is not this inclusion.
        if receipt.proof.tx_id != tx_id || receipt.proof.ledger_id != u32::from(ledger) {
            return Err(missing(eyre!(
                "trusted receipt names tx {} ledger {} but the request was tx {tx_id} ledger {ledger}",
                receipt.proof.tx_id,
                receipt.proof.ledger_id
            )));
        }
        Ok(Some(TrustedReceipt {
            block_hash: receipt.proof.block_hash,
            status: receipt.status,
        }))
    }
}

fn index_ledger(
    item: &BlockIndexItem,
    ledger: DataLedger,
) -> Result<&LedgerIndexItem, ReceiptClientError> {
    item.ledgers
        .iter()
        .find(|entry| entry.ledger == ledger)
        .ok_or_else(|| {
            missing(eyre!(
                "trusted block index item {} has no {ledger} ledger",
                item.block_hash
            ))
        })
}

fn ledger_total(header: &IrysBlockHeader, ledger: DataLedger) -> Result<u64, ReceiptClientError> {
    header
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .map(|entry| entry.total_chunks)
        .ok_or_else(|| {
            missing(eyre!(
                "trusted block {} has no {ledger} ledger",
                header.block_hash()
            ))
        })
}

fn missing(error: eyre::Report) -> ReceiptClientError {
    ReceiptClientError::MissingTrustedData(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{CombinedBlockHeader, TxReceipt};
    use rstest::rstest;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn read_http_target(stream: &mut TcpStream) -> String {
        let _ = stream.set_nonblocking(false);
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (mut buf, mut tmp) = (Vec::new(), [0_u8; 2048]);
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("read request: {e}"),
            }
        }
        String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("")
            .to_string()
    }

    struct RecordedServer {
        addr: SocketAddr,
        paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl RecordedServer {
        fn addr(&self) -> SocketAddr {
            self.addr
        }

        fn shutdown(mut self) -> Vec<String> {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                h.join().expect("recorded server");
            }
            self.paths.lock().expect("paths").clone()
        }
    }

    impl Drop for RecordedServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn serve_recorded(respond: impl Fn(&str) -> (u16, Vec<u8>) + Send + 'static) -> RecordedServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let paths = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (rec, flag) = (Arc::clone(&paths), Arc::clone(&stop));
        listener.set_nonblocking(true).expect("nonblocking");
        let handle = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let target = read_http_target(&mut stream);
                        rec.lock().unwrap().push(target.clone());
                        let (status, body) = respond(&target);
                        let reason = if status == 200 { "OK" } else { "ERR" };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        // A client that timed out already closed the socket.
                        if stream.write_all(hdr.as_bytes()).is_err() {
                            continue;
                        }
                        let _ = stream.write_all(&body);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            }
        });
        RecordedServer {
            addr,
            paths,
            stop,
            handle: Some(handle),
        }
    }

    fn serve_one(status: u16, body: Vec<u8>) -> RecordedServer {
        serve_recorded(move |_| (status, body.clone()))
    }

    fn serve_json<T: serde::Serialize>(value: &T) -> RecordedServer {
        serve_one(200, serde_json::to_vec(value).expect("json"))
    }

    /// Last path segment, so `/block/11` does not match a hash that contains `11`.
    fn request_segment(target: &str) -> &str {
        target
            .split('?')
            .next()
            .unwrap_or(target)
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
    }

    fn query_usize(target: &str, key: &str) -> Option<usize> {
        target.split_once('?')?.1.split('&').find_map(|p| {
            let (k, v) = p.split_once('=')?;
            (k == key).then(|| v.parse().ok()).flatten()
        })
    }

    fn receipt_fixture(
        ledger: DataLedger,
        geometry: Geometry,
        prefix_size: u64,
        height: u64,
    ) -> (TxReceipt, TrustedCanonicalBlock, H256) {
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x01);
        tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x07));
        tx.data_size = geometry.chunk_size();
        tx.prefix_size = prefix_size;
        tx.metadata_format = 1;
        let ledger_id = u32::from(ledger);
        let (tx_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .unwrap();
        let block_hash = H256::repeat_byte(0x44);
        let receipt = TxReceipt {
            proof: irys_types::TxInclusionProof {
                block_hash,
                ledger_id,
                tx_id: tx.id,
                leaf_index: 0,
                leaf_count: 1,
                data_root: tx.data_root,
                data_size: tx.data_size,
                prefix_size: tx.prefix_size,
                metadata_format: tx.metadata_format,
                tx_path: irys_types::Base64(proofs[0].proof.clone()),
                header_proof: None,
            },
            status: TxReceiptStatus::Pending,
            chunk_range: None,
        };
        let canonical = TrustedCanonicalBlock::Indexed {
            height,
            anchor: TxRootAnchor {
                block_hash,
                ledger_id,
                tx_root,
                total_chunks: 1,
            },
        };
        (receipt, canonical, tx_root)
    }

    fn header_json(
        v2: bool,
        height: u64,
        hash: H256,
        prev: H256,
        submit_total: Option<u64>,
    ) -> Vec<u8> {
        let mut h = IrysBlockHeader::new_mock_header();
        h.height = height;
        h.block_hash = hash;
        h.previous_block_hash = prev;
        if let Some(total) = submit_total {
            h.data_ledgers
                .iter_mut()
                .find(|e| e.ledger_id == u32::from(DataLedger::Submit))
                .unwrap()
                .total_chunks = total;
        }
        if v2 {
            let IrysBlockHeader::V1(inner) = h else {
                panic!("expected V1")
            };
            h = IrysBlockHeader::V2(inner);
        }
        serde_json::to_vec(&CombinedBlockHeader {
            irys: h,
            execution: Default::default(),
        })
        .unwrap()
    }

    fn index_item(
        block_hash: H256,
        ledger: DataLedger,
        tx_root: H256,
        total_chunks: u64,
    ) -> BlockIndexItem {
        BlockIndexItem {
            block_hash,
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks,
                tx_root,
                ledger,
            }],
        }
    }

    enum MockTrust {
        Scripted {
            block_hash: H256,
            canonical: TrustedCanonicalBlock,
            trusted_block_hash: Option<H256>,
            trusted_status: TxReceiptStatus,
        },
        MustNotBeCalled,
        Failing,
    }

    #[async_trait::async_trait]
    impl TrustedChain for MockTrust {
        async fn consensus(&self) -> Result<TrustedConsensus, ReceiptClientError> {
            match self {
                Self::MustNotBeCalled => panic!("transport error must not read trusted consensus"),
                Self::Scripted { .. } | Self::Failing => Ok(TrustedConsensus {
                    geometry: Geometry::MAINNET,
                    chain_id: ConsensusConfig::testing().chain_id,
                    packing: None,
                }),
            }
        }

        async fn canonical_block(
            &self,
            hash: H256,
            _: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            match self {
                Self::MustNotBeCalled => panic!("transport error must not read trusted chain"),
                Self::Failing => Err(missing(eyre!("trusted block route returned 500"))),
                Self::Scripted {
                    block_hash,
                    canonical,
                    ..
                } => Ok((hash == *block_hash).then(|| canonical.clone())),
            }
        }

        async fn trusted_receipt(
            &self,
            _: H256,
            _: DataLedger,
        ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
            match self {
                Self::MustNotBeCalled => panic!("transport error must not read trusted receipt"),
                Self::Failing => Err(missing(eyre!("trusted receipt route returned 500"))),
                Self::Scripted {
                    trusted_block_hash,
                    trusted_status,
                    ..
                } => Ok(trusted_block_hash.map(|block_hash| TrustedReceipt {
                    block_hash,
                    status: *trusted_status,
                })),
            }
        }
    }

    #[tokio::test]
    async fn http_trust_geometry_and_trusted_receipt_validation() {
        let config = ConsensusConfig::testing();
        let cfg_srv = serve_json(&Canonical(config.clone()));
        assert_eq!(
            HttpTrustedChain::new(IrysApiClient::default(), cfg_srv.addr())
                .geometry()
                .await
                .unwrap(),
            config.data_tree_geometry().unwrap()
        );
        assert_eq!(cfg_srv.shutdown().len(), 1);

        let (receipt, _, _) = receipt_fixture(DataLedger::Submit, Geometry::MAINNET, 32, 11);
        let srv = serve_json(&receipt);
        let trusted = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
            .trusted_receipt(receipt.proof.tx_id, DataLedger::Submit)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (trusted.block_hash, trusted.status),
            (receipt.proof.block_hash, TxReceiptStatus::Pending)
        );
        srv.shutdown();

        for mutate in [
            |r: &mut TxReceipt| r.proof.tx_id = H256::repeat_byte(0x02),
            |r: &mut TxReceipt| r.proof.ledger_id = DataLedger::Publish.get_id(),
        ] {
            let mut tampered = receipt.clone();
            mutate(&mut tampered);
            let srv = serve_json(&tampered);
            let got = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
                .trusted_receipt(receipt.proof.tx_id, DataLedger::Submit)
                .await;
            srv.shutdown();
            assert!(matches!(
                got,
                Err(ReceiptClientError::MissingTrustedData(_))
            ));
        }
    }

    #[tokio::test]
    async fn scripted_trust_verification_finality_and_transport_errors() {
        use DataLedger::{Publish as P, Submit as S};
        use TxReceiptStatus::{Final as Fin, Pending as Pend};
        enum Exp {
            Ok(TxReceiptStatus),
            NotCanonical,
            Missing,
        }

        let h44 = Some(H256::repeat_byte(0x44));
        let cases = [
            // Reorg between canonical read and finality read -> not canonical.
            (
                "reorg",
                S,
                S,
                8,
                false,
                Some(H256::repeat_byte(0x99)),
                Fin,
                Exp::NotCanonical,
            ),
            // Leading height must not override pending trusted receipt.
            ("pending", S, S, 11, false, h44, Pend, Exp::Ok(Pend)),
            // Missing trusted receipt stays pending even if unused status is Final.
            ("missing_trusted", S, S, 8, false, None, Fin, Exp::Ok(Pend)),
            // Already-final trusted receipt stays final.
            ("final", S, S, 8, false, h44, Fin, Exp::Ok(Fin)),
            // Publish anchor must not satisfy Submit request.
            ("ledger_mismatch", P, S, 8, false, h44, Fin, Exp::Missing),
            // Unseen block is not canonical.
            ("unseen_block", S, S, 8, true, h44, Fin, Exp::NotCanonical),
            // Publish receipt verifies against Publish anchor.
            ("publish_ok", P, P, 8, false, h44, Fin, Exp::Ok(Fin)),
        ];
        for (label, fix_l, req_l, height, hide, trusted_hash, trusted_status, expect) in cases {
            let (receipt, canonical, _) = receipt_fixture(fix_l, Geometry::MAINNET, 32, height);
            let trust = MockTrust::Scripted {
                block_hash: if hide {
                    H256::repeat_byte(0x11)
                } else {
                    receipt.proof.block_hash
                },
                canonical,
                trusted_block_hash: trusted_hash,
                trusted_status,
            };
            let srv = serve_json(&receipt);
            let got = IrysApiClient::default()
                .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.proof.tx_id, req_l)
                .await;
            srv.shutdown();
            match expect {
                Exp::Ok(st) => {
                    let v = got.expect(label);
                    assert_eq!(
                        (v.status(), v.block_hash(), v.tx_id(), v.ledger_id()),
                        (
                            st,
                            receipt.proof.block_hash,
                            receipt.proof.tx_id,
                            u32::from(req_l)
                        ),
                        "{label}"
                    );
                }
                Exp::NotCanonical => assert!(
                    matches!(got, Err(ReceiptClientError::BlockNotCanonical { block_hash }) if block_hash == receipt.proof.block_hash),
                    "{label}: {got:?}"
                ),
                Exp::Missing => assert!(
                    matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
                    "{label}: {got:?}"
                ),
            }
        }

        // Untrusted server transport errors never consult the trust source.
        let (receipt, _, _) = receipt_fixture(S, Geometry::MAINNET, 32, 3);
        for (status, body, expect_fetch) in [
            (404_u16, b"no such tx".as_slice(), false),
            (500, b"db down", true),
            (200, b"{", true),
            (200, b" \n", true),
        ] {
            let srv = serve_one(status, body.to_vec());
            let got = IrysApiClient::default()
                .fetch_verified_tx_receipt(
                    srv.addr(),
                    &MockTrust::MustNotBeCalled,
                    receipt.proof.tx_id,
                    S,
                )
                .await;
            srv.shutdown();
            if expect_fetch {
                assert!(
                    matches!(got, Err(ReceiptClientError::Fetch(_))),
                    "{status}: {got:?}"
                );
            } else {
                assert!(matches!(got, Err(ReceiptClientError::NotFound)), "{got:?}");
            }
        }

        // Trusted chain failure is classified as MissingTrustedData.
        let srv = serve_json(&receipt);
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &MockTrust::Failing, receipt.proof.tx_id, S)
            .await;
        srv.shutdown();
        assert!(matches!(
            got,
            Err(ReceiptClientError::MissingTrustedData(_))
        ));
    }

    fn serve_index_chain(
        height: u64,
        hash: H256,
        prev: H256,
        idx_hash: H256,
        pt: u64,
        ct: u64,
    ) -> RecordedServer {
        let child_hdr = header_json(false, height, hash, prev, None);
        let parent_hdr = header_json(
            false,
            height.saturating_sub(1),
            prev,
            H256::repeat_byte(0x10),
            None,
        );
        let parent_item = index_item(prev, DataLedger::Submit, H256::repeat_byte(0x22), pt);
        let child_item = index_item(idx_hash, DataLedger::Submit, H256::repeat_byte(0x22), ct);
        let (h_str, p_str) = (hash.to_string(), prev.to_string());
        serve_recorded(move |target| {
            if target.contains("block-index") {
                let ch = usize::try_from(height).unwrap();
                let items: Vec<&BlockIndexItem> =
                    match (query_usize(target, "height"), query_usize(target, "limit")) {
                        (Some(h), Some(1)) if h == ch => vec![&child_item],
                        (Some(h), Some(1)) if height > 0 && h + 1 == ch => vec![&parent_item],
                        (Some(h), Some(2)) if height > 0 && h + 1 == ch => {
                            vec![&parent_item, &child_item]
                        }
                        _ => vec![],
                    };
                return (200, serde_json::to_vec(&items).unwrap());
            }
            if target.contains("/full") {
                return (200, child_hdr.clone());
            }
            let seg = request_segment(target);
            if seg == height.to_string() || seg == h_str {
                return (200, child_hdr.clone());
            }
            if height > 0 && (seg == (height - 1).to_string() || seg == p_str) {
                return (200, parent_hdr.clone());
            }
            (404, Vec::new())
        })
    }

    #[tokio::test]
    async fn http_canonical_block_index_conflicts_and_window_fetch() {
        let (hash, prev, other) = (
            H256::repeat_byte(0x44),
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x55),
        );

        // Conflicting index row (height 5 and height 0) returns Ok(None) and never fetches /full.
        for (height, pt, ct) in [(5, 9, 10), (0, 0, 1)] {
            let srv = serve_index_chain(height, hash, prev, other, pt, ct);
            let got = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
                .canonical_block(hash, DataLedger::Submit)
                .await;
            let paths = srv.shutdown();
            assert!(
                matches!(got, Ok(None)) && paths.iter().all(|p| !p.contains("/full")),
                "h={height}: {got:?}"
            );
        }

        // Indexed lookup fetches only the child row at height=5&limit=1 (no parent needed).
        let srv = serve_index_chain(5, hash, prev, hash, 9, 10);
        let got = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
            .canonical_block(hash, DataLedger::Submit)
            .await
            .unwrap();
        let idx_paths: Vec<_> = srv
            .shutdown()
            .into_iter()
            .filter(|p| p.contains("block-index"))
            .collect();
        assert_eq!(idx_paths, vec!["/v1/block-index?height=5&limit=1"]);
        match got {
            Some(TrustedCanonicalBlock::Indexed { height: 5, anchor }) => {
                assert_eq!(
                    (
                        anchor.block_hash,
                        anchor.ledger_id,
                        anchor.tx_root,
                        anchor.total_chunks,
                    ),
                    (
                        hash,
                        u32::from(DataLedger::Submit),
                        H256::repeat_byte(0x22),
                        10,
                    )
                );
            }
            other => panic!("expected indexed anchor, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_canonical_block_gaps_conflicts_and_live_header_paths() {
        let (child, parent) = (H256::repeat_byte(0x44), H256::repeat_byte(0x11));
        let child_v1 = header_json(false, 5, child, parent, Some(10));
        let child_v2 = header_json(true, 5, child, parent, Some(10));
        let parent_v1 = header_json(false, 4, parent, H256::repeat_byte(0x10), Some(9));
        let (c_str, p_str) = (child.to_string(), parent.to_string());

        let run = |index: (u16, Vec<u8>),
                   full: (u16, Vec<u8>),
                   b4: (u16, Vec<u8>),
                   b5: (u16, Vec<u8>),
                   by_c: (u16, Vec<u8>),
                   by_p: (u16, Vec<u8>)| {
            let (cs, ps) = (c_str.clone(), p_str.clone());
            let srv = serve_recorded(move |t| {
                let seg = request_segment(t);
                if t.contains("block-index") {
                    index.clone()
                } else if t.contains("/full") {
                    full.clone()
                } else if seg == "4" {
                    b4.clone()
                } else if seg == "5" {
                    b5.clone()
                } else if seg == cs {
                    by_c.clone()
                } else if seg == ps {
                    by_p.clone()
                } else {
                    (404, Vec::new())
                }
            });
            async move {
                let got = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
                    .canonical_block(child, DataLedger::Submit)
                    .await;
                (got, srv.shutdown())
            }
        };
        let (empty, nf) = ((200, b"[]".to_vec()), (404, Vec::new()));

        // 1. Known hash with missing height -> MissingTrustedData.
        let (got, _) = run(
            nf.clone(),
            nf.clone(),
            nf.clone(),
            nf.clone(),
            (200, child_v1.clone()),
            nf.clone(),
        )
        .await;
        assert!(matches!(
            got,
            Err(ReceiptClientError::MissingTrustedData(_))
        ));

        // 2. Height route naming another block -> Ok(None) without /full.
        let other = header_json(false, 5, H256::repeat_byte(0x55), parent, Some(1));
        let (got, paths) = run(
            nf.clone(),
            (200, child_v1.clone()),
            nf.clone(),
            (200, other),
            (200, child_v1.clone()),
            nf.clone(),
        )
        .await;
        assert!(matches!(got, Ok(None)) && paths.iter().all(|p| !p.contains("/full")));

        // 3. Empty trusted block body -> MissingTrustedData.
        let srv = serve_one(200, b" \n".to_vec());
        let got = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
            .canonical_block(child, DataLedger::Submit)
            .await;
        srv.shutdown();
        assert!(matches!(
            got,
            Err(ReceiptClientError::MissingTrustedData(_))
        ));

        // 4. block-index 404 or empty body -> MissingTrustedData.
        for idx in [nf.clone(), (200, b" \n".to_vec())] {
            let (got, _) = run(
                idx,
                (200, child_v1.clone()),
                (200, parent_v1.clone()),
                (200, child_v1.clone()),
                (200, child_v1.clone()),
                nf.clone(),
            )
            .await;
            assert!(matches!(
                got,
                Err(ReceiptClientError::MissingTrustedData(_))
            ));
        }

        // 5. Live V1 header resolves without fetching parent.
        let (got, _) = run(
            empty.clone(),
            (200, child_v1.clone()),
            nf.clone(),
            (200, child_v1.clone()),
            (200, child_v1.clone()),
            nf.clone(),
        )
        .await;
        match got.unwrap() {
            Some(TrustedCanonicalBlock::Live { header }) => {
                assert_eq!((header.height, header.block_hash()), (5, child));
            }
            other => panic!("expected live V1 child, got {other:?}"),
        }

        // 6. Live V2 header is reused without calling /full (even when /full is 404).
        let (got, paths) = run(
            empty.clone(),
            nf.clone(),
            nf.clone(),
            (200, child_v2.clone()),
            (200, child_v2),
            nf.clone(),
        )
        .await;
        match got.unwrap() {
            Some(TrustedCanonicalBlock::Live { header }) => {
                assert!(matches!(header.as_ref(), IrysBlockHeader::V2(_)));
                assert_eq!(header.block_hash(), child);
            }
            other => panic!("V2 live header not reused: {other:?}"),
        }
        assert!(paths.iter().all(|p| !p.contains("/full")));

        // 7. V1 /full header with mismatched parent -> MissingTrustedData.
        let bad_full = header_json(false, 5, child, H256::repeat_byte(0x22), Some(10));
        let (got, _) = run(
            empty,
            (200, bad_full),
            (200, parent_v1),
            (200, child_v1.clone()),
            (200, child_v1),
            nf,
        )
        .await;
        assert!(matches!(
            got,
            Err(ReceiptClientError::MissingTrustedData(_))
        ));
    }

    #[tokio::test]
    async fn failed_proof_reads_config_once_and_skips_trusted_receipt() {
        let (receipt, _, _) = receipt_fixture(DataLedger::Submit, Geometry::MAINNET, 32, 8);
        let (hash, prev) = (receipt.proof.block_hash, H256::repeat_byte(0x11));
        let child_hdr = header_json(false, 8, hash, prev, None);
        let parent_hdr = header_json(false, 7, prev, H256::repeat_byte(0x10), None);
        let index = serde_json::to_vec(&vec![index_item(
            hash,
            DataLedger::Submit,
            H256::repeat_byte(0x22),
            1,
        )])
        .unwrap();
        let config = serde_json::to_vec(&Canonical(ConsensusConfig::testing())).unwrap();
        let h_str = hash.to_string();
        let trusted_srv = serve_recorded(move |t| {
            if t.contains("/network/config") {
                (200, config.clone())
            } else if t.contains("block-index") {
                (200, index.clone())
            } else if t.contains("/block/7") {
                (200, parent_hdr.clone())
            } else if t.contains(&h_str) || t.contains("/block/8") {
                (200, child_hdr.clone())
            } else {
                (404, Vec::new())
            }
        });
        let serving = serve_json(&receipt);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trusted_srv.addr());
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(
                serving.addr(),
                &trust,
                receipt.proof.tx_id,
                DataLedger::Submit,
            )
            .await;
        serving.shutdown();
        let paths = trusted_srv.shutdown();
        assert!(matches!(got, Err(ReceiptClientError::Verify(_))), "{got:?}");
        assert_eq!(
            paths
                .iter()
                .filter(|p| p.contains("/network/config"))
                .count(),
            1
        );
        assert!(paths.iter().all(|p| request_segment(p) != "receipt"));
    }

    #[derive(Clone, Copy)]
    enum TrustedReply {
        Pending,
        Missing,
        Failed,
    }

    #[rstest]
    #[case::leading_tip(
        DataLedger::Submit,
        "submit",
        false,
        TrustedReply::Pending,
        Some(TxReceiptStatus::Pending)
    )]
    #[case::receding_tip(
        DataLedger::Submit,
        "submit",
        true,
        TrustedReply::Pending,
        Some(TxReceiptStatus::Pending)
    )]
    #[case::publish_404(
        DataLedger::Publish,
        "publish",
        false,
        TrustedReply::Missing,
        Some(TxReceiptStatus::Pending)
    )]
    #[case::publish_500(DataLedger::Publish, "publish", false, TrustedReply::Failed, None)]
    #[tokio::test]
    async fn http_verified_fetch_against_index_tip_matrix(
        #[case] ledger: DataLedger,
        #[case] ledger_param: &str,
        #[case] recede: bool,
        #[case] reply: TrustedReply,
        #[case] expected: Option<TxReceiptStatus>,
    ) {
        let geometry = ConsensusConfig::testing().data_tree_geometry().unwrap();
        let (receipt, _, tx_root) = receipt_fixture(ledger, geometry, 0, 11);
        let prev = H256::repeat_byte(0x11);
        let child_hdr = header_json(false, 11, receipt.proof.block_hash, prev, None);
        let page = serde_json::to_vec(&vec![index_item(
            receipt.proof.block_hash,
            ledger,
            tx_root,
            1,
        )])
        .unwrap();
        let receipt_body = serde_json::to_vec(&receipt).unwrap();
        let h_str = receipt.proof.block_hash.to_string();
        let (cfg_n, info_n) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let trusted_srv = serve_recorded(move |target| {
            let seg = request_segment(target);
            if target.contains("/network/config") {
                let mut cfg = ConsensusConfig::testing();
                cfg.block_tree_depth = if recede && cfg_n.fetch_add(1, Ordering::SeqCst) > 0 {
                    20
                } else {
                    4
                };
                cfg.block_migration_depth = 1;
                return (200, serde_json::to_vec(&Canonical(cfg)).unwrap());
            }
            if seg == "info" {
                let tip = if recede && info_n.fetch_add(1, Ordering::SeqCst) > 0 {
                    8
                } else {
                    15
                };
                let info = irys_types::NodeInfo {
                    height: tip,
                    block_index_height: tip,
                    ..Default::default()
                };
                return (200, serde_json::to_vec(&info).unwrap());
            }
            if target.contains("block-index") {
                return if query_usize(target, "height") == Some(11)
                    && query_usize(target, "limit") == Some(1)
                {
                    (200, page.clone())
                } else {
                    (200, b"[]".to_vec())
                };
            }
            if seg == "receipt" {
                return match reply {
                    TrustedReply::Pending => (200, receipt_body.clone()),
                    TrustedReply::Missing => (404, Vec::new()),
                    TrustedReply::Failed => (500, b"db down".to_vec()),
                };
            }
            if seg == h_str || seg == "11" {
                return (200, child_hdr.clone());
            }
            (404, Vec::new())
        });
        let serving = serve_json(&receipt);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trusted_srv.addr());
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(serving.addr(), &trust, receipt.proof.tx_id, ledger)
            .await;
        let (serving_paths, trusted_paths) = (serving.shutdown(), trusted_srv.shutdown());

        match expected {
            Some(st) => assert_eq!(got.unwrap().status(), st),
            None => assert!(matches!(
                got,
                Err(ReceiptClientError::MissingTrustedData(_))
            )),
        }
        assert_eq!(
            trusted_paths
                .iter()
                .filter(|p| p.contains("/network/config"))
                .count(),
            1
        );
        assert!(trusted_paths.iter().all(|p| request_segment(p) != "info"));
        let expected_url = format!(
            "/v1/tx/{}/receipt?ledger={ledger_param}",
            receipt.proof.tx_id
        );
        for paths in [&serving_paths, &trusted_paths] {
            let receipts: Vec<_> = paths
                .iter()
                .filter(|p| request_segment(p) == "receipt")
                .collect();
            assert_eq!(receipts, vec![&expected_url], "{paths:?}");
        }
    }

    fn signed_receipt_fixture(v2: bool) -> (TxReceipt, IrysBlockHeader, Geometry, u64) {
        let config = ConsensusConfig::testing();
        let geometry = config.data_tree_geometry().expect("testing geometry");
        let previous_total_chunks = 5_u64;
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x0a);
        tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x0b));
        tx.data_size = geometry.chunk_size();
        tx.prefix_size = 16;
        tx.metadata_format = 1;
        let ledger = DataLedger::Submit;
        let ledger_id = u32::from(ledger);
        let (tx_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .expect("one-leaf tx root");

        let mut header = IrysBlockHeader::new_mock_header();
        header.data_ledgers = vec![irys_types::DataTransactionLedger {
            ledger_id,
            tx_root,
            tx_ids: irys_types::H256List(vec![tx.id]),
            total_chunks: previous_total_chunks + 1,
            ..Default::default()
        }];
        if v2 {
            let inner = match header {
                IrysBlockHeader::V1(inner) | IrysBlockHeader::V2(inner) => inner,
            };
            header = IrysBlockHeader::V2(inner);
        }
        let signer = irys_types::irys::IrysSigner::random_signer(&config);
        signer
            .sign_block_header(&mut header)
            .expect("sign block header");

        let header_proof = if v2 {
            Some(
                irys_types::BlockHeaderProof::from_header(&header, ledger, config.chain_id)
                    .expect("v2 block header proof"),
            )
        } else {
            None
        };
        let receipt = TxReceipt {
            proof: irys_types::TxInclusionProof {
                block_hash: header.block_hash(),
                ledger_id,
                tx_id: tx.id,
                leaf_index: 0,
                leaf_count: 1,
                data_root: tx.data_root,
                data_size: tx.data_size,
                prefix_size: tx.prefix_size,
                metadata_format: tx.metadata_format,
                tx_path: irys_types::Base64(proofs[0].proof.clone()),
                header_proof,
            },
            chunk_range: None,
            status: TxReceiptStatus::Pending,
        };
        (receipt, header, geometry, previous_total_chunks)
    }

    /// Trust source that supports light verification via `HeaderProof` for V2
    /// receipts and falls back to a full `Live` header for V1 receipts, while
    /// tracking which paths were invoked.
    struct LightCapableTrust {
        geometry: Geometry,
        chain_id: u64,
        header: IrysBlockHeader,
        full_header_calls: AtomicUsize,
        header_proof_calls: AtomicUsize,
        consensus_calls: AtomicUsize,
        trusted_receipt_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TrustedChain for LightCapableTrust {
        async fn consensus(&self) -> Result<TrustedConsensus, ReceiptClientError> {
            self.consensus_calls.fetch_add(1, Ordering::SeqCst);
            Ok(TrustedConsensus {
                geometry: self.geometry,
                chain_id: self.chain_id,
                packing: None,
            })
        }

        async fn canonical_block(
            &self,
            block_hash: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            self.full_header_calls.fetch_add(1, Ordering::SeqCst);
            if block_hash == self.header.block_hash() {
                Ok(Some(TrustedCanonicalBlock::Live {
                    header: Box::new(self.header.clone()),
                }))
            } else {
                Ok(None)
            }
        }

        async fn canonical_block_for_header_proof(
            &self,
            block_hash: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            self.header_proof_calls.fetch_add(1, Ordering::SeqCst);
            if block_hash == self.header.block_hash() {
                Ok(Some(TrustedCanonicalBlock::HeaderProof { block_hash }))
            } else {
                Ok(None)
            }
        }

        async fn trusted_receipt(
            &self,
            _tx_id: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
            self.trusted_receipt_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(TrustedReceipt {
                block_hash: self.header.block_hash(),
                status: TxReceiptStatus::Final,
            }))
        }
    }

    #[tokio::test]
    async fn v2_receipt_verifies_via_header_proof_without_fetching_full_header() {
        let (receipt, header, geometry, previous_total_chunks) = signed_receipt_fixture(true);
        let trust = LightCapableTrust {
            geometry,
            chain_id: ConsensusConfig::testing().chain_id,
            header,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            consensus_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_json(&receipt);
        let verified = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.proof.tx_id, DataLedger::Submit)
            .await
            .expect("v2 receipt verifies via header proof");
        srv.shutdown();

        assert_eq!(verified.block_hash(), receipt.proof.block_hash);
        assert_eq!(verified.tx_id(), receipt.proof.tx_id);
        assert_eq!(verified.ledger_chunk_offset(), previous_total_chunks);
        assert_eq!(verified.status(), TxReceiptStatus::Final);
        assert_eq!(trust.header_proof_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            trust.full_header_calls.load(Ordering::SeqCst),
            0,
            "V2 receipt with headerProof must not fetch full header"
        );
        assert_eq!(trust.consensus_calls.load(Ordering::SeqCst), 1);
        assert_eq!(trust.trusted_receipt_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn v1_receipt_falls_back_to_full_header_without_header_proof() {
        let (receipt, header, geometry, previous_total_chunks) = signed_receipt_fixture(false);
        assert!(receipt.proof.header_proof.is_none());
        let trust = LightCapableTrust {
            geometry,
            chain_id: ConsensusConfig::testing().chain_id,
            header,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            consensus_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_json(&receipt);
        let verified = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.proof.tx_id, DataLedger::Submit)
            .await
            .expect("v1 receipt falls back to full header");
        srv.shutdown();

        assert_eq!(verified.block_hash(), receipt.proof.block_hash);
        assert_eq!(verified.tx_id(), receipt.proof.tx_id);
        assert_eq!(verified.ledger_chunk_offset(), previous_total_chunks);
        assert_eq!(verified.status(), TxReceiptStatus::Final);
        assert_eq!(trust.header_proof_calls.load(Ordering::SeqCst), 0);
        assert_eq!(trust.full_header_calls.load(Ordering::SeqCst), 1);
        assert_eq!(trust.consensus_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn v1_receipt_against_header_proof_only_trust_is_rejected() {
        let (receipt, _, _, _) = signed_receipt_fixture(false);
        let trust = MockTrust::Scripted {
            block_hash: receipt.proof.block_hash,
            canonical: TrustedCanonicalBlock::HeaderProof {
                block_hash: receipt.proof.block_hash,
            },
            trusted_block_hash: Some(receipt.proof.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let srv = serve_json(&receipt);
        let result = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.proof.tx_id, DataLedger::Submit)
            .await;
        srv.shutdown();
        assert!(
            matches!(
                result,
                Err(ReceiptClientError::Verify(
                    TxReceiptError::Version2HeaderRequired
                ))
            ),
            "V1 receipt without headerProof must fail against HeaderProof-only trust: {result:?}"
        );
    }

    #[tokio::test]
    async fn tampered_header_proof_fails_without_querying_trusted_receipt() {
        let (mut receipt, header, geometry, _) = signed_receipt_fixture(true);
        receipt
            .proof
            .header_proof
            .as_mut()
            .expect("v2 header proof")
            .detail = H256::repeat_byte(0xff);
        let trust = LightCapableTrust {
            geometry,
            chain_id: ConsensusConfig::testing().chain_id,
            header,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            consensus_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_json(&receipt);
        let result = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.proof.tx_id, DataLedger::Submit)
            .await;
        srv.shutdown();
        assert!(
            matches!(
                result,
                Err(ReceiptClientError::Verify(
                    TxReceiptError::BlockHashMismatch
                ))
            ),
            "tampered header proof must fail with BlockHashMismatch: {result:?}"
        );
        assert_eq!(
            trust.trusted_receipt_calls.load(Ordering::SeqCst),
            0,
            "failed proof must not query trusted_receipt"
        );
    }

    #[tokio::test]
    async fn fetch_verified_tx_receipt_with_header_proof_verifies_v2_and_rejects_v1() {
        let (v2_receipt, _, geometry, previous_total_chunks) = signed_receipt_fixture(true);
        let srv = serve_json(&v2_receipt);
        let client = IrysApiClient::default();
        let verified = client
            .fetch_verified_tx_receipt_with_header_proof(
                srv.addr(),
                v2_receipt.proof.tx_id,
                DataLedger::Submit,
                v2_receipt.proof.block_hash,
                &geometry,
            )
            .await
            .expect("direct header-proof verification succeeds for V2");
        assert_eq!(verified.block_hash(), v2_receipt.proof.block_hash);
        assert_eq!(verified.tx_id(), v2_receipt.proof.tx_id);
        assert_eq!(verified.ledger_chunk_offset(), previous_total_chunks);

        let wrong_block_hash = H256::repeat_byte(0xee);
        assert_ne!(wrong_block_hash, v2_receipt.proof.block_hash);
        let hash_err = client
            .fetch_verified_tx_receipt_with_header_proof(
                srv.addr(),
                v2_receipt.proof.tx_id,
                DataLedger::Submit,
                wrong_block_hash,
                &geometry,
            )
            .await
            .expect_err("caller trusted block hash mismatch must fail");
        assert!(
            matches!(
                hash_err,
                ReceiptClientError::Verify(TxReceiptError::BlockHashMismatch)
            ),
            "expected BlockHashMismatch, got: {hash_err:?}"
        );

        let wrong_tx_id = H256::repeat_byte(0xdd);
        assert_ne!(wrong_tx_id, v2_receipt.proof.tx_id);
        let tx_err = client
            .fetch_verified_tx_receipt_with_header_proof(
                srv.addr(),
                wrong_tx_id,
                DataLedger::Submit,
                v2_receipt.proof.block_hash,
                &geometry,
            )
            .await
            .expect_err("requested tx_id mismatch must fail");
        assert!(
            matches!(
                tx_err,
                ReceiptClientError::Verify(TxReceiptError::TxIdMismatch { expected, actual })
                    if expected == wrong_tx_id && actual == v2_receipt.proof.tx_id
            ),
            "expected TxIdMismatch, got: {tx_err:?}"
        );
        srv.shutdown();

        let (v1_receipt, _, geometry, _) = signed_receipt_fixture(false);
        let srv = serve_json(&v1_receipt);
        let err = IrysApiClient::default()
            .fetch_verified_tx_receipt_with_header_proof(
                srv.addr(),
                v1_receipt.proof.tx_id,
                DataLedger::Submit,
                v1_receipt.proof.block_hash,
                &geometry,
            )
            .await
            .expect_err("V1 receipt has no header proof");
        srv.shutdown();
        assert!(
            matches!(
                err,
                ReceiptClientError::Verify(TxReceiptError::Version2HeaderRequired)
            ),
            "expected Version2HeaderRequired, got: {err:?}"
        );
    }

    /// Chain id the packed-chunk fixture is built with. Testing consensus uses it.
    const TEST_CHAIN_ID: u64 = 1270;

    fn independent_chunk_oracle(
        byte_start: u64,
        byte_len: u64,
        chunk_size: u64,
        data_size: u64,
    ) -> Option<std::ops::Range<u64>> {
        if byte_len == 0 || chunk_size == 0 {
            return None;
        }
        let end = byte_start.checked_add(byte_len)?;
        if end > data_size {
            return None;
        }
        // `ceil(data_size / chunk_size)`, or 0 when the transaction is empty.
        let chunk_count = data_size.div_ceil(chunk_size);
        let start_chunk = byte_start / chunk_size;
        let end_chunk = end.div_ceil(chunk_size).min(chunk_count);
        Some(start_chunk..end_chunk)
    }

    #[test]
    fn chunk_range_for_bytes_covers_alignment_and_rejection() {
        // Break: treating the byte range as already aligned, or accepting an
        // empty, overflowing, or past-the-end range. Chunk size 32, data 80:
        // three chunks, and the last chunk is 16 bytes.
        const CHUNK: u64 = 32;
        const SIZE: u64 = 80;
        for (start, len, want) in [
            (0, 32, 0..1),
            (4, 10, 0..1),
            (20, 20, 0..2),
            (60, 10, 1..3),
            (70, 10, 2..3),
            (0, 80, 0..3),
        ] {
            assert_eq!(
                chunk_range_for_bytes(start, len, CHUNK, SIZE),
                Ok(want),
                "bytes {start}..{}",
                start + len
            );
        }
        for (start, len, chunk, want) in [
            (0, 0, CHUNK, ByteRangeError::Empty),
            // Empty wins over a zero chunk size. The range has no bytes to map.
            (0, 0, 0, ByteRangeError::Empty),
            (80, 0, CHUNK, ByteRangeError::Empty),
            (70, 11, CHUNK, ByteRangeError::PastEnd),
            (70, 20, CHUNK, ByteRangeError::PastEnd),
            (80, 1, CHUNK, ByteRangeError::PastEnd),
            (u64::MAX, 1, CHUNK, ByteRangeError::Overflow),
            (u64::MAX - 5, 10, CHUNK, ByteRangeError::Overflow),
            (0, 1, 0, ByteRangeError::ChunkSizeZero),
        ] {
            assert_eq!(
                chunk_range_for_bytes(start, len, chunk, SIZE),
                Err(want),
                "start={start} len={len} chunk={chunk}"
            );
        }
    }

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn chunk_range_for_bytes_matches_an_independent_oracle(
            byte_start in any::<u64>(),
            byte_len in any::<u64>(),
            chunk_size in any::<u64>(),
            data_size in any::<u64>(),
        ) {
            let got = chunk_range_for_bytes(byte_start, byte_len, chunk_size, data_size);
            let expect = independent_chunk_oracle(byte_start, byte_len, chunk_size, data_size);
            match expect {
                Some(want) => prop_assert_eq!(got.unwrap(), want),
                None => prop_assert!(got.is_err(), "expected an error, got {got:?}"),
            }
        }
    }

    struct Uploaded {
        bytes: Vec<u8>,
        receipt: irys_types::TxReceipt,
        tree: irys_data_tree::DataTree,
    }

    struct ScriptedTrust {
        geometry: Geometry,
        block_hash: H256,
        canonical: TrustedCanonicalBlock,
        trusted_block_hash: Option<H256>,
        trusted_status: TxReceiptStatus,
        packing: Option<TrustedPacking>,
    }

    impl ScriptedTrust {
        fn with_packing(mut self, iterations: &[u32]) -> Self {
            self.packing = Some(TrustedPacking {
                packings: iterations
                    .iter()
                    .map(|&iterations| PartitionPacking::Sha256Matrix { iterations })
                    .collect(),
            });
            self
        }
    }

    #[async_trait::async_trait]
    impl TrustedChain for ScriptedTrust {
        async fn consensus(&self) -> Result<TrustedConsensus, ReceiptClientError> {
            Ok(TrustedConsensus {
                geometry: self.geometry,
                chain_id: TEST_CHAIN_ID,
                packing: self.packing.clone(),
            })
        }

        async fn canonical_block(
            &self,
            block_hash: H256,
            _: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            Ok((block_hash == self.block_hash).then(|| self.canonical.clone()))
        }

        async fn trusted_receipt(
            &self,
            _: H256,
            _: DataLedger,
        ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
            Ok(self.trusted_block_hash.map(|block_hash| TrustedReceipt {
                block_hash,
                status: self.trusted_status,
            }))
        }
    }

    /// One tested upload. The receipt proves this data root and size.
    fn upload(len: usize) -> (Uploaded, ScriptedTrust) {
        assert!(len > 0, "an empty upload has no tree");
        let bytes: Vec<u8> = (0..len)
            .map(|i| u8::try_from(i % 251).expect("byte"))
            .collect();
        upload_bytes(bytes)
    }

    fn upload_bytes(bytes: Vec<u8>) -> (Uploaded, ScriptedTrust) {
        assert!(!bytes.is_empty(), "an empty upload has no tree");
        let geometry = Geometry::TESTING;
        let tree = irys_data_tree::DataTree::from_bytes(geometry, &bytes).expect("tree");
        let data_root = irys_types::DataRoot(H256(*tree.data_root().as_bytes()));
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x21);
        tx.data_root = data_root;
        tx.data_size = tree.data_size();
        tx.prefix_size = 0;
        tx.metadata_format = 0;
        let (tx_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .expect("tx root");
        let block_hash = H256::repeat_byte(0x44);
        let receipt = irys_types::TxReceipt {
            proof: irys_types::TxInclusionProof {
                block_hash,
                ledger_id: u32::from(DataLedger::Submit),
                tx_id: tx.id,
                leaf_index: 0,
                leaf_count: 1,
                data_root,
                data_size: tree.data_size(),
                prefix_size: 0,
                metadata_format: 0,
                tx_path: irys_types::Base64(proofs[0].proof.clone()),
                header_proof: None,
            },
            chunk_range: None,
            status: TxReceiptStatus::Pending,
        };
        let trust = ScriptedTrust {
            geometry,
            block_hash,
            canonical: TrustedCanonicalBlock::Indexed {
                height: 8,
                anchor: TxRootAnchor {
                    block_hash,
                    ledger_id: u32::from(DataLedger::Submit),
                    tx_root,
                    total_chunks: u64::from(tree.chunk_count()),
                },
            },
            trusted_block_hash: Some(block_hash),
            trusted_status: TxReceiptStatus::Final,
            packing: None,
        };
        (
            Uploaded {
                bytes,
                receipt,
                tree,
            },
            trust,
        )
    }

    #[derive(Clone, Copy)]
    enum RangeFault {
        None,
        FlipByte {
            index: u32,
            at: usize,
        },
        Shorten {
            index: u32,
        },
        DamageProof,
        OtherRange,
        PlacementStopped,
        CacheLimit,
        OtherUnavailable,
        LieDataSize,
        Packed,
        PackedTooLong,
        PackedLieSize,
        /// Pack with this count. The count is small enough to build the body.
        PackedIterations(u32),
        /// Claim a huge count on an otherwise normal body. Do not hash it here.
        PackedHugeIterations,
        /// Drop the last byte of the packed data prefix.
        PackedOmitFinalPrefixByte,
        /// Drop the first packed byte. The body stays at least `chunk_len`.
        PackedDropFirst,
        WrongOffset,
        MissingProof,
        /// Even chunk indexes stay unpacked. Odd indexes are packed.
        MixedBodies,
        /// The second 256-chunk window returns the placement stop.
        StopSecondWindow,
        /// The second 256-chunk window returns the cache limit.
        CacheSecondWindow,
        /// Hold the chunk response longer than the client timeout.
        DelayChunk,
        /// Damage the proof of the second window only.
        DamageSecondWindow,
        /// Index 0 uses fission iterations. Index 1 uses the legacy count.
        DistinctPackings,
        /// One chunk index answers 404. The other chunks stay honest.
        MissingChunk {
            index: u32,
        },
    }

    fn coded_error_body(message: &str, code: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "error": message, "code": code }))
            .expect("error json")
    }

    fn placement_stop_response() -> (u16, Vec<u8>) {
        (
            503,
            coded_error_body(
                &irys_domain::PlacementSearchIncomplete.to_string(),
                irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE,
            ),
        )
    }

    fn cache_limit_response() -> (u16, Vec<u8>) {
        (
            400,
            coded_error_body(
                &irys_domain::CachedChunkReceiptLimit.to_string(),
                irys_api_server::error::CACHE_CHUNK_LIMIT_ERROR_CODE,
            ),
        )
    }

    fn bogus_root() -> irys_types::DataRoot {
        irys_types::DataRoot(H256::repeat_byte(0x5a))
    }

    fn query_u32(target: &str, key: &str) -> Option<u32> {
        let value = query_usize(target, key)?;
        u32::try_from(value).ok()
    }

    fn chunk_bytes_at(bytes: &[u8], index: u32) -> Vec<u8> {
        let chunk = usize::try_from(Geometry::TESTING.chunk_size()).expect("chunk size");
        let start = usize::try_from(index).expect("index") * chunk;
        let end = (start + chunk).min(bytes.len());
        bytes[start..end].to_vec()
    }

    fn unpacked_body(data_size: u64, bytes: &[u8], offset: u32) -> Vec<u8> {
        let chunk = irys_types::ChunkFormat::Unpacked(irys_types::UnpackedChunk {
            data_root: bogus_root(),
            data_size,
            data_path: irys_types::Base64(Vec::new()),
            bytes: irys_types::Base64(bytes.to_vec()),
            tx_offset: irys_types::TxChunkOffset(offset),
        });
        serde_json::to_vec(&chunk).expect("chunk json")
    }

    fn packed_chunk(
        index: u32,
        data_size: u64,
        bytes: &[u8],
        too_long: bool,
        iterations: u32,
        hash_byte: u8,
    ) -> irys_types::PackedChunk {
        let chunk_size = usize::try_from(Geometry::TESTING.chunk_size()).expect("chunk size");
        let packing = irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations };
        let address = irys_types::IrysAddress::repeat_byte(0xab);
        let partition_offset = irys_types::storage::PartitionChunkOffset(3);
        let partition_hash = H256::repeat_byte(hash_byte);
        let mut entropy = Vec::with_capacity(chunk_size);
        irys_packing::compute_entropy(
            packing,
            address,
            u64::from(partition_offset.0),
            partition_hash,
            chunk_size,
            &mut entropy,
            TEST_CHAIN_ID,
        );
        let mut packed = irys_packing::packing_xor_vec_u8(entropy, bytes).expect("pack");
        if too_long {
            packed.push(0);
        }
        irys_types::PackedChunk {
            data_root: bogus_root(),
            data_size,
            data_path: irys_types::Base64(Vec::new()),
            bytes: irys_types::Base64(packed),
            packing_address: address,
            partition_offset,
            tx_offset: irys_types::TxChunkOffset(index),
            partition_hash,
            packing,
        }
    }

    fn ranged_response(upload: &Uploaded, target: &str, fault: RangeFault) -> (u16, Vec<u8>) {
        match fault {
            RangeFault::PlacementStopped => return placement_stop_response(),
            RangeFault::CacheLimit => return cache_limit_response(),
            RangeFault::OtherUnavailable => return (503, b"Canonical chain is empty".to_vec()),
            RangeFault::MissingProof => return (404, Vec::new()),
            RangeFault::StopSecondWindow | RangeFault::CacheSecondWindow
                if query_u32(target, "chunk_start").unwrap_or(0) >= MAX_RECEIPT_CHUNK_SPAN =>
            {
                return if matches!(fault, RangeFault::StopSecondWindow) {
                    placement_stop_response()
                } else {
                    cache_limit_response()
                };
            }
            _ => {}
        }
        let asked_start = query_u32(target, "chunk_start").expect("chunk_start");
        let asked_end = query_u32(target, "chunk_end").expect("chunk_end");
        let (start, end) = if matches!(fault, RangeFault::OtherRange) {
            if asked_start == 0 { (1, 2) } else { (0, 1) }
        } else {
            (asked_start, asked_end)
        };
        let mut proof = upload
            .tree
            .chunk_root_range_proof(start, end - start)
            .expect("range proof")
            .into_bytes();
        if matches!(fault, RangeFault::DamageProof)
            || (matches!(fault, RangeFault::DamageSecondWindow) && start >= MAX_RECEIPT_CHUNK_SPAN)
        {
            proof[0] ^= 0xff;
        }
        let mut receipt = upload.receipt.clone();
        receipt.chunk_range = Some(irys_types::ChunkRangeProof {
            chunk_start: start,
            chunk_end: end,
            proof: irys_types::Base64(proof),
        });
        (200, serde_json::to_vec(&receipt).expect("ranged receipt"))
    }

    fn chunk_response(upload: &Uploaded, target: &str, fault: RangeFault) -> (u16, Vec<u8>) {
        let index: u32 = request_segment(target).parse().expect("chunk offset");
        if let RangeFault::MissingChunk { index: missing } = fault
            && missing == index
        {
            return (404, Vec::new());
        }
        if matches!(fault, RangeFault::DelayChunk) {
            std::thread::sleep(crate::CLIENT_TIMEOUT + Duration::from_secs(1));
        }
        let mut bytes = chunk_bytes_at(&upload.bytes, index);
        let mut data_size = upload.receipt.proof.data_size;
        let mut offset = index;
        match fault {
            RangeFault::FlipByte { index: flipped, at } if flipped == index => bytes[at] ^= 0xff,
            RangeFault::Shorten { index: shortened } if shortened == index => {
                bytes.pop();
            }
            RangeFault::LieDataSize => data_size = 1,
            RangeFault::WrongOffset => offset = index + 1,
            RangeFault::Packed
            | RangeFault::PackedTooLong
            | RangeFault::PackedLieSize
            | RangeFault::PackedIterations(_)
            | RangeFault::PackedHugeIterations
            | RangeFault::PackedOmitFinalPrefixByte
            | RangeFault::PackedDropFirst
            | RangeFault::DistinctPackings => {
                let (iterations, hash_byte) = match fault {
                    RangeFault::PackedIterations(iterations) => (iterations, 0xcd),
                    RangeFault::DistinctPackings if index == 0 => (2, 0x11),
                    RangeFault::DistinctPackings => (1, 0x22),
                    _ => (1, 0xcd),
                };
                let mut packed = packed_chunk(
                    index,
                    if matches!(fault, RangeFault::PackedLieSize) {
                        1
                    } else {
                        data_size
                    },
                    &bytes,
                    matches!(fault, RangeFault::PackedTooLong),
                    iterations,
                    hash_byte,
                );
                if matches!(fault, RangeFault::PackedHugeIterations) {
                    packed.packing =
                        irys_types::partition_packing::PartitionPacking::Sha256Matrix {
                            iterations: 200_000_000,
                        };
                }
                if matches!(fault, RangeFault::PackedOmitFinalPrefixByte) {
                    let slot = usize::try_from(Geometry::TESTING.chunk_size()).expect("slot");
                    let start = usize::try_from(index).expect("index") * slot;
                    let prefix = (usize::try_from(data_size).expect("size") - start).min(slot);
                    packed.bytes.0.truncate(prefix - 1);
                }
                if matches!(fault, RangeFault::PackedDropFirst) {
                    packed.bytes.0.remove(0);
                }
                let body =
                    serde_json::to_vec(&irys_types::ChunkFormat::Packed(packed)).expect("packed");
                return (200, body);
            }
            RangeFault::MixedBodies if index % 2 == 1 => {
                let packed = packed_chunk(index, data_size, &bytes, false, 1, 0xcd);
                let body =
                    serde_json::to_vec(&irys_types::ChunkFormat::Packed(packed)).expect("packed");
                return (200, body);
            }
            _ => {}
        }
        (200, unpacked_body(data_size, &bytes, offset))
    }

    fn serve_chunks(upload: Uploaded, fault: RangeFault) -> RecordedServer {
        let plain = serde_json::to_vec(&upload.receipt).expect("receipt json");
        serve_recorded(move |target| {
            if target.contains("/receipt") {
                if target.contains("chunk_start=") {
                    return ranged_response(&upload, target, fault);
                }
                return (200, plain.clone());
            }
            if target.contains("/chunk/") {
                return chunk_response(&upload, target, fault);
            }
            (404, Vec::new())
        })
    }

    async fn fetch_at(
        server: &RecordedServer,
        trust: &impl TrustedChain,
        tx_id: H256,
        start: u64,
        len: u64,
    ) -> Result<VerifiedDataRange, ReceiptClientError> {
        IrysApiClient::default()
            .fetch_verified_chunk_range(server.addr(), trust, tx_id, DataLedger::Submit, start, len)
            .await
    }

    fn expect_chunk_verify(result: Result<VerifiedDataRange, ReceiptClientError>) -> String {
        match result {
            Err(ReceiptClientError::ChunkVerify(error)) => error.to_string(),
            other => panic!("expected chunk verification to fail, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_range_verifies_via_header_proof() {
        let (mut upload, _) = upload(80);
        let original = upload.bytes.clone();
        let geometry = Geometry::TESTING;
        let ledger = DataLedger::Submit;
        let ledger_id = u32::from(ledger);
        let chunk_count = u64::from(upload.tree.chunk_count());
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = upload.receipt.proof.tx_id;
        tx.data_root = upload.receipt.proof.data_root;
        tx.data_size = upload.receipt.proof.data_size;
        let (tx_root, _) = irys_types::DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .expect("tx root");
        let mut header = IrysBlockHeader::new_mock_header();
        header.data_ledgers = vec![irys_types::DataTransactionLedger {
            ledger_id,
            tx_root,
            tx_ids: irys_types::H256List(vec![tx.id]),
            total_chunks: chunk_count,
            ..Default::default()
        }];
        let inner = match header {
            IrysBlockHeader::V1(inner) | IrysBlockHeader::V2(inner) => inner,
        };
        header = IrysBlockHeader::V2(inner);
        let config = ConsensusConfig::testing();
        irys_types::irys::IrysSigner::random_signer(&config)
            .sign_block_header(&mut header)
            .expect("sign block header");
        let header_proof =
            irys_types::BlockHeaderProof::from_header(&header, ledger, config.chain_id)
                .expect("v2 block header proof");
        upload.receipt.proof.block_hash = header.block_hash();
        upload.receipt.proof.header_proof = Some(header_proof);

        let trust = LightCapableTrust {
            geometry,
            chain_id: config.chain_id,
            header,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            consensus_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_chunks(upload, RangeFault::None);
        let got = fetch_at(&srv, &trust, tx.id, 17, 50)
            .await
            .expect("chunk range verifies via header proof");
        srv.shutdown();

        assert_eq!(got.bytes, &original[17..67]);
        assert_eq!(got.receipt.status(), TxReceiptStatus::Final);
        assert_eq!(trust.header_proof_calls.load(Ordering::SeqCst), 1);
        assert_eq!(trust.full_header_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn chunk_range_bytes_match_the_requested_slice() {
        // Break: returning bytes from the wrong offset, or cutting the chunk
        // before the root check. Expected bytes are the original upload.
        let (upload, trust) = upload(80);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let data_root = upload.receipt.proof.data_root;
        let data_size = upload.receipt.proof.data_size;
        let server = serve_chunks(upload, RangeFault::None);
        let cases = [
            (4_u64, 10_u64, 0_u64..1_u64),
            (20, 20, 0..2),
            (70, 10, 2..3),
            (0, 80, 0..3),
        ];
        for (start, len, chunks) in cases {
            let got = fetch_at(&server, &trust, tx_id, start, len)
                .await
                .expect("range verifies");
            let from = usize::try_from(start).expect("start");
            let to = usize::try_from(start + len).expect("end");
            assert_eq!(got.byte_start(), start);
            assert_eq!(got.bytes(), &original[from..to]);
            assert_eq!(got.chunk_range(), chunks);
            assert_eq!(got.receipt().tx_id(), tx_id);
            assert_eq!(got.receipt().data_size(), data_size);
        }
        let paths = server.shutdown();
        let commitment =
            irys_types::data_tree::data_commitment(&Geometry::TESTING, data_root, data_size);
        let bogus =
            irys_types::data_tree::data_commitment(&Geometry::TESTING, bogus_root(), data_size);
        let chunk_paths: Vec<&String> = paths
            .iter()
            .filter(|path| path.contains("/chunk/"))
            .collect();
        assert!(!chunk_paths.is_empty(), "{paths:?}");
        for path in chunk_paths {
            assert!(
                path.contains(&format!("/chunk/data-commitment/1/{commitment}/")),
                "{path}"
            );
            assert!(!path.contains(&bogus.to_string()), "{path}");
        }
    }

    #[rstest]
    // Byte 0 is outside bytes 4..8; a flip there must still fail the chunk root.
    #[case::outside_slice(80, RangeFault::FlipByte { index: 0, at: 0 }, 4, 4, false, &["do not match the verified chunk root"], &[])]
    // Last chunk's length proves data_size; a short last chunk must fail on length.
    #[case::short_last_chunk(80, RangeFault::Shorten { index: 2 }, 70, 10, false, &["does not prove data size"], &[])]
    // Short middle chunk must fail on length, not root mismatch.
    #[case::short_middle_chunk(80, RangeFault::Shorten { index: 0 }, 0, 32, false, &["length"], &["do not match"])]
    #[case::flipped_chunk_byte(80, RangeFault::FlipByte { index: 1, at: 0 }, 32, 32, false, &["do not match the verified chunk root"], &[])]
    #[case::damaged_proof(80, RangeFault::DamageProof, 32, 32, false, &[], &[])]
    #[case::wrong_tx_offset(80, RangeFault::WrongOffset, 0, 32, false, &["tx offset"], &[])]
    // First-byte drop shifts the packed body while staying inside chunk_len..=chunk_size.
    #[case::packed_drop_first(80, RangeFault::PackedDropFirst, 70, 10, true, &["do not match"], &["outside"])]
    #[case::packed_too_long(32, RangeFault::PackedTooLong, 0, 32, true, &["outside the verified chunk length"], &[])]
    // Untrusted iteration count must be rejected before unpack (not root mismatch).
    #[case::packed_untrusted_iters(32, RangeFault::PackedIterations(2), 0, 32, true, &["packing"], &["do not match", "did not unpack"])]
    // Huge iteration count must be rejected before unpack without hashing.
    #[case::packed_huge_iters(32, RangeFault::PackedHugeIterations, 0, 32, true, &["packing"], &["did not unpack"])]
    #[tokio::test]
    async fn chunk_range_rejections(
        #[case] size: usize,
        #[case] fault: RangeFault,
        #[case] start: u64,
        #[case] len: u64,
        #[case] with_packing: bool,
        #[case] must_contain: &[&str],
        #[case] must_not_contain: &[&str],
    ) {
        let (upload, mut trust) = upload(size);
        if with_packing {
            trust = trust.with_packing(&[1]);
        }
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, fault);
        let started = Instant::now();
        let got = fetch_at(&server, &trust, tx_id, start, len).await;
        let elapsed = started.elapsed();
        server.shutdown();
        if matches!(fault, RangeFault::PackedHugeIterations) {
            assert!(
                elapsed < Duration::from_secs(1),
                "a huge iteration count was hashed: {elapsed:?}"
            );
        }
        let text = expect_chunk_verify(got);
        for needle in must_contain {
            assert!(text.contains(needle), "expected {needle:?} in {text}");
        }
        for forbidden in must_not_contain {
            assert!(
                !text.contains(forbidden),
                "unexpected {forbidden:?} in {text}"
            );
        }
    }

    #[tokio::test]
    async fn chunk_range_other_range_proof_fails() {
        // The server returns a valid proof for 0..1. The request is chunk 1.
        // Trusting the proof's own bounds would open that proof and then GET
        // a chunk. The client must reject the range first.
        let (upload, trust) = upload(80);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::OtherRange);
        let got = fetch_at(&server, &trust, tx_id, 32, 32).await;
        let paths = server.shutdown();
        let chunk_gets = paths.iter().filter(|path| path.contains("/chunk/")).count();
        assert_eq!(chunk_gets, 0, "{paths:?}");
        let text = expect_chunk_verify(got);
        assert!(
            text.contains("chunk range proof covers 0..1, not 1..2"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn chunk_range_reads_the_trusted_config_once() {
        // Break: a second consensus() after the receipt check.
        // One range fetch reads the trusted consensus config once.
        let (upload, scripted) = upload(32);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let trusted = serve_http_trust(
            upload.receipt.clone(),
            &scripted.canonical,
            ConsensusConfig::testing(),
        );
        let server = serve_chunks(upload, RangeFault::None);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trusted.addr());
        let got = fetch_at(&server, &trust, tx_id, 0, 32).await;
        let paths = trusted.shutdown();
        server.shutdown();
        let got = got.expect("unpacked range against one trusted config");
        assert_eq!(got.bytes(), original.as_slice());
        let config_reads = paths
            .iter()
            .filter(|path| path.contains("/network/config"))
            .count();
        assert_eq!(config_reads, 1, "{paths:?}");
    }

    #[tokio::test]
    async fn chunk_range_missing_proof_is_not_not_found() {
        // Break: mapping a 404 on the ranged receipt to NotFound. The plain
        // receipt was already found.
        let (upload, trust) = upload(80);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::MissingProof);
        let got = fetch_at(&server, &trust, tx_id, 0, 32).await;
        server.shutdown();
        match got {
            Err(ReceiptClientError::Fetch(error)) => {
                assert!(
                    error.to_string().contains("no chunk-range proof"),
                    "{error}"
                );
            }
            other => panic!("a missing range proof is not a missing transaction: {other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_range_over_256_chunks_is_split() {
        // A chain test of 257 chunks is too large for one partition here.
        // The mock still requires two proof windows, and the bytes must match.
        let chunk = Geometry::TESTING.chunk_size();
        let len = usize::try_from(chunk * 256 + 1).expect("len");
        let (upload, trust) = upload(len);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::None);
        let got = fetch_at(&server, &trust, tx_id, 0, original.len() as u64)
            .await
            .expect("split range verifies");
        assert_eq!(got.bytes(), original.as_slice());
        assert_eq!(got.chunk_range(), 0..257);
        let paths = server.shutdown();
        assert!(
            paths
                .iter()
                .any(|path| path.contains("chunk_start=0&chunk_end=256")),
            "{paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|path| path.contains("chunk_start=256&chunk_end=257")),
            "{paths:?}"
        );
        assert!(
            paths
                .iter()
                .all(|path| !path.contains("chunk_start=0&chunk_end=257")),
            "{paths:?}"
        );
    }

    #[rstest]
    #[case::placement_stop(RangeFault::PlacementStopped)]
    #[case::cache_limit(RangeFault::CacheLimit)]
    #[tokio::test]
    async fn chunk_range_server_incomplete_routes(#[case] fault: RangeFault) {
        let (upload, trust) = upload(80);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, fault);
        let got = fetch_at(&server, &trust, tx_id, 0, 32).await;
        server.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::Incomplete(_))),
            "{got:?}"
        );
    }

    #[rstest]
    // Break: accepting either error code under the wrong status, inside a 200 body, or in another JSON field.
    #[case::placement_on_500(
        crate::StatusCode::INTERNAL_SERVER_ERROR,
        coded_error_body("stopped", irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE),
        "500"
    )]
    #[case::cache_on_500(
        crate::StatusCode::INTERNAL_SERVER_ERROR,
        coded_error_body("limit", irys_api_server::error::CACHE_CHUNK_LIMIT_ERROR_CODE),
        "500"
    )]
    #[case::code_in_ok(
        crate::StatusCode::OK,
        coded_error_body("ok", irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE),
        "200"
    )]
    #[case::placement_on_400(
        crate::StatusCode::BAD_REQUEST,
        coded_error_body("stopped", irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE),
        "400"
    )]
    #[case::cache_on_503(
        crate::StatusCode::SERVICE_UNAVAILABLE,
        coded_error_body("limit", irys_api_server::error::CACHE_CHUNK_LIMIT_ERROR_CODE),
        "503"
    )]
    #[case::code_in_other_field(
        crate::StatusCode::SERVICE_UNAVAILABLE,
        serde_json::to_vec(&serde_json::json!({
            "error": irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE,
            "detail": irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE,
        }))
        .expect("error json"),
        "503"
    )]
    fn classify_ranged_http_rejects_mismatched_status_or_field(
        #[case] status: crate::StatusCode,
        #[case] body: Vec<u8>,
        #[case] expected_status: &str,
    ) {
        match classify_ranged_http(status, &body) {
            ReceiptClientError::Incomplete(error) => {
                panic!("status {expected_status} was classified incomplete: {error}")
            }
            ReceiptClientError::Fetch(error) => {
                let text = error.to_string();
                assert!(text.contains(expected_status), "{text}");
                assert!(
                    text.contains(irys_api_server::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE)
                        || text.contains(irys_api_server::error::CACHE_CHUNK_LIMIT_ERROR_CODE),
                    "{text}"
                );
            }
            other => panic!("expected a fetch error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_range_other_503_is_fetch() {
        // Break: treating every 503 as incomplete. An empty chain is a fetch
        // failure, not a short range.
        let (upload, trust) = upload(80);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::OtherUnavailable);
        let got = fetch_at(&server, &trust, tx_id, 0, 32).await;
        let paths = server.shutdown();
        // The ranged request has to happen. A stub that never asks the server
        // must not look like this fetch error.
        assert!(
            paths.iter().any(|path| path.contains("chunk_start=")),
            "{paths:?}"
        );
        match got {
            Err(error @ ReceiptClientError::Fetch(_)) => {
                assert!(!error.to_string().contains("incomplete"), "{error}");
            }
            other => panic!("expected a fetch error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_range_lying_data_size_still_verifies() {
        // Break: trimming or committing with the chunk JSON data_size. The
        // body is the real chunk. The JSON says the size is 1.
        let (upload, trust) = upload(80);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let data_root = upload.receipt.proof.data_root;
        let data_size = upload.receipt.proof.data_size;
        let server = serve_chunks(upload, RangeFault::LieDataSize);
        let got = fetch_at(&server, &trust, tx_id, 0, 32)
            .await
            .expect("a lying chunk size is ignored");
        assert_eq!(got.bytes(), &original[..32]);
        let paths = server.shutdown();
        let commitment =
            irys_types::data_tree::data_commitment(&Geometry::TESTING, data_root, data_size);
        let lied = irys_types::data_tree::data_commitment(&Geometry::TESTING, data_root, 1);
        assert_ne!(commitment, lied);
        assert!(
            paths
                .iter()
                .any(|path| path.contains(&commitment.to_string())),
            "{paths:?}"
        );
        assert!(
            paths.iter().all(|path| !path.contains(&lied.to_string())),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn chunk_range_packed_missing_final_zero_is_rejected() {
        // Break: dropping a packed 0 and still returning the same plaintext.
        // XOR with a missing 0 leaves the entropy byte, which is that plaintext byte.
        let geometry = Geometry::TESTING;
        let slot = usize::try_from(geometry.chunk_size()).expect("slot");
        let chunk_len = 16_usize;
        let index = 2_u32;
        let mut entropy = Vec::new();
        irys_packing::compute_entropy(
            irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations: 1 },
            irys_types::IrysAddress::repeat_byte(0xab),
            3,
            H256::repeat_byte(0xcd),
            slot,
            &mut entropy,
            TEST_CHAIN_ID,
        );
        let mut bytes: Vec<u8> = (0..80)
            .map(|i| u8::try_from(i % 251).expect("byte"))
            .collect();
        let at = slot * usize::try_from(index).expect("index") + chunk_len - 1;
        bytes[at] = entropy[chunk_len - 1];
        let (upload, trust) = upload_bytes(bytes);
        let honest = packed_chunk(
            index,
            upload.receipt.proof.data_size,
            &chunk_bytes_at(&upload.bytes, index),
            false,
            1,
            0xcd,
        );
        assert_eq!(
            honest.bytes.0[chunk_len - 1],
            0,
            "the omitted byte must be 0"
        );
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::PackedOmitFinalPrefixByte);
        let trust = trust.with_packing(&[1]);
        let got = fetch_at(&server, &trust, tx_id, 70, 10).await;
        server.shutdown();
        let text = expect_chunk_verify(got);
        assert!(text.contains("length") || text.contains("short"), "{text}");
        assert!(!text.contains("do not match"), "{text}");
        assert!(!text.contains("did not unpack"), "{text}");
    }

    #[tokio::test]
    async fn chunk_range_fission_packing_is_accepted() {
        // Break: allowing only the legacy count. Fission is a second count
        // from the same trusted config.
        let (upload, trust) = upload(32);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::PackedIterations(2));
        let trust = trust.with_packing(&[1, 2]);
        let got = fetch_at(&server, &trust, tx_id, 0, 32)
            .await
            .expect("fission iterations unpack");
        server.shutdown();
        assert_eq!(got.bytes(), original.as_slice());
    }

    #[tokio::test]
    async fn chunk_range_packed_chunk_verifies() {
        let (upload, trust) = upload(32);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::Packed);
        let trust = trust.with_packing(&[1]);
        let got = fetch_at(&server, &trust, tx_id, 0, 32)
            .await
            .expect("packed chunk unpacks");
        server.shutdown();
        assert_eq!(got.bytes(), original.as_slice());
    }

    #[tokio::test]
    async fn chunk_range_packed_lying_data_size_still_verifies() {
        // Break: trimming the packed body with the JSON data size. The last
        // chunk is 16 bytes. The JSON says the size is 1.
        let (upload, trust) = upload(80);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::PackedLieSize);
        let trust = trust.with_packing(&[1]);
        let got = fetch_at(&server, &trust, tx_id, 70, 10)
            .await
            .expect("packed trim uses the verified size");
        server.shutdown();
        assert_eq!(got.bytes(), &original[70..80]);
    }

    #[rstest]
    // Break: unpacking with a built-in chain id, or checking body length before packed support.
    #[case::normal_packed(32, RangeFault::Packed, 0, 32)]
    #[case::short_packed(80, RangeFault::PackedOmitFinalPrefixByte, 70, 10)]
    #[tokio::test]
    async fn chunk_range_packed_without_support_is_missing(
        #[case] size: usize,
        #[case] fault: RangeFault,
        #[case] start: u64,
        #[case] len: u64,
    ) {
        let (upload, trust) = upload(size);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, fault);
        let got = fetch_at(&server, &trust, tx_id, start, len).await;
        server.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn chunk_range_rejected_before_any_chunk_fetch() {
        // Break: fetching chunks for an empty or past-the-end range, or
        // rejecting that range before the receipt is checked.
        let (upload, trust) = upload(80);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::None);
        let empty = fetch_at(&server, &trust, tx_id, 0, 0).await;
        let past = fetch_at(&server, &trust, tx_id, 70, 20).await;
        let overflow = fetch_at(&server, &trust, tx_id, u64::MAX, 1).await;
        let paths = server.shutdown();
        assert!(
            matches!(
                empty,
                Err(ReceiptClientError::InvalidByteRange(ByteRangeError::Empty))
            ),
            "{empty:?}"
        );
        assert!(
            matches!(
                past,
                Err(ReceiptClientError::InvalidByteRange(
                    ByteRangeError::PastEnd
                ))
            ),
            "{past:?}"
        );
        assert!(
            matches!(
                overflow,
                Err(ReceiptClientError::InvalidByteRange(
                    ByteRangeError::Overflow
                ))
            ),
            "{overflow:?}"
        );
        assert!(
            paths
                .iter()
                .any(|path| path.contains("/receipt") && !path.contains("chunk_start")),
            "{paths:?}"
        );
        assert!(
            paths.iter().all(|path| !path.contains("/chunk/")),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn chunk_range_requests_prefer_unpacked() {
        // Break: fetching the chunk route with no format, or with prefer-packed.
        let (upload, trust) = upload(32);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::None);
        fetch_at(&server, &trust, tx_id, 0, 32)
            .await
            .expect("range verifies");
        let paths = server.shutdown();
        let chunk_paths: Vec<_> = paths
            .iter()
            .filter(|path| path.contains("/chunk/"))
            .collect();
        assert!(!chunk_paths.is_empty(), "{paths:?}");
        for path in chunk_paths {
            assert!(
                path.contains("format=prefer-unpacked"),
                "chunk GET must ask for unpacked first: {path}"
            );
        }
    }

    #[rstest]
    // Break: reading the trusted config before the receipt or before ledger validation.
    #[case::not_found(404, b"no such tx".as_slice(), DataLedger::Submit, false, None)]
    #[case::server_error(500, b"db down".as_slice(), DataLedger::Submit, true, None)]
    #[case::bad_json(200, b"{".as_slice(), DataLedger::Submit, true, None)]
    #[case::unsupported_ledger(200, b"{}".as_slice(), DataLedger::OneYear, true, Some("Submit and Publish"))]
    #[tokio::test]
    async fn range_untrusted_error_does_not_read_trust(
        #[case] status: u16,
        #[case] body: &[u8],
        #[case] ledger: DataLedger,
        #[case] expect_fetch: bool,
        #[case] expected_substr: Option<&str>,
    ) {
        let server = serve_one(status, body.to_vec());
        let got = IrysApiClient::default()
            .fetch_verified_chunk_range(
                server.addr(),
                &MockTrust::MustNotBeCalled,
                H256::zero(),
                ledger,
                0,
                1,
            )
            .await;
        let paths = server.shutdown();
        if ledger == DataLedger::OneYear {
            assert!(
                paths.is_empty(),
                "an unsupported ledger is rejected before a request: {paths:?}"
            );
        }
        match (expect_fetch, got) {
            (false, Err(ReceiptClientError::NotFound)) => {}
            (true, Err(ReceiptClientError::Fetch(error))) => {
                if let Some(substr) = expected_substr {
                    assert!(error.to_string().contains(substr), "{error}");
                }
            }
            (_, other) => panic!("unexpected result: {other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_range_missing_chunk_is_incomplete() {
        // Break: mapping a chunk 404 to Fetch, or returning the bytes already
        // read. Chunk 0 is present. Chunk 1 is not.
        let (upload, trust) = upload(64);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::MissingChunk { index: 1 });
        let got = fetch_at(&server, &trust, tx_id, 0, 64).await;
        server.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::Incomplete(_))),
            "a missing chunk is incomplete, not a partial range: {got:?}"
        );
    }

    fn two_window_len() -> usize {
        let chunk = Geometry::TESTING.chunk_size();
        usize::try_from(chunk * u64::from(MAX_RECEIPT_CHUNK_SPAN) + 1).expect("len")
    }

    /// Second window is one chunk past the cache-read limit.
    fn cache_limit_window_len() -> usize {
        let chunk = Geometry::TESTING.chunk_size();
        let chunks = u64::from(MAX_RECEIPT_CHUNK_SPAN)
            + u64::from(irys_domain::MAX_CACHED_CHUNK_RECEIPT_CHUNKS)
            + 1;
        usize::try_from(chunk * chunks).expect("len")
    }

    fn serve_http_trust(
        receipt: TxReceipt,
        canonical: &TrustedCanonicalBlock,
        config: ConsensusConfig,
    ) -> RecordedServer {
        let TrustedCanonicalBlock::Indexed { height, anchor } = canonical.clone() else {
            panic!("upload trust is indexed");
        };
        let parent = H256::repeat_byte(0x11);
        let child_header = header_json(false, height, anchor.block_hash, parent, None);
        let parent_header = header_json(false, height - 1, parent, H256::repeat_byte(0x10), None);
        let page = serde_json::to_vec(&vec![index_item(
            anchor.block_hash,
            DataLedger::Submit,
            anchor.tx_root,
            anchor.total_chunks,
        )])
        .expect("index json");
        let body = serde_json::to_vec(&Canonical(config)).expect("config");
        let mut trusted_receipt = receipt;
        trusted_receipt.status = TxReceiptStatus::Final;
        let hash_path = anchor.block_hash.to_string();
        let height_text = height.to_string();
        let parent_height = (height - 1).to_string();
        let parent_text = parent.to_string();
        let query_height = usize::try_from(height).expect("height");
        serve_recorded(move |target| {
            if target.contains("/network/config") {
                return (200, body.clone());
            }
            if target.contains("block-index") {
                if query_usize(target, "height") == Some(query_height)
                    && query_usize(target, "limit") == Some(1)
                {
                    return (200, page.clone());
                }
                return (200, b"[]".to_vec());
            }
            if request_segment(target) == "receipt" {
                return (
                    200,
                    serde_json::to_vec(&trusted_receipt).expect("trusted receipt"),
                );
            }
            let segment = request_segment(target);
            if segment == hash_path || segment == height_text {
                return (200, child_header.clone());
            }
            if segment == parent_height || segment == parent_text {
                return (200, parent_header.clone());
            }
            (404, Vec::new())
        })
    }

    fn config_with_two_packings() -> ConsensusConfig {
        let mut config = ConsensusConfig::testing();
        config.entropy_packing_iterations = 1;
        config
            .hardforks
            .fission
            .as_mut()
            .expect("testing config has fission")
            .entropy_packing_iterations = 2;
        config
    }

    #[tokio::test]
    async fn chunk_range_http_accepts_both_configured_packings() {
        // Break: dropping the fission count from the trusted list. Index 0
        // uses that count. Index 1 uses the legacy count. The partition
        // hashes differ, so the two bodies are not one packing identity.
        let (upload, scripted) = upload(64);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let trusted = serve_http_trust(
            upload.receipt.clone(),
            &scripted.canonical,
            config_with_two_packings(),
        );
        let server = serve_chunks(upload, RangeFault::DistinctPackings);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trusted.addr());
        let got = fetch_at(&server, &trust, tx_id, 0, 64).await;
        let paths = trusted.shutdown();
        server.shutdown();
        let got = got.expect("both configured counts unpack");
        assert_eq!(got.bytes(), original.as_slice());
        let config_reads = paths
            .iter()
            .filter(|path| path.contains("/network/config"))
            .count();
        assert_eq!(config_reads, 1, "{paths:?}");
    }

    #[tokio::test]
    async fn chunk_range_http_rejects_an_unlisted_packing_before_unpack() {
        let (upload, scripted) = upload(32);
        let tx_id = upload.receipt.proof.tx_id;
        let trusted = serve_http_trust(
            upload.receipt.clone(),
            &scripted.canonical,
            config_with_two_packings(),
        );
        let server = serve_chunks(upload, RangeFault::PackedIterations(3));
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trusted.addr());
        let got = fetch_at(&server, &trust, tx_id, 0, 32).await;
        let paths = trusted.shutdown();
        server.shutdown();
        let text = expect_chunk_verify(got);
        assert!(text.contains("packing"), "{text}");
        assert!(!text.contains("did not unpack"), "{text}");
        let config_reads = paths
            .iter()
            .filter(|path| path.contains("/network/config"))
            .count();
        assert_eq!(config_reads, 1, "{paths:?}");
    }

    #[tokio::test]
    async fn chunk_range_mixed_bodies_match() {
        // One range. Even chunks are unpacked. Odd chunks are packed.
        let (upload, trust) = upload(64);
        let original = upload.bytes.clone();
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::MixedBodies);
        let trust = trust.with_packing(&[1]);
        let got = fetch_at(&server, &trust, tx_id, 0, 64)
            .await
            .expect("mixed bodies verify");
        let paths = server.shutdown();
        assert_eq!(got.bytes(), original.as_slice());
        assert!(
            paths
                .iter()
                .any(|path| path.contains("format=prefer-unpacked")),
            "{paths:?}"
        );
    }

    #[rstest]
    #[case::placement_stop(
        two_window_len(),
        RangeFault::StopSecondWindow,
        "chunk_start=256",
        true
    )]
    #[case::cache_limit(
        cache_limit_window_len(),
        RangeFault::CacheSecondWindow,
        &format!(
            "chunk_start={}&chunk_end={}",
            MAX_RECEIPT_CHUNK_SPAN,
            MAX_RECEIPT_CHUNK_SPAN + irys_domain::MAX_CACHED_CHUNK_RECEIPT_CHUNKS + 1
        ),
        true
    )]
    #[case::bad_proof(
        two_window_len(),
        RangeFault::DamageSecondWindow,
        "chunk_start=256",
        false
    )]
    #[tokio::test]
    async fn chunk_range_second_window_failures_return_no_bytes(
        #[case] upload_len: usize,
        #[case] fault: RangeFault,
        #[case] expected_query: &str,
        #[case] expect_incomplete: bool,
    ) {
        let (upload, trust) = upload(upload_len);
        let tx_id = upload.receipt.proof.tx_id;
        let len = upload.bytes.len() as u64;
        let server = serve_chunks(upload, fault);
        let got = fetch_at(&server, &trust, tx_id, 0, len).await;
        let paths = server.shutdown();
        if expect_incomplete {
            assert!(
                matches!(got, Err(ReceiptClientError::Incomplete(_))),
                "a later window must not return a prefix: {got:?}"
            );
        } else {
            expect_chunk_verify(got);
        }
        assert!(
            paths.iter().any(|path| path.contains(expected_query)),
            "{paths:?}"
        );
        assert!(
            paths.iter().all(|path| !path.contains("/chunk/")),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn chunk_range_slow_chunk_is_a_fetch_timeout() {
        // The client timeout is [`CLIENT_TIMEOUT`]. `get_capped` maps the
        // reqwest timeout to [`ReceiptClientError::Fetch`].
        let (upload, trust) = upload(32);
        let tx_id = upload.receipt.proof.tx_id;
        let server = serve_chunks(upload, RangeFault::DelayChunk);
        let got = fetch_at(&server, &trust, tx_id, 0, 32).await;
        drop(server);
        match got {
            Err(ReceiptClientError::Fetch(error)) => {
                // `Display` is the outer reqwest line. The timeout is the cause.
                let text = format!("{error:#}");
                assert!(text.to_ascii_lowercase().contains("timed out"), "{text}");
            }
            other => panic!("a slow chunk is a fetch timeout, not bytes: {other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_range_exceeding_max_bytes_is_rejected_before_fetching_chunks() {
        // A valid receipt for a transaction larger than MAX_VERIFIED_CHUNK_RANGE_BYTES
        // must reject a request for MAX_VERIFIED_CHUNK_RANGE_BYTES + 1 bytes
        // immediately before allocating or issuing chunk-range / chunk requests.
        let geometry = Geometry::MAINNET;
        let over_cap = MAX_VERIFIED_CHUNK_RANGE_BYTES + 1;
        let chunk_count = geometry.chunk_count(over_cap).expect("chunk count");
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x31);
        tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x32));
        tx.data_size = over_cap;
        let ledger_id = u32::from(DataLedger::Submit);
        let (tx_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .expect("tx root");
        let block_hash = H256::repeat_byte(0x44);
        let receipt = TxReceipt {
            proof: irys_types::TxInclusionProof {
                block_hash,
                ledger_id,
                tx_id: tx.id,
                leaf_index: 0,
                leaf_count: 1,
                data_root: tx.data_root,
                data_size: tx.data_size,
                prefix_size: 0,
                metadata_format: 0,
                tx_path: irys_types::Base64(proofs[0].proof.clone()),
                header_proof: None,
            },
            chunk_range: None,
            status: TxReceiptStatus::Pending,
        };
        let trust = ScriptedTrust {
            geometry,
            block_hash,
            canonical: TrustedCanonicalBlock::Indexed {
                height: 8,
                anchor: TxRootAnchor {
                    block_hash,
                    ledger_id,
                    tx_root,
                    total_chunks: u64::from(chunk_count),
                },
            },
            trusted_block_hash: Some(block_hash),
            trusted_status: TxReceiptStatus::Final,
            packing: None,
        };
        let server = serve_json(&receipt);
        let got = fetch_at(&server, &trust, tx.id, 0, over_cap).await;
        let paths = server.shutdown();
        let text = expect_chunk_verify(got);
        assert!(
            text.contains("exceeds maximum"),
            "expected max-bytes error, got: {text}"
        );
        assert!(
            paths
                .iter()
                .all(|path| !path.contains("chunk_start=") && !path.contains("/chunk/")),
            "must not issue chunk-range or chunk requests when over cap: {paths:?}"
        );
    }
}
