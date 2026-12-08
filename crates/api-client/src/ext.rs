use crate::{ApiClient, IrysApiClient, Method};
use eyre::OptionExt as _;
pub use irys_api_server::routes::block::BlockParam;
use irys_api_server::routes::{
    anchor::AnchorResponse,
    price::PriceInfo,
    tx::{IngressStatus, PromotionStatus},
};
pub use irys_types::CombinedBlockHeader;
use irys_types::{
    Base64, BlockHash, ChunkFormat, DataCommitment, DataLedger, DataTransaction, H256,
    TxChunkOffset, TxReceipt, UnpackedChunk,
};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use tracing::debug;

/// Trait defining the interface for the extended API client
#[async_trait::async_trait]
pub trait ApiClientExt: ApiClient {
    async fn get_block_by_param(
        &self,
        peer: SocketAddr,
        param: BlockParam,
    ) -> eyre::Result<CombinedBlockHeader>;

    async fn upload_chunks(&self, peer: SocketAddr, tx: &DataTransaction) -> eyre::Result<()>;

    async fn upload_chunks_iter(
        &self,
        peer: SocketAddr,
        tx: &DataTransaction,
        mut data: impl Iterator<Item = eyre::Result<Vec<u8>>> + Send,
    ) -> eyre::Result<()>;

    async fn wait_for_promotion(
        &self,
        peer: SocketAddr,
        tx_id: H256,
        attempts: u64,
    ) -> eyre::Result<()>;

    /// `Ok(None)` when the peer responds 404.
    async fn get_ingress_status(
        &self,
        peer: SocketAddr,
        tx_id: H256,
    ) -> eyre::Result<Option<IngressStatus>>;

    /// Fetch a Submit or Publish transaction receipt. `length` is a minimum
    /// covered byte length. The server can round it up to a segment boundary.
    async fn get_tx_receipt(
        &self,
        peer: SocketAddr,
        tx_id: H256,
        ledger: DataLedger,
        length: Option<u64>,
    ) -> eyre::Result<Option<TxReceipt>>;

    async fn get_data_price(
        &self,
        peer: SocketAddr,
        ledger: DataLedger,
        data_size: u64,
    ) -> eyre::Result<PriceInfo>;

    async fn get_chunk(
        &self,
        peer: SocketAddr,
        ledger: DataLedger,
        data_commitment: DataCommitment,
        offset: u32, // data relative offset
    ) -> eyre::Result<ChunkFormat>;

    async fn get_anchor(&self, peer: SocketAddr) -> eyre::Result<BlockHash>;
}

#[async_trait::async_trait]
impl ApiClientExt for IrysApiClient {
    async fn get_block_by_param(
        &self,
        peer: SocketAddr,
        param: BlockParam,
    ) -> eyre::Result<CombinedBlockHeader> {
        let r = self
            .make_request::<CombinedBlockHeader, _>(
                peer,
                Method::GET,
                &format!("/block/{param}"),
                None::<&()>,
            )
            .await?;
        r.ok_or_eyre("unable to get block header")
    }

    async fn upload_chunks(&self, peer: SocketAddr, tx: &DataTransaction) -> eyre::Result<()> {
        for chunk in tx.data_chunks()? {
            let _response = self
                .make_request::<(), _>(peer, Method::POST, "/chunk", Some(&chunk))
                .await?;
        }

        Ok(())
    }

    async fn upload_chunks_iter(
        &self,
        peer: SocketAddr,
        tx: &DataTransaction,
        data: impl Iterator<Item = eyre::Result<Vec<u8>>> + Send,
    ) -> eyre::Result<()> {
        for (idx, data) in data.enumerate() {
            let data = data?;
            let tx_offset = TxChunkOffset::from(std::convert::TryInto::<u32>::try_into(idx)?);
            let unpacked_chunk = UnpackedChunk {
                data_tree_root: tx.header.data_tree_root,
                data_size: tx.header.data_size,
                data_path: tx.chunk_proof(tx_offset)?,
                bytes: Base64(data),
                tx_offset,
            };
            let now = Instant::now();
            let _response = self
                .make_request::<(), _>(peer, Method::POST, "/chunk", Some(&unpacked_chunk))
                .await?;
            debug!("Uploading chunk {} took {:.3?}", idx, now.elapsed());
        }

        Ok(())
    }

    async fn wait_for_promotion(
        &self,
        peer: SocketAddr,
        tx_id: H256,
        attempts: u64,
    ) -> eyre::Result<()> {
        for _i in 0..attempts {
            let status = self
                .make_request::<PromotionStatus, _>(
                    peer,
                    Method::GET,
                    &format!("/tx/{tx_id}/promotion-status"),
                    None::<&()>,
                )
                .await?;
            if status
                .map(|s| s.promotion_height.is_some())
                .unwrap_or(false)
            {
                return Ok(());
            }
            sleep(Duration::from_millis(200)).await;
        }

        Err(eyre::eyre!(
            "Tx {} did not promote after {} attempts",
            &tx_id,
            &attempts
        ))
    }

    async fn get_ingress_status(
        &self,
        peer: SocketAddr,
        tx_id: H256,
    ) -> eyre::Result<Option<IngressStatus>> {
        self.make_request(
            peer,
            Method::GET,
            &format!("/tx/{tx_id}/ingress-status"),
            None::<&()>,
        )
        .await
    }

    async fn get_tx_receipt(
        &self,
        peer: SocketAddr,
        tx_id: H256,
        ledger: DataLedger,
        length: Option<u64>,
    ) -> eyre::Result<Option<TxReceipt>> {
        let ledger = match ledger {
            DataLedger::Submit => "submit",
            DataLedger::Publish => "publish",
            _ => eyre::bail!("transaction receipts support only Submit and Publish"),
        };
        let mut url = crate::peer_base_url(peer)?;
        url.path_segments_mut()
            .map_err(|()| eyre::eyre!("peer URL cannot be a base"))?
            .pop_if_empty()
            .extend(["tx", &tx_id.to_string(), "receipt"]);
        url.query_pairs_mut().append_pair("ledger", ledger);
        if let Some(length) = length {
            url.query_pairs_mut()
                .append_pair("length", &length.to_string());
        }
        self.make_request_url(url.as_str(), Method::GET, None::<&()>)
            .await
    }

    async fn get_data_price(
        &self,
        peer: SocketAddr,
        ledger: DataLedger,
        data_size: u64,
    ) -> eyre::Result<PriceInfo> {
        let ledger_id = u32::from(ledger);
        let response = self
            .make_request(
                peer,
                Method::GET,
                &format!("/price/{ledger_id}/{data_size}"),
                None::<&()>,
            )
            .await?;
        response.ok_or_eyre("unable to get price info")
    }

    async fn get_chunk(
        &self,
        peer: SocketAddr,
        ledger_id: DataLedger,
        data_commitment: DataCommitment,
        offset: u32, // data relative offset
    ) -> eyre::Result<ChunkFormat> {
        let ledger_num = u32::from(ledger_id);
        self.make_request(
            peer,
            Method::GET,
            &format!("/chunk/data-commitment/{ledger_num}/{data_commitment}/{offset}"),
            None::<&()>,
        )
        .await?
        .ok_or_eyre("Unable to fetch chunk")
    }

    async fn get_anchor(&self, peer: SocketAddr) -> eyre::Result<BlockHash> {
        Ok(self
            .make_request::<AnchorResponse, _>(peer, Method::GET, "/anchor", None::<&()>)
            .await?
            .ok_or_eyre("Unable to fetch anchor")?
            .block_hash)
    }
}
