use crate::chunk_ingress_service::{
    ChunkIngressError, ChunkIngressMessage, ChunkIngressSource, CriticalChunkIngressError,
    IngressProofError,
};
use crate::services::ServiceSenders;
use irys_types::{IngressProof, SendTraced as _, Traced, chunk::UnpackedChunk};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Debug)]
pub struct ChunkIngressFacadeImpl {
    service: UnboundedSender<Traced<ChunkIngressMessage>>,
}

impl ChunkIngressFacadeImpl {
    pub fn new(service: UnboundedSender<Traced<ChunkIngressMessage>>) -> Self {
        Self { service }
    }

    async fn send_and_await<T, E>(
        &self,
        msg: ChunkIngressMessage,
        rx: tokio::sync::oneshot::Receiver<Result<T, E>>,
        subject: impl Fn() -> String,
        wrap: fn(String) -> E,
    ) -> Result<T, E> {
        self.service
            .send_traced(msg)
            .map_err(|_| wrap(format!("Error sending {}", subject())))?;
        rx.await.map_err(|_| {
            wrap(format!(
                "ChunkIngressService dropped response channel for {}",
                subject()
            ))
        })?
    }

    /// `source`: see [`ChunkIngressSource`].
    pub async fn handle_chunk_ingress(
        &self,
        chunk: UnpackedChunk,
        source: ChunkIngressSource,
    ) -> Result<(), ChunkIngressError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (root, offset) = (chunk.data_root, chunk.tx_offset);
        self.send_and_await(
            ChunkIngressMessage::IngestChunk(chunk, Some(tx), None, source),
            rx,
            move || format!("chunk data_root {root:?} tx_offset {offset}"),
            |msg| CriticalChunkIngressError::Other(msg).into(),
        )
        .await
    }

    /// Returns `true` for a final outcome and `false` when the proof can be
    /// processed again after local chain or storage state changes.
    pub async fn handle_ingest_ingress_proof(
        &self,
        ingress_proof: IngressProof,
    ) -> Result<bool, IngressProofError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (root, size) = (ingress_proof.data_root, ingress_proof.data_size);
        self.send_and_await(
            ChunkIngressMessage::IngestIngressProof(ingress_proof, tx),
            rx,
            move || format!("ingress proof data tree root {root:?}, size {size}"),
            IngressProofError::Other,
        )
        .await
    }
}

impl From<&ServiceSenders> for ChunkIngressFacadeImpl {
    fn from(value: &ServiceSenders) -> Self {
        Self {
            service: value.chunk_ingress.clone(),
        }
    }
}
