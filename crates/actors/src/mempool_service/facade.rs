use crate::MempoolReadGuard;
use crate::mempool_service::{MempoolServiceMessage, TxIngressError, TxReadError};
use crate::services::ServiceSenders;
use eyre::eyre;
use irys_types::{CommitmentTransaction, DataTransactionHeader, H256};
use irys_types::{IrysAddress, SendTraced as _, Traced, TxKnownStatus};
use std::collections::HashSet;
use tokio::sync::mpsc::UnboundedSender;

#[async_trait::async_trait]
pub trait MempoolFacade: Clone + Send + Sync + 'static {
    async fn handle_data_transaction_ingress_api(
        &self,
        tx_header: DataTransactionHeader,
    ) -> Result<(), TxIngressError>;
    async fn handle_data_transaction_ingress_gossip(
        &self,
        tx_header: DataTransactionHeader,
    ) -> Result<(), TxIngressError>;
    async fn handle_commitment_transaction_ingress_api(
        &self,
        tx_header: CommitmentTransaction,
    ) -> Result<(), TxIngressError>;
    async fn handle_commitment_transaction_ingress_gossip(
        &self,
        tx_header: CommitmentTransaction,
    ) -> Result<(), TxIngressError>;
    async fn is_known_data_transaction(&self, tx_id: H256) -> Result<TxKnownStatus, TxReadError>;
    async fn is_known_commitment_transaction(
        &self,
        tx_id: H256,
    ) -> Result<TxKnownStatus, TxReadError>;

    async fn remove_from_blacklist(&self, tx_ids: Vec<H256>) -> eyre::Result<()>;

    async fn get_stake_and_pledge_whitelist(&self) -> eyre::Result<HashSet<IrysAddress>>;

    async fn update_stake_and_pledge_whitelist(
        &self,
        new_whitelist: HashSet<IrysAddress>,
    ) -> eyre::Result<()>;

    /// Returns a read guard to the internal mempool state for multi-query flows.
    ///
    /// This method mirrors the facade pattern used by `handle_ingest_ingress_proof` and
    /// `MempoolServiceMessage::GetReadGuard`. It is intended for internal/multi-query
    /// flows where multiple sequential reads are required.
    ///
    /// **Important**: Callers must not hold the guard across long-running work.
    /// Use only for short synchronous reads to avoid blocking other operations.
    ///
    /// # Errors
    ///
    /// Fails when the mempool service has stopped, for example while the node
    /// shuts down and gossip workers are still answering peers.
    async fn get_internal_read_guard(&self) -> eyre::Result<MempoolReadGuard>;
}

#[derive(Clone, Debug)]
pub struct MempoolServiceFacadeImpl {
    service: UnboundedSender<Traced<MempoolServiceMessage>>,
}

impl MempoolServiceFacadeImpl {
    pub fn new(service: UnboundedSender<Traced<MempoolServiceMessage>>) -> Self {
        Self { service }
    }

    async fn send_request<T, E>(
        &self,
        make_msg: impl FnOnce(tokio::sync::oneshot::Sender<Result<T, E>>) -> MempoolServiceMessage,
        on_send_err: impl FnOnce() -> E,
        on_recv_err: impl FnOnce() -> E,
    ) -> Result<T, E> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.service
            .send_traced(make_msg(tx))
            .map_err(|_| on_send_err())?;
        rx.await.map_err(|_| on_recv_err())?
    }

    async fn send_eyre<T>(
        &self,
        make_msg: impl FnOnce(tokio::sync::oneshot::Sender<T>) -> MempoolServiceMessage,
    ) -> eyre::Result<T> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.service
            .send_traced(make_msg(tx))
            .map_err(|send_error| eyre!("{send_error:?}"))?;
        rx.await.map_err(|recv_error| eyre!("{recv_error:?}"))
    }
}

impl From<&ServiceSenders> for MempoolServiceFacadeImpl {
    fn from(value: &ServiceSenders) -> Self {
        Self {
            service: value.mempool.clone(),
        }
    }
}

const MEMPOOL_CHANNEL_CLOSED: &str = "Mempool service dropped the request (channel closed)";

#[async_trait::async_trait]
impl MempoolFacade for MempoolServiceFacadeImpl {
    async fn handle_data_transaction_ingress_api(
        &self,
        tx_header: DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        let tx_id = tx_header.id;
        self.send_request(
            |tx| MempoolServiceMessage::IngestDataTxFromApi(tx_header, tx),
            || TxIngressError::Other(format!("Error sending TxIngressMessage for tx {tx_id}")),
            || TxIngressError::Other(MEMPOOL_CHANNEL_CLOSED.to_string()),
        )
        .await
    }

    async fn handle_data_transaction_ingress_gossip(
        &self,
        tx_header: DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        let tx_id = tx_header.id;
        self.send_request(
            |tx| MempoolServiceMessage::IngestDataTxFromGossip(tx_header, tx),
            || TxIngressError::Other(format!("Error sending TxIngressMessage for tx {tx_id}")),
            || TxIngressError::Other(MEMPOOL_CHANNEL_CLOSED.to_string()),
        )
        .await
    }

    async fn handle_commitment_transaction_ingress_api(
        &self,
        commitment_tx: CommitmentTransaction,
    ) -> Result<(), TxIngressError> {
        let tx_id = commitment_tx.id();
        self.send_request(
            |tx| MempoolServiceMessage::IngestCommitmentTxFromApi(commitment_tx, tx),
            || {
                TxIngressError::Other(format!(
                    "Error sending CommitmentTxIngressMessage for tx {tx_id}"
                ))
            },
            || TxIngressError::Other(MEMPOOL_CHANNEL_CLOSED.to_string()),
        )
        .await
    }

    async fn handle_commitment_transaction_ingress_gossip(
        &self,
        commitment_tx: CommitmentTransaction,
    ) -> Result<(), TxIngressError> {
        let tx_id = commitment_tx.id();
        self.send_request(
            |tx| MempoolServiceMessage::IngestCommitmentTxFromGossip(commitment_tx, tx),
            || {
                TxIngressError::Other(format!(
                    "Error sending CommitmentTxIngressMessage for tx {tx_id}"
                ))
            },
            || TxIngressError::Other(MEMPOOL_CHANNEL_CLOSED.to_string()),
        )
        .await
    }

    async fn is_known_data_transaction(&self, tx_id: H256) -> Result<TxKnownStatus, TxReadError> {
        self.send_request(
            |tx| MempoolServiceMessage::DataTxExists(tx_id, tx),
            || TxReadError::Other(format!("Error sending TxExistenceQuery for tx {tx_id}")),
            || TxReadError::Other(MEMPOOL_CHANNEL_CLOSED.to_string()),
        )
        .await
    }

    async fn is_known_commitment_transaction(
        &self,
        tx_id: H256,
    ) -> Result<TxKnownStatus, TxReadError> {
        self.send_request(
            |tx| MempoolServiceMessage::CommitmentTxExists(tx_id, tx),
            || TxReadError::Other(format!("Error sending TxExistenceQuery for tx {tx_id}")),
            || TxReadError::Other(MEMPOOL_CHANNEL_CLOSED.to_string()),
        )
        .await
    }

    async fn remove_from_blacklist(&self, tx_ids: Vec<H256>) -> eyre::Result<()> {
        self.send_eyre(|tx| MempoolServiceMessage::RemoveFromBlacklist(tx_ids, tx))
            .await
    }

    async fn get_stake_and_pledge_whitelist(&self) -> eyre::Result<HashSet<IrysAddress>> {
        self.send_eyre(MempoolServiceMessage::CloneStakeAndPledgeWhitelist)
            .await
    }

    async fn update_stake_and_pledge_whitelist(
        &self,
        new_whitelist: HashSet<IrysAddress>,
    ) -> eyre::Result<()> {
        self.send_eyre(|tx| MempoolServiceMessage::UpdateStakeAndPledgeWhitelist(new_whitelist, tx))
            .await
    }

    async fn get_internal_read_guard(&self) -> eyre::Result<MempoolReadGuard> {
        // Channel closure here means the mempool service has stopped; this lightweight
        // message doesn't go through the semaphore so timeout is not expected.
        self.send_eyre(MempoolServiceMessage::GetReadGuard).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use tokio::sync::mpsc::unbounded_channel;

    #[derive(Clone, Copy, Debug)]
    enum Query {
        StakeAndPledgeWhitelist,
        InternalReadGuard,
    }

    #[derive(Clone, Copy, Debug)]
    enum Stopped {
        /// The service loop has exited and dropped its receiver.
        BeforeSend,
        /// The service took the message but dropped it without replying.
        BeforeReply,
    }

    async fn run(facade: &MempoolServiceFacadeImpl, query: Query) -> eyre::Result<()> {
        match query {
            Query::StakeAndPledgeWhitelist => {
                facade.get_stake_and_pledge_whitelist().await.map(drop)
            }
            Query::InternalReadGuard => facade.get_internal_read_guard().await.map(drop),
        }
    }

    /// Gossip handlers call these while the node may be shutting down, so a
    /// stopped mempool must surface as an error rather than a panic.
    #[rstest]
    #[tokio::test]
    async fn query_fails_without_panicking_once_the_mempool_has_stopped(
        #[values(Query::StakeAndPledgeWhitelist, Query::InternalReadGuard)] query: Query,
        #[values(Stopped::BeforeSend, Stopped::BeforeReply)] stopped: Stopped,
    ) {
        let (sender, mut receiver) = unbounded_channel::<Traced<MempoolServiceMessage>>();
        let facade = MempoolServiceFacadeImpl::new(sender);
        match stopped {
            Stopped::BeforeSend => drop(receiver),
            Stopped::BeforeReply => {
                tokio::spawn(async move { while receiver.recv().await.is_some() {} });
            }
        }

        assert!(run(&facade, query).await.is_err());
    }
}
