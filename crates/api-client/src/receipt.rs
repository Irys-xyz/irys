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
use irys_types::{
    BlockIndexItem, BlockIndexQuery, ConsensusConfig, DataLedger, H256, IrysBlockHeader,
    LedgerIndexItem, TxReceiptError, TxReceiptStatus, TxRootAnchor, VerifiedTxReceipt,
    verify_tx_receipt, verify_tx_receipt_against_anchor, verify_tx_receipt_with_header_proof,
};
use std::fmt;
use std::net::SocketAddr;

/// Chain data the caller trusts.
///
/// The HTTP implementation reads one node. A later quorum can implement the
/// same methods.
#[async_trait::async_trait]
pub trait TrustedChain: Send + Sync {
    /// Data-tree geometry from the trusted consensus config.
    async fn geometry(&self) -> Result<Geometry, ReceiptClientError>;

    /// Chain id from the trusted consensus config.
    ///
    /// Used when verifying a live version 2 header whose commitment binds the
    /// chain id.
    async fn chain_id(&self) -> Result<u64, ReceiptClientError>;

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
    /// Implementations that track trusted canonical block hashes and previous
    /// ledger chunk totals without fetching full headers can override this to
    /// return `Ok(Some(TrustedCanonicalBlock::HeaderProof { .. }))`.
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
    Live {
        header: Box<IrysBlockHeader>,
        previous_total_chunks: u64,
    },
    /// The block hash and previous ledger chunk total are trusted, without
    /// fetching the full block header.
    ///
    /// The caller's trusted `block_hash` must already be canonical for this
    /// `chain_id`, and `previous_total_chunks` is trusted from the caller.
    /// Requires a version 2 receipt with `header_proof` present.
    HeaderProof {
        block_hash: H256,
        previous_total_chunks: u64,
    },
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
        }
    }
}

impl std::error::Error for ReceiptClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch(error) | Self::MissingTrustedData(error) => Some(error.as_ref()),
            Self::Verify(error) => Some(error),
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

        let canonical = if receipt.header_proof.is_some() {
            trust
                .canonical_block_for_header_proof(receipt.block_hash, ledger)
                .await?
        } else {
            trust.canonical_block(receipt.block_hash, ledger).await?
        };
        let Some(canonical) = canonical else {
            return Err(ReceiptClientError::BlockNotCanonical {
                block_hash: receipt.block_hash,
            });
        };
        let geometry = trust.geometry().await?;
        let verified = match canonical {
            TrustedCanonicalBlock::Indexed { anchor, .. } => {
                if anchor.ledger_id != u32::from(ledger) {
                    return Err(missing(eyre!(
                        "trusted anchor ledger {} is not the requested {ledger} ledger",
                        anchor.ledger_id
                    )));
                }
                verify_tx_receipt_against_anchor(tx_id, &receipt, &anchor, &geometry)?
            }
            TrustedCanonicalBlock::Live {
                header,
                previous_total_chunks,
                ..
            } => {
                let chain_id = trust.chain_id().await?;
                verify_tx_receipt(
                    tx_id,
                    ledger,
                    &receipt,
                    &header,
                    previous_total_chunks,
                    chain_id,
                    &geometry,
                )?
            }
            TrustedCanonicalBlock::HeaderProof {
                block_hash,
                previous_total_chunks,
            } => {
                let header_proof = receipt
                    .header_proof
                    .as_ref()
                    .ok_or(TxReceiptError::Version2HeaderRequired)?;
                verify_tx_receipt_with_header_proof(
                    tx_id,
                    ledger,
                    &receipt,
                    header_proof,
                    block_hash,
                    previous_total_chunks,
                    &geometry,
                )?
            }
        };
        // Asked after the proof check. A reorg in between cannot turn the
        // orphan into Final: the trusted receipt names the block it stored.
        let status = status_from_trusted_receipt(
            verified.block_hash(),
            trust.trusted_receipt(tx_id, ledger).await?,
        )?;
        Ok(VerifiedReceipt { verified, status })
    }

    /// Fetch a receipt from `server` and verify it against a trusted version 2
    /// block hash, previous ledger chunk total, and geometry using the
    /// receipt's `header_proof` (without fetching a full block header).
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
        trusted_previous_total_chunks: u64,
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
            .header_proof
            .as_ref()
            .ok_or(TxReceiptError::Version2HeaderRequired)?;

        verify_tx_receipt_with_header_proof(
            tx_id,
            ledger,
            &receipt,
            header_proof,
            trusted_block_hash,
            trusted_previous_total_chunks,
            geometry,
        )
        .map_err(ReceiptClientError::Verify)
    }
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

    /// Parent and child are one index page, so a reorg cannot land between them.
    ///
    /// Height 0 has no parent, so it stays a single-item read. Fewer rows than
    /// the page means this height is not indexed yet.
    async fn index_lookup(
        &self,
        header: &IrysBlockHeader,
        block_hash: H256,
        ledger: DataLedger,
    ) -> Result<IndexLookup, ReceiptClientError> {
        let (child, previous_total_chunks) = if header.height == 0 {
            let items = self.index_range(0, 1).await?;
            let Some(child) = items.into_iter().next() else {
                return Ok(IndexLookup::Absent);
            };
            if child.block_hash != block_hash {
                return Ok(IndexLookup::Conflict);
            }
            (child, 0)
        } else {
            let items = self.index_range(header.height - 1, 2).await?;
            let mut iter = items.into_iter();
            let (Some(parent), Some(child)) = (iter.next(), iter.next()) else {
                return Ok(IndexLookup::Absent);
            };
            if child.block_hash != block_hash {
                return Ok(IndexLookup::Conflict);
            }
            let previous_total_chunks = indexed_previous_total(
                &parent,
                header.previous_block_hash,
                child.block_hash,
                ledger,
            )?;
            (child, previous_total_chunks)
        };
        let entry = index_ledger(&child, ledger)?;
        Ok(IndexLookup::Hit(TrustedCanonicalBlock::Indexed {
            height: header.height,
            anchor: TxRootAnchor {
                block_hash: child.block_hash,
                ledger_id: u32::from(ledger),
                tx_root: entry.tx_root,
                total_chunks: entry.total_chunks,
                previous_total_chunks,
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
    async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
        self.consensus_config()
            .await?
            .data_tree_geometry()
            .map_err(|error| missing(eyre!("trusted consensus geometry is invalid: {error}")))
    }

    async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
        Ok(self.consensus_config().await?.chain_id)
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
        let previous_total_chunks = if full_header.height == 0 {
            0
        } else {
            // The height route can miss a block the hash route still has.
            // A different hash from the height route is not replaced by the
            // hash route: that block is the canonical parent, or the data is
            // inconsistent.
            let parent = match self.header_at_height(full_header.height - 1).await? {
                Some(parent) => parent,
                None => self
                    .header_by_hash(full_header.previous_block_hash, false)
                    .await?
                    .ok_or_else(|| {
                        missing(eyre!(
                            "trusted chain has no parent of live block {block_hash}"
                        ))
                    })?,
            };
            header_previous_total(&parent, full_header.previous_block_hash, ledger)?
        };
        ledger_total(&full_header, ledger)?;
        Ok(Some(TrustedCanonicalBlock::Live {
            header: Box::new(full_header),
            previous_total_chunks,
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
        if receipt.tx_id != tx_id || receipt.ledger_id != u32::from(ledger) {
            return Err(missing(eyre!(
                "trusted receipt names tx {} ledger {} but the request was tx {tx_id} ledger {ledger}",
                receipt.tx_id,
                receipt.ledger_id
            )));
        }
        Ok(Some(TrustedReceipt {
            block_hash: receipt.block_hash,
            status: receipt.status,
        }))
    }
}

fn indexed_previous_total(
    parent: &BlockIndexItem,
    previous_block_hash: H256,
    inclusion_hash: H256,
    ledger: DataLedger,
) -> Result<u64, ReceiptClientError> {
    // The parent row has to be the header's previous block, not the inclusion.
    if parent.block_hash != previous_block_hash || parent.block_hash == inclusion_hash {
        return Err(missing(eyre!(
            "trusted block index parent {} is not the previous block of {inclusion_hash}",
            parent.block_hash
        )));
    }
    // A ledger the predecessor does not list has not started. Its total is 0.
    Ok(parent
        .ledgers
        .iter()
        .find(|entry| entry.ledger == ledger)
        .map(|entry| entry.total_chunks)
        .unwrap_or(0))
}

fn header_previous_total(
    parent: &IrysBlockHeader,
    previous_block_hash: H256,
    ledger: DataLedger,
) -> Result<u64, ReceiptClientError> {
    if parent.block_hash() != previous_block_hash {
        return Err(missing(eyre!(
            "trusted parent {} is not block {previous_block_hash}",
            parent.block_hash()
        )));
    }
    // A ledger the predecessor header does not list has not started. Its total is 0.
    Ok(parent.ledger_total_chunks(ledger))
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
    use std::time::Duration;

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
                        stream.write_all(hdr.as_bytes()).unwrap();
                        stream.write_all(&body).unwrap();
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
            status: TxReceiptStatus::Pending,
            chunk_range: None,
            header_proof: None,
        };
        let canonical = TrustedCanonicalBlock::Indexed {
            height,
            anchor: TxRootAnchor {
                block_hash,
                ledger_id,
                tx_root,
                total_chunks: 1,
                previous_total_chunks: 0,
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
        async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
            match self {
                Self::MustNotBeCalled => panic!("transport error must not read trusted geometry"),
                Self::Scripted { .. } | Self::Failing => Ok(Geometry::MAINNET),
            }
        }

        async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
            match self {
                Self::MustNotBeCalled => panic!("transport error must not read trusted chain id"),
                Self::Scripted { .. } | Self::Failing => Ok(ConsensusConfig::testing().chain_id),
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

    #[test]
    fn predecessor_ledger_totals_handle_missing_present_and_wrong_parent() {
        let (p, inc, wrong) = (
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x33),
            H256::repeat_byte(0x44),
        );
        let absent_idx = index_item(p, DataLedger::Publish, H256::repeat_byte(0x22), 9);
        assert_eq!(
            indexed_previous_total(&absent_idx, p, inc, DataLedger::Submit).unwrap(),
            0
        );
        let present_idx = index_item(p, DataLedger::Submit, H256::repeat_byte(0x22), 17);
        assert_eq!(
            indexed_previous_total(&present_idx, p, inc, DataLedger::Submit).unwrap(),
            17
        );
        assert!(matches!(
            indexed_previous_total(&absent_idx, wrong, inc, DataLedger::Submit),
            Err(ReceiptClientError::MissingTrustedData(_))
        ));

        let mut absent_hdr = IrysBlockHeader::new_mock_header();
        let absent_hash = absent_hdr.block_hash();
        absent_hdr
            .data_ledgers
            .retain(|e| e.ledger_id != u32::from(DataLedger::Submit));
        assert_eq!(
            header_previous_total(&absent_hdr, absent_hash, DataLedger::Submit).unwrap(),
            0
        );

        let mut present_hdr = IrysBlockHeader::new_mock_header();
        let present_hash = present_hdr.block_hash();
        present_hdr
            .data_ledgers
            .iter_mut()
            .find(|e| e.ledger_id == u32::from(DataLedger::Submit))
            .unwrap()
            .total_chunks = 17;
        assert_eq!(
            header_previous_total(&present_hdr, present_hash, DataLedger::Submit).unwrap(),
            17
        );
        assert!(matches!(
            header_previous_total(&absent_hdr, wrong, DataLedger::Submit),
            Err(ReceiptClientError::MissingTrustedData(_))
        ));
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
            .trusted_receipt(receipt.tx_id, DataLedger::Submit)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (trusted.block_hash, trusted.status),
            (receipt.block_hash, TxReceiptStatus::Pending)
        );
        srv.shutdown();

        for mutate in [
            |r: &mut TxReceipt| r.tx_id = H256::repeat_byte(0x02),
            |r: &mut TxReceipt| r.ledger_id = DataLedger::Publish.get_id(),
        ] {
            let mut tampered = receipt.clone();
            mutate(&mut tampered);
            let srv = serve_json(&tampered);
            let got = HttpTrustedChain::new(IrysApiClient::default(), srv.addr())
                .trusted_receipt(receipt.tx_id, DataLedger::Submit)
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
                    receipt.block_hash
                },
                canonical,
                trusted_block_hash: trusted_hash,
                trusted_status,
            };
            let srv = serve_json(&receipt);
            let got = IrysApiClient::default()
                .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.tx_id, req_l)
                .await;
            srv.shutdown();
            match expect {
                Exp::Ok(st) => {
                    let v = got.expect(label);
                    assert_eq!(
                        (v.status(), v.block_hash(), v.tx_id(), v.ledger_id()),
                        (st, receipt.block_hash, receipt.tx_id, u32::from(req_l)),
                        "{label}"
                    );
                }
                Exp::NotCanonical => assert!(
                    matches!(got, Err(ReceiptClientError::BlockNotCanonical { block_hash }) if block_hash == receipt.block_hash),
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
                    receipt.tx_id,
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
            .fetch_verified_tx_receipt(srv.addr(), &MockTrust::Failing, receipt.tx_id, S)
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

        // Parent and child index items share a single height=4&limit=2 request.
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
        assert_eq!(idx_paths, vec!["/v1/block-index?height=4&limit=2"]);
        match got {
            Some(TrustedCanonicalBlock::Indexed { height: 5, anchor }) => {
                assert_eq!(
                    (
                        anchor.block_hash,
                        anchor.ledger_id,
                        anchor.tx_root,
                        anchor.total_chunks,
                        anchor.previous_total_chunks
                    ),
                    (
                        hash,
                        u32::from(DataLedger::Submit),
                        H256::repeat_byte(0x22),
                        10,
                        9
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

        // 5. Live V1 parent missing at /block/4 falls back to parent hash route.
        let (got, _) = run(
            empty.clone(),
            (200, child_v1.clone()),
            nf.clone(),
            (200, child_v1.clone()),
            (200, child_v1.clone()),
            (200, parent_v1.clone()),
        )
        .await;
        match got.unwrap() {
            Some(TrustedCanonicalBlock::Live {
                header,
                previous_total_chunks,
            }) => {
                assert_eq!(
                    (header.height, header.block_hash(), previous_total_chunks),
                    (5, child, 9)
                );
            }
            other => panic!("expected live V1 child, got {other:?}"),
        }

        // 6. Live V2 header is reused without calling /full (even when /full is 404).
        let (got, paths) = run(
            empty.clone(),
            nf.clone(),
            (200, parent_v1.clone()),
            (200, child_v2.clone()),
            (200, child_v2),
            nf.clone(),
        )
        .await;
        match got.unwrap() {
            Some(TrustedCanonicalBlock::Live {
                header,
                previous_total_chunks,
            }) => {
                assert!(matches!(header.as_ref(), IrysBlockHeader::V2(_)));
                assert_eq!((header.block_hash(), previous_total_chunks), (child, 9));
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
        let (hash, prev) = (receipt.block_hash, H256::repeat_byte(0x11));
        let child_hdr = header_json(false, 8, hash, prev, None);
        let parent_hdr = header_json(false, 7, prev, H256::repeat_byte(0x10), None);
        let index = serde_json::to_vec(&vec![
            index_item(prev, DataLedger::Submit, H256::repeat_byte(0x22), 0),
            index_item(hash, DataLedger::Submit, H256::repeat_byte(0x22), 1),
        ])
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
            .fetch_verified_tx_receipt(serving.addr(), &trust, receipt.tx_id, DataLedger::Submit)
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
        let child_hdr = header_json(false, 11, receipt.block_hash, prev, None);
        let page = serde_json::to_vec(&vec![
            index_item(prev, ledger, H256::repeat_byte(0x22), 0),
            index_item(receipt.block_hash, ledger, tx_root, 1),
        ])
        .unwrap();
        let receipt_body = serde_json::to_vec(&receipt).unwrap();
        let h_str = receipt.block_hash.to_string();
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
                return if query_usize(target, "height") == Some(10)
                    && query_usize(target, "limit") == Some(2)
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
            .fetch_verified_tx_receipt(serving.addr(), &trust, receipt.tx_id, ledger)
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
        let expected_url = format!("/v1/tx/{}/receipt?ledger={ledger_param}", receipt.tx_id);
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
            chunk_range: None,
            header_proof,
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
        previous_total_chunks: u64,
        full_header_calls: AtomicUsize,
        header_proof_calls: AtomicUsize,
        chain_id_calls: AtomicUsize,
        trusted_receipt_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TrustedChain for LightCapableTrust {
        async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
            Ok(self.geometry)
        }

        async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
            self.chain_id_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.chain_id)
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
                    previous_total_chunks: self.previous_total_chunks,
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
                Ok(Some(TrustedCanonicalBlock::HeaderProof {
                    block_hash,
                    previous_total_chunks: self.previous_total_chunks,
                }))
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
            previous_total_chunks,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            chain_id_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_json(&receipt);
        let verified = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.tx_id, DataLedger::Submit)
            .await
            .expect("v2 receipt verifies via header proof");
        srv.shutdown();

        assert_eq!(verified.block_hash(), receipt.block_hash);
        assert_eq!(verified.tx_id(), receipt.tx_id);
        assert_eq!(verified.ledger_chunk_offset(), previous_total_chunks);
        assert_eq!(verified.status(), TxReceiptStatus::Final);
        assert_eq!(trust.header_proof_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            trust.full_header_calls.load(Ordering::SeqCst),
            0,
            "V2 receipt with headerProof must not fetch full header"
        );
        assert_eq!(
            trust.chain_id_calls.load(Ordering::SeqCst),
            0,
            "header proof verification does not need chain_id"
        );
        assert_eq!(trust.trusted_receipt_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn v1_receipt_falls_back_to_full_header_without_header_proof() {
        let (receipt, header, geometry, previous_total_chunks) = signed_receipt_fixture(false);
        assert!(receipt.header_proof.is_none());
        let trust = LightCapableTrust {
            geometry,
            chain_id: ConsensusConfig::testing().chain_id,
            header,
            previous_total_chunks,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            chain_id_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_json(&receipt);
        let verified = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.tx_id, DataLedger::Submit)
            .await
            .expect("v1 receipt falls back to full header");
        srv.shutdown();

        assert_eq!(verified.block_hash(), receipt.block_hash);
        assert_eq!(verified.tx_id(), receipt.tx_id);
        assert_eq!(verified.ledger_chunk_offset(), previous_total_chunks);
        assert_eq!(verified.status(), TxReceiptStatus::Final);
        assert_eq!(trust.header_proof_calls.load(Ordering::SeqCst), 0);
        assert_eq!(trust.full_header_calls.load(Ordering::SeqCst), 1);
        assert_eq!(trust.chain_id_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn v1_receipt_against_header_proof_only_trust_is_rejected() {
        let (receipt, _, _, previous_total_chunks) = signed_receipt_fixture(false);
        let trust = MockTrust::Scripted {
            block_hash: receipt.block_hash,
            canonical: TrustedCanonicalBlock::HeaderProof {
                block_hash: receipt.block_hash,
                previous_total_chunks,
            },
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let srv = serve_json(&receipt);
        let result = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.tx_id, DataLedger::Submit)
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
        let (mut receipt, header, geometry, previous_total_chunks) = signed_receipt_fixture(true);
        receipt
            .header_proof
            .as_mut()
            .expect("v2 header proof")
            .detail = H256::repeat_byte(0xff);
        let trust = LightCapableTrust {
            geometry,
            chain_id: ConsensusConfig::testing().chain_id,
            header,
            previous_total_chunks,
            full_header_calls: AtomicUsize::new(0),
            header_proof_calls: AtomicUsize::new(0),
            chain_id_calls: AtomicUsize::new(0),
            trusted_receipt_calls: AtomicUsize::new(0),
        };
        let srv = serve_json(&receipt);
        let result = IrysApiClient::default()
            .fetch_verified_tx_receipt(srv.addr(), &trust, receipt.tx_id, DataLedger::Submit)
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
        let verified = IrysApiClient::default()
            .fetch_verified_tx_receipt_with_header_proof(
                srv.addr(),
                v2_receipt.tx_id,
                DataLedger::Submit,
                v2_receipt.block_hash,
                previous_total_chunks,
                &geometry,
            )
            .await
            .expect("direct header-proof verification succeeds for V2");
        srv.shutdown();
        assert_eq!(verified.block_hash(), v2_receipt.block_hash);
        assert_eq!(verified.tx_id(), v2_receipt.tx_id);
        assert_eq!(verified.ledger_chunk_offset(), previous_total_chunks);

        let (v1_receipt, _, geometry, previous_total_chunks) = signed_receipt_fixture(false);
        let srv = serve_json(&v1_receipt);
        let err = IrysApiClient::default()
            .fetch_verified_tx_receipt_with_header_proof(
                srv.addr(),
                v1_receipt.tx_id,
                DataLedger::Submit,
                v1_receipt.block_hash,
                previous_total_chunks,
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
}
