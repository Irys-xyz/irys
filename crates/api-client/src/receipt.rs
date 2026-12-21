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
    verify_tx_receipt, verify_tx_receipt_against_anchor,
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

        let Some(canonical) = trust.canonical_block(receipt.block_hash, ledger).await? else {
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
        };
        // Asked after the proof check. A reorg in between cannot turn the
        // orphan into Final: the trusted receipt names the block it stored.
        let status = status_from_trusted_receipt(
            verified.block_hash(),
            trust.trusted_receipt(tx_id, ledger).await?,
        )?;
        Ok(VerifiedReceipt { verified, status })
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
        if header.height == 0 {
            let items = self.index_range(0, 1).await?;
            let Some(item) = items.first() else {
                return Ok(IndexLookup::Absent);
            };
            if item.block_hash != block_hash {
                return Ok(IndexLookup::Conflict);
            }
            let entry = index_ledger(item, ledger)?;
            return Ok(IndexLookup::Hit(TrustedCanonicalBlock::Indexed {
                height: 0,
                anchor: TxRootAnchor {
                    block_hash: item.block_hash,
                    ledger_id: u32::from(ledger),
                    tx_root: entry.tx_root,
                    total_chunks: entry.total_chunks,
                    previous_total_chunks: 0,
                },
            }));
        }

        let items = self.index_range(header.height - 1, 2).await?;
        if items.len() < 2 {
            return Ok(IndexLookup::Absent);
        }
        let parent = &items[0];
        let child = &items[1];
        if child.block_hash != block_hash {
            return Ok(IndexLookup::Conflict);
        }
        let entry = index_ledger(child, ledger)?;
        let tx_root = entry.tx_root;
        let total_chunks = entry.total_chunks;
        let previous_total_chunks =
            indexed_previous_total(parent, header.previous_block_hash, child.block_hash, ledger)?;
        Ok(IndexLookup::Hit(TrustedCanonicalBlock::Indexed {
            height: header.height,
            anchor: TxRootAnchor {
                block_hash: child.block_hash,
                ledger_id: u32::from(ledger),
                tx_root,
                total_chunks,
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
    use irys_types::CombinedBlockHeader;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn missing_predecessor_ledger_entry_has_total_zero() {
        let parent = BlockIndexItem {
            block_hash: H256::repeat_byte(0x11),
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks: 9,
                tx_root: H256::repeat_byte(0x22),
                ledger: DataLedger::Publish,
            }],
        };
        let total = indexed_previous_total(
            &parent,
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x33),
            DataLedger::Submit,
        )
        .expect("a parent index item with no Submit entry has total 0");
        assert_eq!(total, 0);

        let present = BlockIndexItem {
            block_hash: H256::repeat_byte(0x11),
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks: 17,
                tx_root: H256::repeat_byte(0x22),
                ledger: DataLedger::Submit,
            }],
        };
        assert_eq!(
            indexed_previous_total(
                &present,
                H256::repeat_byte(0x11),
                H256::repeat_byte(0x33),
                DataLedger::Submit,
            )
            .expect("present predecessor total"),
            17
        );

        let wrong_parent = indexed_previous_total(
            &parent,
            H256::repeat_byte(0x44),
            H256::repeat_byte(0x33),
            DataLedger::Submit,
        );
        assert!(
            matches!(wrong_parent, Err(ReceiptClientError::MissingTrustedData(_))),
            "a different parent hash is not total 0: {wrong_parent:?}"
        );
    }

    #[test]
    fn missing_predecessor_header_ledger_has_total_zero() {
        let mut parent = IrysBlockHeader::new_mock_header();
        let parent_hash = parent.block_hash();
        parent
            .data_ledgers
            .retain(|entry| entry.ledger_id != u32::from(DataLedger::Submit));
        let total = header_previous_total(&parent, parent_hash, DataLedger::Submit)
            .expect("a parent header with no Submit ledger has total 0");
        assert_eq!(total, 0);

        let mut present = IrysBlockHeader::new_mock_header();
        let present_hash = present.block_hash();
        let submit = present
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("mock header has a Submit ledger");
        submit.total_chunks = 17;
        assert_eq!(
            header_previous_total(&present, present_hash, DataLedger::Submit)
                .expect("present predecessor total"),
            17
        );

        let wrong_parent =
            header_previous_total(&parent, H256::repeat_byte(0x44), DataLedger::Submit);
        assert!(
            matches!(wrong_parent, Err(ReceiptClientError::MissingTrustedData(_))),
            "a different parent hash is not total 0: {wrong_parent:?}"
        );
    }

    #[tokio::test]
    async fn derived_index_tip_does_not_lead_a_pending_height() {
        // Tip 15, tree depth 4, and migration depth 1 used to derive 12.
        // That marked height 11 final. The trusted receipt says pending.
        let (receipt, _, _) = indexed_submit(11);
        let body = serde_json::to_vec(&receipt).expect("receipt json");
        let addr = serve_json(body);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let trusted = trust
            .trusted_receipt(receipt.tx_id, DataLedger::Submit)
            .await
            .expect("trusted receipt")
            .expect("the trusted node still includes the transaction");
        assert_eq!(trusted.block_hash, receipt.block_hash);
        assert_eq!(trusted.status, TxReceiptStatus::Pending);
    }

    #[tokio::test]
    async fn trusted_receipt_rejects_a_different_transaction() {
        let (receipt, _, _) = indexed_submit(8);
        let mut other = receipt.clone();
        other.tx_id = H256::repeat_byte(0x02);
        let addr = serve_json(serde_json::to_vec(&other).expect("receipt json"));
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust
            .trusted_receipt(receipt.tx_id, DataLedger::Submit)
            .await;
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "a receipt for another transaction is not this request: {got:?}"
        );
    }

    #[tokio::test]
    async fn trusted_receipt_rejects_a_different_ledger() {
        let (receipt, _, _) = indexed_submit(8);
        let mut other = receipt.clone();
        other.ledger_id = DataLedger::Publish.get_id();
        let addr = serve_json(serde_json::to_vec(&other).expect("receipt json"));
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust
            .trusted_receipt(receipt.tx_id, DataLedger::Submit)
            .await;
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "a Publish receipt is not the Submit request: {got:?}"
        );
    }

    /// One response per body, then the thread exits. The caller joins it.
    /// A short count fails the accept wait instead of blocking until process exit.
    fn serve(bodies: Vec<Vec<u8>>) -> (u16, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let handle = std::thread::spawn(move || {
            let mut served = 0_usize;
            for body in bodies {
                let started = Instant::now();
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                started.elapsed() < Duration::from_secs(2),
                                "timed out waiting for request {served}"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                stream.set_nonblocking(false).expect("blocking");
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("timeout");
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 1024];
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(count) => {
                            buf.extend_from_slice(&tmp[..count]);
                            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                || error.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            break;
                        }
                        Err(error) => panic!("read request: {error}"),
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).expect("headers");
                stream.write_all(&body).expect("body");
                served += 1;
            }
            served
        });
        (port, handle)
    }

    #[tokio::test]
    async fn http_trust_reads_geometry() {
        let config = ConsensusConfig::testing();
        let config_body = serde_json::to_vec(&Canonical(config.clone())).expect("config json");
        // One config read. Join so a spare accept cannot outlive the test.
        let (port, server) = serve(vec![config_body]);
        let trust = HttpTrustedChain::new(
            IrysApiClient::default(),
            format!("127.0.0.1:{port}").parse().expect("addr"),
        );

        let geometry = trust.geometry().await.expect("geometry");
        assert_eq!(geometry, config.data_tree_geometry().expect("geometry"));
        assert_eq!(server.join().expect("geometry server"), 1);
    }

    /// One indexed Submit inclusion. The anchor matches the receipt. Height is
    /// not final by itself; the scripted trust decides what finality it reports.
    fn indexed_submit(height: u64) -> (irys_types::TxReceipt, TrustedCanonicalBlock, Geometry) {
        indexed_inclusion(DataLedger::Submit, height)
    }

    fn indexed_inclusion(
        ledger: DataLedger,
        height: u64,
    ) -> (irys_types::TxReceipt, TrustedCanonicalBlock, Geometry) {
        let geometry = Geometry::MAINNET;
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x01);
        tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x07));
        tx.data_size = geometry.chunk_size();
        tx.prefix_size = 32;
        tx.metadata_format = 1;
        let ledger_id = u32::from(ledger);
        let (tx_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .expect("one-leaf tx root");
        let block_hash = H256::repeat_byte(0x44);
        let receipt = irys_types::TxReceipt {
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
        };
        let canonical = TrustedCanonicalBlock::Indexed {
            height,
            anchor: irys_types::TxRootAnchor {
                block_hash,
                ledger_id,
                tx_root,
                total_chunks: 1,
                previous_total_chunks: 0,
            },
        };
        (receipt, canonical, geometry)
    }

    fn serve_json(body: Vec<u8>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("timeout");
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 1024];
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(count) => {
                        buf.extend_from_slice(&tmp[..count]);
                        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        break;
                    }
                    Err(error) => panic!("read request: {error}"),
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).expect("headers");
            stream.write_all(&body).expect("body");
        });
        addr
    }

    /// Canonical view and the trusted node's own receipt, which can disagree.
    struct ScriptedTrust {
        geometry: Geometry,
        block_hash: H256,
        canonical: TrustedCanonicalBlock,
        /// Block the trusted receipt route names. A different hash is the
        /// replacement after a reorg. `None` means that route has no inclusion.
        trusted_block_hash: Option<H256>,
        trusted_status: TxReceiptStatus,
    }

    #[async_trait::async_trait]
    impl TrustedChain for ScriptedTrust {
        async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
            Ok(self.geometry)
        }

        async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
            Ok(ConsensusConfig::testing().chain_id)
        }

        async fn canonical_block(
            &self,
            block_hash: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            if block_hash == self.block_hash {
                Ok(Some(self.canonical.clone()))
            } else {
                Ok(None)
            }
        }

        async fn trusted_receipt(
            &self,
            _tx_id: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
            Ok(self.trusted_block_hash.map(|block_hash| TrustedReceipt {
                block_hash,
                status: self.trusted_status,
            }))
        }
    }

    async fn fetch_scripted(
        receipt: &irys_types::TxReceipt,
        trust: &ScriptedTrust,
    ) -> Result<VerifiedReceipt, ReceiptClientError> {
        let body = serde_json::to_vec(receipt).expect("receipt json");
        let addr = serve_json(body);
        IrysApiClient::default()
            .fetch_verified_tx_receipt(addr, trust, receipt.tx_id, DataLedger::Submit)
            .await
    }

    #[tokio::test]
    async fn reorg_between_canonical_read_and_finality_is_not_final() {
        // The production change that must fail this test: combining a canonical
        // read of block A with a later finality read that no longer names A.
        let height = 8;
        let (receipt, canonical, geometry) = indexed_submit(height);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: Some(H256::repeat_byte(0x99)),
            trusted_status: TxReceiptStatus::Final,
        };
        let result = fetch_scripted(&receipt, &trust).await;
        assert!(
            matches!(
                result,
                Err(ReceiptClientError::BlockNotCanonical { block_hash })
                    if block_hash == receipt.block_hash
            ),
            "orphan must not be final when finality moves to another block: {result:?}"
        );
    }

    #[tokio::test]
    async fn finalized_height_lead_does_not_mark_a_pending_receipt_final() {
        // The old client marks Final when inclusion height <= finalized_height.
        // A leading height must not override a trusted receipt that is still pending.
        let height = 11;
        let (receipt, canonical, geometry) = indexed_submit(height);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Pending,
        };
        let got = fetch_scripted(&receipt, &trust)
            .await
            .expect("the block is still canonical");
        assert_eq!(got.status(), TxReceiptStatus::Pending);
    }

    #[tokio::test]
    async fn missing_trusted_receipt_stays_pending() {
        // Break: mapping no trusted receipt to MissingTrustedData. The trusted
        // status is final and must still be ignored when that node has no row.
        let height = 8;
        let (receipt, canonical, geometry) = indexed_submit(height);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: None,
            trusted_status: TxReceiptStatus::Final,
        };
        let got = fetch_scripted(&receipt, &trust)
            .await
            .expect("no trusted receipt stays pending");
        assert_eq!(got.status(), TxReceiptStatus::Pending);
        assert_eq!(got.block_hash(), receipt.block_hash);
        assert_eq!(got.tx_id(), receipt.tx_id);
    }

    #[tokio::test]
    async fn receding_finalized_height_does_not_hide_a_final_receipt() {
        // The old formula can move down. A trusted receipt that is already
        // final for this block must stay final.
        let height = 8;
        let (receipt, canonical, geometry) = indexed_submit(height);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let got = fetch_scripted(&receipt, &trust)
            .await
            .expect("the block is still canonical");
        assert_eq!(got.status(), TxReceiptStatus::Final);
    }

    #[tokio::test]
    async fn publish_anchor_does_not_satisfy_a_submit_request() {
        // The anchor proof checks the receipt against the anchor ledger only.
        // A Publish anchor must not pass a Submit request.
        let (receipt, canonical, geometry) = indexed_inclusion(DataLedger::Publish, 8);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let body = serde_json::to_vec(&receipt).expect("receipt json");
        let addr = serve_json(body);
        let result = IrysApiClient::default()
            .fetch_verified_tx_receipt(addr, &trust, receipt.tx_id, DataLedger::Submit)
            .await;
        assert!(
            matches!(result, Err(ReceiptClientError::MissingTrustedData(_))),
            "Publish anchor used for Submit: {result:?}"
        );
    }

    /// One trusted node. Headers agree on `header_hash`. The index child may
    /// name a different hash: that is a conflict, not a live block.
    struct IndexChain {
        height: u64,
        header_hash: H256,
        previous_hash: H256,
        index_child_hash: H256,
        parent_total: u64,
        child_total: u64,
    }

    fn serve_index_chain(chain: &IndexChain) -> RecordedServer {
        let child_header = chain_header_json(chain.height, chain.header_hash, chain.previous_hash);
        let parent_header = chain_header_json(
            chain.height.saturating_sub(1),
            chain.previous_hash,
            H256::repeat_byte(0x10),
        );
        let parent_item = chain_index_item(chain.previous_hash, chain.parent_total);
        let child_item = chain_index_item(chain.index_child_hash, chain.child_total);
        let height = chain.height;
        let header_hash = chain.header_hash.to_string();
        let previous_hash = chain.previous_hash.to_string();
        serve_recorded(move |target| {
            if target.contains("block-index") {
                let asked_height = query_usize(target, "height");
                let limit = query_usize(target, "limit");
                let child_height = usize::try_from(height).expect("height fits");
                let items: Vec<&BlockIndexItem> = match (asked_height, limit) {
                    (Some(h), Some(1)) if h == child_height => vec![&child_item],
                    (Some(h), Some(1)) if height > 0 && h + 1 == child_height => {
                        vec![&parent_item]
                    }
                    (Some(h), Some(2)) if height > 0 && h + 1 == child_height => {
                        vec![&parent_item, &child_item]
                    }
                    _ => vec![],
                };
                return (200, serde_json::to_vec(&items).expect("index json"));
            }
            if target.contains("/full") {
                return (200, child_header.clone());
            }
            let segment = target
                .split('?')
                .next()
                .unwrap_or(target)
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("");
            if segment == height.to_string() || segment == header_hash {
                return (200, child_header.clone());
            }
            if height > 0 && (segment == (height - 1).to_string() || segment == previous_hash) {
                return (200, parent_header.clone());
            }
            (404, Vec::new())
        })
    }

    fn chain_header_json(height: u64, block_hash: H256, previous: H256) -> Vec<u8> {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.block_hash = block_hash;
        header.previous_block_hash = previous;
        serde_json::to_vec(&CombinedBlockHeader {
            irys: header,
            execution: Default::default(),
        })
        .expect("header json")
    }

    fn chain_index_item(block_hash: H256, total_chunks: u64) -> BlockIndexItem {
        BlockIndexItem {
            block_hash,
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks,
                tx_root: H256::repeat_byte(0x22),
                ledger: DataLedger::Submit,
            }],
        }
    }

    fn query_usize(target: &str, key: &str) -> Option<usize> {
        let (_, query) = target.split_once('?')?;
        for pair in query.split('&') {
            if let Some((name, value)) = pair.split_once('=')
                && name == key
            {
                return value.parse().ok();
            }
        }
        None
    }

    /// Stays up until [`RecordedServer::shutdown`]. Drop stops the thread and joins it.
    struct RecordedServer {
        addr: std::net::SocketAddr,
        paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl RecordedServer {
        fn addr(&self) -> std::net::SocketAddr {
            self.addr
        }

        fn paths(&self) -> Vec<String> {
            self.paths.lock().expect("paths").clone()
        }

        fn shutdown(mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                handle.join().expect("recorded server");
            }
        }
    }

    impl Drop for RecordedServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve_recorded(respond: impl Fn(&str) -> (u16, Vec<u8>) + Send + 'static) -> RecordedServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let paths = Arc::new(Mutex::new(Vec::new()));
        let recorded_paths = Arc::clone(&paths);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        listener.set_nonblocking(true).expect("nonblocking");
        let handle = std::thread::spawn(move || {
            loop {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .expect("timeout");
                        let mut buf = Vec::new();
                        let mut tmp = [0_u8; 2048];
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(count) => {
                                    buf.extend_from_slice(&tmp[..count]);
                                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(error)
                                    if error.kind() == std::io::ErrorKind::WouldBlock
                                        || error.kind() == std::io::ErrorKind::TimedOut =>
                                {
                                    break;
                                }
                                Err(error) => panic!("read request: {error}"),
                            }
                        }
                        let text = String::from_utf8_lossy(&buf);
                        let target = text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_string();
                        recorded_paths.lock().expect("paths").push(target.clone());
                        let (status, body) = respond(&target);
                        let reason = if status == 200 { "OK" } else { "ERR" };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        stream.write_all(header.as_bytes()).expect("headers");
                        stream.write_all(&body).expect("body");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept: {error}"),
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

    #[tokio::test]
    async fn conflicting_index_row_is_not_a_live_block() {
        // A different hash in the index row must not fall through to the live
        // header. The old client requests /full and returns that header.
        let chain = IndexChain {
            height: 5,
            header_hash: H256::repeat_byte(0x44),
            previous_hash: H256::repeat_byte(0x11),
            index_child_hash: H256::repeat_byte(0x55),
            parent_total: 9,
            child_total: 10,
        };
        let recorded = serve_index_chain(&chain);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), recorded.addr());
        let got = trust
            .canonical_block(chain.header_hash, DataLedger::Submit)
            .await;
        let paths = recorded.paths();
        recorded.shutdown();
        assert!(
            matches!(got, Ok(None)),
            "index hash {:#x} is not the header: {got:?} paths {paths:?}",
            chain.index_child_hash,
        );
        assert!(
            paths.iter().all(|path| !path.contains("/full")),
            "a conflicting index row must not fetch the live header: {paths:?}"
        );
    }

    #[tokio::test]
    async fn conflicting_index_row_at_height_zero_is_not_a_live_block() {
        let chain = IndexChain {
            height: 0,
            header_hash: H256::repeat_byte(0x44),
            previous_hash: H256::repeat_byte(0x11),
            index_child_hash: H256::repeat_byte(0x55),
            parent_total: 0,
            child_total: 1,
        };
        let recorded = serve_index_chain(&chain);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), recorded.addr());
        let got = trust
            .canonical_block(chain.header_hash, DataLedger::Submit)
            .await;
        let paths = recorded.paths();
        recorded.shutdown();
        assert!(
            matches!(got, Ok(None)),
            "genesis index hash differs from the header: {got:?} paths {paths:?}",
        );
        assert!(
            paths.iter().all(|path| !path.contains("/full")),
            "a conflicting genesis index row must not fetch the live header: {paths:?}"
        );
    }

    #[tokio::test]
    async fn parent_and_child_index_items_share_one_request() {
        // Parent and child come from one window: height h-1, limit 2.
        // Two limit=1 reads can observe different forks.
        let chain = IndexChain {
            height: 5,
            header_hash: H256::repeat_byte(0x44),
            previous_hash: H256::repeat_byte(0x11),
            index_child_hash: H256::repeat_byte(0x44),
            parent_total: 9,
            child_total: 10,
        };
        let recorded = serve_index_chain(&chain);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), recorded.addr());
        let got = trust
            .canonical_block(chain.header_hash, DataLedger::Submit)
            .await
            .expect("canonical block");
        let paths = recorded.paths();
        recorded.shutdown();
        let index_paths: Vec<_> = paths
            .iter()
            .filter(|path| path.contains("block-index"))
            .cloned()
            .collect();
        assert_eq!(
            index_paths,
            vec![format!("/v1/block-index?height=4&limit=2")],
            "parent and child must share one index read, saw {paths:?}"
        );
        match got {
            Some(TrustedCanonicalBlock::Indexed { height, anchor }) => {
                assert_eq!(height, 5);
                assert_eq!(anchor.block_hash, chain.header_hash);
                assert_eq!(anchor.ledger_id, u32::from(DataLedger::Submit));
                assert_eq!(anchor.tx_root, H256::repeat_byte(0x22));
                assert_eq!(anchor.total_chunks, 10);
                assert_eq!(anchor.previous_total_chunks, 9);
            }
            other => panic!("expected the indexed anchor, got {other:?}"),
        }
    }

    fn submit_header(height: u64, block_hash: H256, previous: H256, submit_total: u64) -> Vec<u8> {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.block_hash = block_hash;
        header.previous_block_hash = previous;
        let submit = header
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("mock header has a Submit ledger");
        submit.total_chunks = submit_total;
        serde_json::to_vec(&CombinedBlockHeader {
            irys: header,
            execution: Default::default(),
        })
        .expect("header json")
    }

    #[tokio::test]
    async fn known_hash_with_missing_height_is_missing_data() {
        // The hash route has the block. The height route does not, during a
        // migration lag. That is a gap, not proof the block left the chain.
        let hash = H256::repeat_byte(0x44);
        let header = submit_header(7, hash, H256::repeat_byte(0x11), 1);
        let hash_path = hash.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains(&hash_path) && !target.contains("/full") {
                (200, header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(hash, DataLedger::Submit).await;
        recorded.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "a height gap is not an absent block: {got:?}"
        );
    }

    #[tokio::test]
    async fn height_route_naming_another_block_stays_not_canonical() {
        let asked = H256::repeat_byte(0x44);
        let other = H256::repeat_byte(0x55);
        let asked_header = submit_header(5, asked, H256::repeat_byte(0x11), 1);
        let other_header = submit_header(5, other, H256::repeat_byte(0x11), 1);
        let asked_path = asked.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("/full") || target.contains(&asked_path) {
                (200, asked_header.clone())
            } else if target.contains("/block/5") {
                (200, other_header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(asked, DataLedger::Submit).await;
        let paths = recorded.paths();
        recorded.shutdown();
        assert!(
            matches!(got, Ok(None)),
            "a different hash at that height is not canonical: {got:?} paths {paths:?}"
        );
        assert!(
            paths.iter().all(|path| !path.contains("/full")),
            "a conflicting height must not fall through to the live header: {paths:?}"
        );
    }

    #[tokio::test]
    async fn live_parent_missing_at_its_height_is_read_by_hash() {
        let child = H256::repeat_byte(0x44);
        let parent = H256::repeat_byte(0x11);
        let child_header = submit_header(5, child, parent, 10);
        let parent_header = submit_header(4, parent, H256::repeat_byte(0x10), 9);
        let child_path = child.to_string();
        let parent_path = parent.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("block-index") {
                (200, b"[]".to_vec())
            } else if target.contains("/block/4") {
                (404, Vec::new())
            } else if target.contains(&parent_path) {
                (200, parent_header.clone())
            } else if target.contains(&child_path) || target.contains("/block/5") {
                (200, child_header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust
            .canonical_block(child, DataLedger::Submit)
            .await
            .expect("parent is available by hash");
        recorded.shutdown();
        match got {
            Some(TrustedCanonicalBlock::Live {
                header,
                previous_total_chunks,
            }) => {
                assert_eq!(header.height, 5);
                assert_eq!(header.block_hash(), child);
                assert_eq!(previous_total_chunks, 9);
            }
            other => panic!("expected the live child with parent total 9, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn empty_trusted_block_body_is_missing_data() {
        let hash = H256::repeat_byte(0x44);
        let recorded = serve_recorded(|_| (200, b" \n".to_vec()));
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(hash, DataLedger::Submit).await;
        recorded.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "an empty block body is not an absent block: {got:?}"
        );
    }

    #[tokio::test]
    async fn empty_receipt_body_is_fetch_not_not_found() {
        let (receipt, canonical, geometry) = indexed_submit(3);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Pending,
        };
        let recorded = serve_recorded(|_| (200, b" \n".to_vec()));
        let addr = recorded.addr();
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(addr, &trust, receipt.tx_id, DataLedger::Submit)
            .await;
        recorded.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::Fetch(_))),
            "an empty receipt body is not NotFound: {got:?}"
        );
    }

    #[tokio::test]
    async fn block_index_404_is_missing_data() {
        // The height is in the index route's failure, not an empty page.
        // A live header is available so the old client can still verify it.
        let child = H256::repeat_byte(0x44);
        let parent = H256::repeat_byte(0x11);
        let child_header = submit_header(5, child, parent, 10);
        let parent_header = submit_header(4, parent, H256::repeat_byte(0x10), 9);
        let child_path = child.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("block-index") {
                (404, Vec::new())
            } else if target.contains("/block/4") {
                (200, parent_header.clone())
            } else if target.contains(&child_path) || target.contains("/block/5") {
                (200, child_header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(child, DataLedger::Submit).await;
        recorded.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "a block-index 404 is not an empty index: {got:?}"
        );
    }

    #[tokio::test]
    async fn block_index_empty_body_is_missing_data() {
        let child = H256::repeat_byte(0x44);
        let parent = H256::repeat_byte(0x11);
        let child_header = submit_header(5, child, parent, 10);
        let parent_header = submit_header(4, parent, H256::repeat_byte(0x10), 9);
        let child_path = child.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("block-index") {
                (200, b" \n".to_vec())
            } else if target.contains("/block/4") {
                (200, parent_header.clone())
            } else if target.contains(&child_path) || target.contains("/block/5") {
                (200, child_header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(child, DataLedger::Submit).await;
        recorded.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "an empty block-index body is not an empty index: {got:?}"
        );
    }

    fn serve_status(status: u16, body: &'static [u8]) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("timeout");
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 1024];
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(count) => {
                        buf.extend_from_slice(&tmp[..count]);
                        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        break;
                    }
                    Err(error) => panic!("read request: {error}"),
                }
            }
            let reason = if status == 200 { "OK" } else { "ERR" };
            let header = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).expect("headers");
            stream.write_all(body).expect("body");
        });
        addr
    }

    /// A receipt transport failure must not be reclassified by the trust source.
    struct TrustMustNotBeCalled;

    #[async_trait::async_trait]
    impl TrustedChain for TrustMustNotBeCalled {
        async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
            panic!("a receipt transport error must not read trusted geometry");
        }

        async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
            panic!("a receipt transport error must not read trusted chain id");
        }

        async fn canonical_block(
            &self,
            _block_hash: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            panic!("a receipt transport error must not read the trusted chain");
        }

        async fn trusted_receipt(
            &self,
            _tx_id: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
            panic!("a receipt transport error must not read the trusted receipt");
        }
    }

    struct FailingTrust;

    #[async_trait::async_trait]
    impl TrustedChain for FailingTrust {
        async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
            Ok(Geometry::MAINNET)
        }

        async fn chain_id(&self) -> Result<u64, ReceiptClientError> {
            Ok(ConsensusConfig::testing().chain_id)
        }

        async fn canonical_block(
            &self,
            _block_hash: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            Err(missing(eyre!("trusted block route returned 500")))
        }

        async fn trusted_receipt(
            &self,
            _tx_id: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
            Err(missing(eyre!("trusted receipt route returned 500")))
        }
    }

    async fn fetch_untrusted(
        addr: std::net::SocketAddr,
        trust: &impl TrustedChain,
        ledger: DataLedger,
    ) -> Result<VerifiedReceipt, ReceiptClientError> {
        let (receipt, _, _) = indexed_inclusion(ledger, 3);
        IrysApiClient::default()
            .fetch_verified_tx_receipt(addr, trust, receipt.tx_id, ledger)
            .await
    }

    #[tokio::test]
    async fn missing_receipt_is_not_found() {
        // Break: mapping HTTP 404 to Fetch, or asking the trusted node first.
        let addr = serve_status(404, b"no such tx");
        let got = fetch_untrusted(addr, &TrustMustNotBeCalled, DataLedger::Submit).await;
        assert!(
            matches!(got, Err(ReceiptClientError::NotFound)),
            "404 is NotFound: {got:?}"
        );
    }

    #[tokio::test]
    async fn receipt_server_error_is_fetch() {
        // Break: mapping HTTP 500 to NotFound or MissingTrustedData.
        let addr = serve_status(500, b"db down");
        let got = fetch_untrusted(addr, &TrustMustNotBeCalled, DataLedger::Submit).await;
        assert!(
            matches!(got, Err(ReceiptClientError::Fetch(_))),
            "500 is Fetch: {got:?}"
        );
    }

    #[tokio::test]
    async fn receipt_bad_json_is_fetch() {
        // Break: treating a 200 with unparsable JSON as NotFound.
        let addr = serve_status(200, b"{");
        let got = fetch_untrusted(addr, &TrustMustNotBeCalled, DataLedger::Submit).await;
        assert!(
            matches!(got, Err(ReceiptClientError::Fetch(_))),
            "bad JSON is Fetch: {got:?}"
        );
    }

    #[tokio::test]
    async fn trusted_chain_failure_is_missing_data() {
        // Break: turning a trusted-node error into BlockNotCanonical or Fetch.
        let (receipt, _, _) = indexed_submit(3);
        let body = serde_json::to_vec(&receipt).expect("receipt json");
        let addr = serve_json(body);
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(addr, &FailingTrust, receipt.tx_id, DataLedger::Submit)
            .await;
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "trusted failure is MissingTrustedData: {got:?}"
        );
    }

    #[tokio::test]
    async fn block_the_trusted_node_has_not_seen_is_not_canonical() {
        // The server has a receipt. The trusted node has no header for that
        // block. That is not a verified receipt.
        let (receipt, canonical, geometry) = indexed_submit(8);
        let trust = ScriptedTrust {
            geometry,
            block_hash: H256::repeat_byte(0x11),
            canonical,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let result = fetch_scripted(&receipt, &trust).await;
        assert!(
            matches!(
                result,
                Err(ReceiptClientError::BlockNotCanonical { block_hash })
                    if block_hash == receipt.block_hash
            ),
            "a block the trusted node has not seen is not canonical: {result:?}"
        );
    }

    #[tokio::test]
    async fn publish_receipt_verifies_against_a_publish_anchor() {
        // Break: ignoring the requested ledger and checking a Publish receipt
        // as Submit.
        let (receipt, canonical, geometry) = indexed_inclusion(DataLedger::Publish, 8);
        let trust = ScriptedTrust {
            geometry,
            block_hash: receipt.block_hash,
            canonical,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let body = serde_json::to_vec(&receipt).expect("receipt json");
        let addr = serve_json(body);
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(addr, &trust, receipt.tx_id, DataLedger::Publish)
            .await
            .expect("publish receipt");
        assert_eq!(got.ledger_id(), u32::from(DataLedger::Publish));
        assert_eq!(got.tx_id(), receipt.tx_id);
        assert_eq!(got.block_hash(), receipt.block_hash);
        assert_eq!(got.status(), TxReceiptStatus::Final);
    }

    fn versioned_submit_header(
        version2: bool,
        height: u64,
        block_hash: H256,
        previous: H256,
        submit_total: u64,
    ) -> Vec<u8> {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.block_hash = block_hash;
        header.previous_block_hash = previous;
        let submit = header
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("mock header has a Submit ledger");
        submit.total_chunks = submit_total;
        if version2 {
            let IrysBlockHeader::V1(inner) = header else {
                panic!("mock header is version 1");
            };
            header = IrysBlockHeader::V2(inner);
        }
        serde_json::to_vec(&CombinedBlockHeader {
            irys: header,
            execution: Default::default(),
        })
        .expect("header json")
    }

    #[tokio::test]
    async fn v2_live_header_is_reused_without_the_full_route() {
        // Version 2 does not sign the PoA chunk. The header already fetched
        // is enough. A /full miss must not fail the live path.
        let child = H256::repeat_byte(0x44);
        let parent = H256::repeat_byte(0x11);
        let child_header = versioned_submit_header(true, 5, child, parent, 10);
        let parent_header = versioned_submit_header(false, 4, parent, H256::repeat_byte(0x10), 9);
        let child_path = child.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("block-index") {
                (200, b"[]".to_vec())
            } else if target.contains("/full") {
                (404, Vec::new())
            } else if target.contains("/block/4") {
                (200, parent_header.clone())
            } else if target.contains(&child_path) || target.contains("/block/5") {
                (200, child_header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(child, DataLedger::Submit).await;
        let paths = recorded.paths();
        recorded.shutdown();
        match got {
            Ok(Some(TrustedCanonicalBlock::Live {
                header,
                previous_total_chunks,
            })) => {
                assert!(
                    matches!(header.as_ref(), IrysBlockHeader::V2(_)),
                    "live header must stay version 2"
                );
                assert_eq!(header.block_hash(), child);
                assert_eq!(previous_total_chunks, 9);
            }
            other => panic!("version 2 live header was not reused: {other:?} paths {paths:?}"),
        }
        assert!(
            paths.iter().all(|path| !path.contains("/full")),
            "version 2 must not fetch /full: {paths:?}"
        );
    }

    #[tokio::test]
    async fn v1_full_header_must_match_the_hash_header() {
        // The full header carries the signed chunk. Its height and parent
        // still have to be the header already read.
        let child = H256::repeat_byte(0x44);
        let parent = H256::repeat_byte(0x11);
        let other_parent = H256::repeat_byte(0x22);
        let plain = versioned_submit_header(false, 5, child, parent, 10);
        let full = versioned_submit_header(false, 5, child, other_parent, 10);
        let parent_header = versioned_submit_header(false, 4, parent, H256::repeat_byte(0x10), 9);
        let child_path = child.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("block-index") {
                (200, b"[]".to_vec())
            } else if target.contains("/full") {
                (200, full.clone())
            } else if target.contains("/block/4") {
                (200, parent_header.clone())
            } else if target.contains(&child_path) || target.contains("/block/5") {
                (200, plain.clone())
            } else {
                (404, Vec::new())
            }
        });
        let addr = recorded.addr();
        let trust = HttpTrustedChain::new(IrysApiClient::default(), addr);
        let got = trust.canonical_block(child, DataLedger::Submit).await;
        recorded.shutdown();
        assert!(
            matches!(got, Err(ReceiptClientError::MissingTrustedData(_))),
            "a full header with a different parent is missing data: {got:?}"
        );
    }

    /// The index names this block, but its transaction root is not the receipt's
    /// proof. Verification fails. The trusted receipt route answers 404 if asked.
    async fn fetch_submit_receipt_against_foreign_index()
    -> (Result<VerifiedReceipt, ReceiptClientError>, Vec<String>) {
        let (receipt, _, _) = indexed_submit(8);
        let block_hash = receipt.block_hash;
        let previous = H256::repeat_byte(0x11);
        let child_header = chain_header_json(8, block_hash, previous);
        let parent_header = chain_header_json(7, previous, H256::repeat_byte(0x10));
        let index = serde_json::to_vec(&vec![
            chain_index_item(previous, 0),
            chain_index_item(block_hash, 1),
        ])
        .expect("index json");
        let config = serde_json::to_vec(&Canonical(ConsensusConfig::testing())).expect("config");
        let receipt_body = serde_json::to_vec(&receipt).expect("receipt json");
        let hash_path = block_hash.to_string();
        let recorded = serve_recorded(move |target| {
            if target.contains("/network/config") {
                (200, config.clone())
            } else if target.contains("block-index") {
                (200, index.clone())
            } else if target.contains("/block/7") {
                (200, parent_header.clone())
            } else if target.contains(&hash_path) || target.contains("/block/8") {
                (200, child_header.clone())
            } else {
                (404, Vec::new())
            }
        });
        let trust_addr = recorded.addr();
        let server = serve_json(receipt_body);
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trust_addr);
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(server, &trust, receipt.tx_id, DataLedger::Submit)
            .await;
        let paths = recorded.paths();
        recorded.shutdown();
        (got, paths)
    }

    #[tokio::test]
    async fn one_verified_fetch_reads_consensus_config_once() {
        let (got, paths) = fetch_submit_receipt_against_foreign_index().await;
        let config_reads = paths
            .iter()
            .filter(|path| path.contains("/network/config"))
            .count();
        assert!(
            matches!(got, Err(ReceiptClientError::Verify(_))),
            "the fixture proof does not match the index, so verification must fail after config: {got:?} paths {paths:?}"
        );
        assert_eq!(
            config_reads, 1,
            "consensus config is read once per verified fetch: {paths:?}"
        );
    }

    #[tokio::test]
    async fn failed_proof_does_not_request_a_trusted_receipt() {
        // Break: reading the trusted receipt before the proof check. A 404
        // there is still Pending, so the fetch error stays Verify.
        let (got, paths) = fetch_submit_receipt_against_foreign_index().await;
        assert!(
            matches!(got, Err(ReceiptClientError::Verify(_))),
            "a proof that does not match the index fails verification: {got:?} paths {paths:?}"
        );
        assert!(
            paths.iter().all(|path| request_segment(path) != "receipt"),
            "a failed proof must not request the trusted receipt: {paths:?}"
        );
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

    /// One chunk proved with the testing geometry. The HTTP trust serves that
    /// same geometry, so a height check cannot fail before finality.
    fn proved_receipt(ledger: DataLedger) -> (irys_types::TxReceipt, H256) {
        let geometry = ConsensusConfig::testing()
            .data_tree_geometry()
            .expect("testing geometry");
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x01);
        tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x07));
        tx.data_size = geometry.chunk_size();
        tx.prefix_size = 0;
        tx.metadata_format = 1;
        let ledger_id = u32::from(ledger);
        let (tx_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&tx),
            geometry.chunk_size(),
        )
        .expect("one-leaf tx root");
        let receipt = irys_types::TxReceipt {
            block_hash: H256::repeat_byte(0x44),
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
        };
        (receipt, tx_root)
    }

    fn index_ledger_item(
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

    fn consensus_body(block_tree_depth: u64) -> Vec<u8> {
        let mut config = ConsensusConfig::testing();
        config.block_tree_depth = block_tree_depth;
        config.block_migration_depth = 1;
        serde_json::to_vec(&Canonical(config)).expect("config json")
    }

    fn index_tip_body(tip: u64) -> Vec<u8> {
        let info = irys_types::NodeInfo {
            height: tip,
            block_index_height: tip,
            ..irys_types::NodeInfo::default()
        };
        serde_json::to_vec(&info).expect("info json")
    }

    #[derive(Clone, Copy)]
    enum TrustedReply {
        Pending,
        Missing,
        Failed,
    }

    struct HttpFetch {
        got: Result<VerifiedReceipt, ReceiptClientError>,
        /// Trusted node.
        paths: Vec<String>,
        /// Serving node. It is untrusted and must be asked for the same ledger.
        serving_paths: Vec<String>,
        tx_id: H256,
    }

    /// Height 11 is indexed. Tip 15 with tree depth 4 and migration depth 1
    /// used to derive finalized height 12. `recede` makes a second info or
    /// config read derive a lower height.
    async fn fetch_against_index_tip(
        ledger: DataLedger,
        recede: bool,
        reply: TrustedReply,
    ) -> HttpFetch {
        const HEIGHT: u64 = 11;
        let (receipt, tx_root) = proved_receipt(ledger);
        let previous = H256::repeat_byte(0x11);
        let child_header = chain_header_json(HEIGHT, receipt.block_hash, previous);
        let page = serde_json::to_vec(&vec![
            index_ledger_item(previous, ledger, H256::repeat_byte(0x22), 0),
            index_ledger_item(receipt.block_hash, ledger, tx_root, 1),
        ])
        .expect("index json");
        let receipt_body = serde_json::to_vec(&receipt).expect("receipt json");
        let serving_body = receipt_body.clone();
        let hash_path = receipt.block_hash.to_string();
        let config_count = Arc::new(AtomicUsize::new(0));
        let info_count = Arc::new(AtomicUsize::new(0));
        let recorded = serve_recorded(move |target| {
            let segment = request_segment(target);
            if target.contains("/network/config") {
                let read = config_count.fetch_add(1, Ordering::SeqCst);
                let depth = if recede && read > 0 { 20 } else { 4 };
                return (200, consensus_body(depth));
            }
            if segment == "info" {
                let read = info_count.fetch_add(1, Ordering::SeqCst);
                let tip = if recede && read > 0 { 8 } else { 15 };
                return (200, index_tip_body(tip));
            }
            if target.contains("block-index") {
                if query_usize(target, "height") == Some(10)
                    && query_usize(target, "limit") == Some(2)
                {
                    return (200, page.clone());
                }
                return (200, b"[]".to_vec());
            }
            if segment == "receipt" {
                return match reply {
                    TrustedReply::Pending => (200, receipt_body.clone()),
                    TrustedReply::Missing => (404, Vec::new()),
                    TrustedReply::Failed => (500, b"db down".to_vec()),
                };
            }
            if segment == hash_path || segment == "11" {
                return (200, child_header.clone());
            }
            (404, Vec::new())
        });
        let trust_addr = recorded.addr();
        // The body is the Publish or Submit receipt either way. The requested
        // URL is what shows which ledger the client asked for.
        let serving = serve_recorded(move |_target| (200, serving_body.clone()));
        let trust = HttpTrustedChain::new(IrysApiClient::default(), trust_addr);
        let got = IrysApiClient::default()
            .fetch_verified_tx_receipt(serving.addr(), &trust, receipt.tx_id, ledger)
            .await;
        let serving_paths = serving.paths();
        serving.shutdown();
        let paths = recorded.paths();
        recorded.shutdown();
        HttpFetch {
            got,
            paths,
            serving_paths,
            tx_id: receipt.tx_id,
        }
    }

    fn assert_one_config_and_no_info(paths: &[String]) {
        let config_reads = paths
            .iter()
            .filter(|path| path.contains("/network/config"))
            .count();
        assert_eq!(config_reads, 1, "consensus config is read once: {paths:?}");
        assert!(
            paths.iter().all(|path| request_segment(path) != "info"),
            "the index tip is not an input: {paths:?}"
        );
    }

    fn assert_trusted_receipt_url(paths: &[String], tx_id: H256, ledger: &str) {
        let expected = format!("/v1/tx/{tx_id}/receipt?ledger={ledger}");
        let receipts: Vec<&String> = paths
            .iter()
            .filter(|path| request_segment(path) == "receipt")
            .collect();
        assert_eq!(receipts, vec![&expected], "{paths:?}");
    }

    #[tokio::test]
    async fn leading_index_tip_does_not_finalize_a_pending_receipt() {
        // Break: deriving finalized height 12 from tip 15 and reporting Final.
        let fetch = fetch_against_index_tip(DataLedger::Submit, false, TrustedReply::Pending).await;
        let got = fetch.got.expect("valid proof against the index");
        assert_eq!(got.status(), TxReceiptStatus::Pending);
        assert_one_config_and_no_info(&fetch.paths);
        assert_trusted_receipt_url(&fetch.paths, fetch.tx_id, "submit");
    }

    #[tokio::test]
    async fn receding_index_tip_does_not_finalize_a_pending_receipt() {
        // Break: a second info or config read that derives a lower height and
        // then reports Final, or that hides the trusted pending receipt.
        let fetch = fetch_against_index_tip(DataLedger::Submit, true, TrustedReply::Pending).await;
        let got = fetch.got.expect("valid proof against the index");
        assert_eq!(got.status(), TxReceiptStatus::Pending);
        assert_one_config_and_no_info(&fetch.paths);
        assert_trusted_receipt_url(&fetch.paths, fetch.tx_id, "submit");
    }

    #[tokio::test]
    async fn trusted_publish_404_after_a_valid_proof_stays_pending() {
        // Break: treating a missing trusted receipt as MissingTrustedData, or
        // asking for the Submit receipt.
        let fetch =
            fetch_against_index_tip(DataLedger::Publish, false, TrustedReply::Missing).await;
        let got = fetch.got.expect("a missing trusted receipt stays pending");
        assert_eq!(got.status(), TxReceiptStatus::Pending);
        // Break: the serving node is asked for Submit while the caller asked
        // for Publish. The fixture returns the same body for either URL.
        assert_trusted_receipt_url(&fetch.serving_paths, fetch.tx_id, "publish");
        assert_trusted_receipt_url(&fetch.paths, fetch.tx_id, "publish");
    }

    #[tokio::test]
    async fn trusted_publish_500_after_a_valid_proof_is_missing_data() {
        // Break: mapping a trusted 500 to Pending, Fetch, or NotFound.
        let fetch = fetch_against_index_tip(DataLedger::Publish, false, TrustedReply::Failed).await;
        assert!(
            matches!(fetch.got, Err(ReceiptClientError::MissingTrustedData(_))),
            "trusted 500 is missing data: {:?}",
            fetch.got
        );
        assert_trusted_receipt_url(&fetch.serving_paths, fetch.tx_id, "publish");
        assert_trusted_receipt_url(&fetch.paths, fetch.tx_id, "publish");
    }
}
