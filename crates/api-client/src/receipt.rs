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

    /// Canonical view of `block_hash` for `ledger`.
    ///
    /// `Ok(None)` means the hash is not on the trusted canonical chain.
    async fn canonical_block(
        &self,
        block_hash: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError>;

    /// Finalized height derived from the trusted node's index tip.
    async fn finalized_height(&self) -> Result<u64, ReceiptClientError>;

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
    /// The header is boxed because a full block carries the PoA chunk.
    Live {
        height: u64,
        header: Box<IrysBlockHeader>,
        previous_total_chunks: u64,
    },
}

/// Receipt values that passed the trusted check, plus finality from that chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedReceipt {
    pub block_hash: H256,
    pub ledger_id: u32,
    pub tx_id: H256,
    pub data_root: irys_types::DataRoot,
    pub data_size: u64,
    pub prefix_size: u64,
    pub metadata_format: u8,
    pub block_chunk_range: std::ops::Range<u64>,
    pub ledger_chunk_offset: u64,
    /// Final only when the trusted receipt names this block and says final.
    ///
    /// This is not the `status` field from the serving node.
    pub status: TxReceiptStatus,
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
                verify_tx_receipt_against_anchor(tx_id, &receipt, &anchor, &geometry)?
            }
            TrustedCanonicalBlock::Live {
                header,
                previous_total_chunks,
                ..
            } => verify_tx_receipt(
                tx_id,
                ledger,
                &receipt,
                &header,
                previous_total_chunks,
                &geometry,
            )?,
        };
        // Asked after the proof check. A reorg in between cannot turn the
        // orphan into Final: the trusted receipt names the block it stored.
        let status = status_from_trusted_receipt(
            verified.block_hash(),
            trust.trusted_receipt(tx_id, ledger).await?,
        )?;
        Ok(verified_receipt(verified, status))
    }
}

/// Final only when the trusted receipt names `block_hash` and says final.
///
/// A different block hash is not canonical. No trusted receipt, or a pending
/// one for this block, stays pending.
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

fn verified_receipt(verified: VerifiedTxReceipt, status: TxReceiptStatus) -> VerifiedReceipt {
    VerifiedReceipt {
        block_hash: verified.block_hash(),
        ledger_id: verified.ledger_id(),
        tx_id: verified.tx_id(),
        data_root: verified.data_root(),
        data_size: verified.data_size(),
        prefix_size: verified.prefix_size(),
        metadata_format: verified.metadata_format(),
        block_chunk_range: verified.block_chunk_range(),
        ledger_chunk_offset: verified.ledger_chunk_offset(),
        status,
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
    pub fn new(client: IrysApiClient, peer: SocketAddr) -> Self {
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

    async fn index_item(&self, height: u64) -> Result<Option<BlockIndexItem>, ReceiptClientError> {
        let query_height = usize::try_from(height).map_err(|_| {
            missing(eyre!(
                "block height {height} does not fit in a block-index query"
            ))
        })?;
        let items = self
            .client
            .get_block_index(
                self.peer,
                BlockIndexQuery {
                    height: query_height,
                    limit: 1,
                },
            )
            .await
            .map_err(missing)?;
        Ok(items.into_iter().next())
    }
}

#[async_trait::async_trait]
impl TrustedChain for HttpTrustedChain {
    async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
        self.consensus_config()
            .await?
            .data_tree_geometry()
            .map_err(|error| missing(eyre!("trusted consensus geometry is invalid: {error}")))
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
        let Some(canonical) = self.header_at_height(header.height).await? else {
            return Ok(None);
        };
        if canonical.block_hash() != block_hash {
            return Ok(None);
        }

        if let Some(item) = self.index_item(header.height).await?
            && item.block_hash == block_hash
        {
            // Copy the anchor fields before the parent read. The index item
            // borrow cannot cross that await.
            let entry = index_ledger(&item, ledger)?;
            let tx_root = entry.tx_root;
            let total_chunks = entry.total_chunks;
            let previous_total_chunks = if header.height == 0 {
                0
            } else {
                let Some(parent) = self.index_item(header.height - 1).await? else {
                    return Err(missing(eyre!(
                        "trusted block index has no parent at height {}",
                        header.height - 1
                    )));
                };
                indexed_previous_total(
                    &parent,
                    header.previous_block_hash,
                    item.block_hash,
                    ledger,
                )?
            };
            return Ok(Some(TrustedCanonicalBlock::Indexed {
                height: header.height,
                anchor: TxRootAnchor {
                    block_hash: item.block_hash,
                    ledger_id: u32::from(ledger),
                    tx_root,
                    total_chunks,
                    previous_total_chunks,
                },
            }));
        }

        // A version 1 header signs the PoA chunk. The anchor path does not need it.
        let Some(full_header) = self.header_by_hash(block_hash, true).await? else {
            return Err(missing(eyre!(
                "trusted node no longer has live block {block_hash}"
            )));
        };
        if full_header.block_hash() != block_hash {
            return Err(missing(eyre!(
                "trusted full header hash does not match the requested block"
            )));
        }
        let previous_total_chunks = if header.height == 0 {
            0
        } else {
            let Some(parent) = self.header_at_height(header.height - 1).await? else {
                return Err(missing(eyre!(
                    "trusted chain has no parent of live block {block_hash}"
                )));
            };
            header_previous_total(&parent, header.previous_block_hash, ledger)?
        };
        ledger_total(&full_header, ledger)?;
        Ok(Some(TrustedCanonicalBlock::Live {
            height: header.height,
            header: Box::new(full_header),
            previous_total_chunks,
        }))
    }

    async fn finalized_height(&self) -> Result<u64, ReceiptClientError> {
        let info = self.client.node_info(self.peer).await.map_err(missing)?;
        let config = self.consensus_config().await?;
        // The stored finalized height has no public route, and `/v1/block/finalized`
        // is not implemented. This is the height derived from the index tip.
        // It does not include the stored floor that keeps finality from moving down.
        Ok(derived_finalized_height(
            info.block_index_height,
            config.block_tree_depth,
            u64::from(config.block_migration_depth),
        ))
    }

    async fn trusted_receipt(
        &self,
        tx_id: H256,
        ledger: DataLedger,
    ) -> Result<Option<TrustedReceipt>, ReceiptClientError> {
        Ok(self
            .client
            .get_tx_receipt(self.peer, tx_id, ledger)
            .await
            .map_err(missing)?
            .map(|receipt| TrustedReceipt {
                block_hash: receipt.block_hash,
                status: receipt.status,
            }))
    }
}

/// `confirmed` is the block-index tip. The depth delta is `block_tree_depth - migration_depth`.
fn derived_finalized_height(confirmed: u64, block_tree_depth: u64, migration_depth: u64) -> u64 {
    confirmed.saturating_sub(block_tree_depth.saturating_sub(migration_depth))
}

fn indexed_previous_total(
    parent: &BlockIndexItem,
    previous_block_hash: H256,
    inclusion_hash: H256,
    ledger: DataLedger,
) -> Result<u64, ReceiptClientError> {
    // A clamped index range can repeat the inclusion block. That is not its parent.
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
    Ok(parent
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .map(|entry| entry.total_chunks)
        .unwrap_or(0))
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
    use irys_types::NodeInfo;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::time::Duration;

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

    #[test]
    fn derived_finalized_height_uses_the_index_tip_and_depths() {
        assert_eq!(derived_finalized_height(94, 18, 6), 82);
        assert_eq!(derived_finalized_height(5, 18, 6), 0);
        assert_eq!(derived_finalized_height(0, 3, 1), 0);
    }

    fn serve(config_body: &'static [u8], info_body: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for _ in 0..4 {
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
                let request = String::from_utf8_lossy(&buf);
                let body: &[u8] = if request.contains("/network/config") {
                    config_body
                } else {
                    info_body
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).expect("headers");
                stream.write_all(body).expect("body");
            }
        });
        port
    }

    #[tokio::test]
    async fn http_trust_reads_geometry_and_derived_finalized_height() {
        let config = ConsensusConfig::testing();
        let config_body = serde_json::to_vec(&Canonical(config.clone())).expect("config json");
        let info = NodeInfo {
            block_index_height: 94,
            ..NodeInfo::default()
        };
        let info_body = serde_json::to_vec(&info).expect("info json");
        // Leak the bodies for the 'static server thread. The test process ends with them.
        let config_body: &'static [u8] = Box::leak(config_body.into_boxed_slice());
        let info_body: &'static [u8] = Box::leak(info_body.into_boxed_slice());
        let port = serve(config_body, info_body);
        let trust = HttpTrustedChain::new(
            IrysApiClient::default(),
            format!("127.0.0.1:{port}").parse().expect("addr"),
        );

        let geometry = trust.geometry().await.expect("geometry");
        assert_eq!(geometry, config.data_tree_geometry().expect("geometry"));
        let expected = derived_finalized_height(
            94,
            config.block_tree_depth,
            u64::from(config.block_migration_depth),
        );
        assert_eq!(trust.finalized_height().await.expect("finalized"), expected);
    }

    /// One indexed Submit inclusion. The anchor matches the receipt. Height is
    /// not final by itself; the scripted trust decides what finality it reports.
    fn indexed_submit(height: u64) -> (irys_types::TxReceipt, TrustedCanonicalBlock, Geometry) {
        let geometry = Geometry::MAINNET;
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.id = H256::repeat_byte(0x01);
        tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x07));
        tx.data_size = geometry.chunk_size();
        tx.prefix_size = 32;
        tx.metadata_format = 1;
        let ledger_id = u32::from(DataLedger::Submit);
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

    /// Canonical view and a finalized height that can disagree with it.
    ///
    /// `saw_canonical` flips when the canonical read runs. Finality read after
    /// that returns `finalized_after`. Finality read before that returns
    /// `finalized_before`. The old client reads finality second.
    struct ScriptedTrust {
        geometry: Geometry,
        block_hash: H256,
        canonical: TrustedCanonicalBlock,
        saw_canonical: std::sync::atomic::AtomicBool,
        finalized_before: u64,
        finalized_after: u64,
        /// Block the trusted receipt route names. A different hash is the
        /// replacement after a reorg. `None` means that route has no inclusion.
        trusted_block_hash: Option<H256>,
        trusted_status: TxReceiptStatus,
    }

    #[async_trait::async_trait]
    impl TrustedChain for ScriptedTrust {
        async fn geometry(&self) -> Result<Geometry, ReceiptClientError> {
            Ok(self.geometry.clone())
        }

        async fn canonical_block(
            &self,
            block_hash: H256,
            _ledger: DataLedger,
        ) -> Result<Option<TrustedCanonicalBlock>, ReceiptClientError> {
            self.saw_canonical
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if block_hash == self.block_hash {
                Ok(Some(self.canonical.clone()))
            } else {
                Ok(None)
            }
        }

        async fn finalized_height(&self) -> Result<u64, ReceiptClientError> {
            if self.saw_canonical.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(self.finalized_after)
            } else {
                Ok(self.finalized_before)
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
            saw_canonical: std::sync::atomic::AtomicBool::new(false),
            // Not final yet if this read wins the race.
            finalized_before: height - 1,
            // A replacement block at this height is final. The canonical read
            // already returned the orphan. The old client uses this height.
            finalized_after: height,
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
            saw_canonical: std::sync::atomic::AtomicBool::new(false),
            finalized_before: height,
            finalized_after: height,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Pending,
        };
        let got = fetch_scripted(&receipt, &trust)
            .await
            .expect("the block is still canonical");
        assert_eq!(got.status, TxReceiptStatus::Pending);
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
            saw_canonical: std::sync::atomic::AtomicBool::new(false),
            finalized_before: 0,
            finalized_after: 0,
            trusted_block_hash: Some(receipt.block_hash),
            trusted_status: TxReceiptStatus::Final,
        };
        let got = fetch_scripted(&receipt, &trust)
            .await
            .expect("the block is still canonical");
        assert_eq!(got.status, TxReceiptStatus::Final);
    }
}
