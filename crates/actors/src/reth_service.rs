use crate::metrics::record_reth_fcu_head_height;
use eyre::eyre;
use irys_database::DatabaseProvider;
use irys_domain::BlockTreeReadGuard;
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_types::{BlockHash, H256, RethPeerInfo, TokioServiceHandle, Traced};
use reth::{
    network::{NetworkInfo as _, Peers as _},
    providers::{BlockNumReader as _, DatabaseProviderFactory as _},
    revm::primitives::B256,
    rpc::{eth::EthApiServer as _, types::BlockNumberOrTag},
    tasks::shutdown::Shutdown,
};
use std::time::Duration;
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};
use tokio::time::Instant;
use tracing::{Instrument as _, debug, error, info, warn};

/// How often a fork-choice ack checks that Reth wrote the confirmed block to disk.
const ON_DISK_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How often a wait for Reth's disk logs a warning.
const ON_DISK_WAIT_WARN_INTERVAL: Duration = Duration::from_secs(10);
/// How long a fork-choice ack waits for Reth's disk before RethService stops the node.
/// A wait this long means Reth's persistence is stuck, not only slow.
const ON_DISK_WAIT_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct RethService {
    shutdown: Shutdown,
    cmd_rx: UnboundedReceiver<Traced<RethServiceMessage>>,
    handle: IrysRethNodeAdapter,
    db: DatabaseProvider,
    block_tree: BlockTreeReadGuard,
}

#[derive(Debug, Clone, Copy)]
pub struct ForkChoiceUpdateMessage {
    pub head_hash: BlockHash,
    pub confirmed_hash: BlockHash,
    pub finalized_hash: BlockHash,
}

#[derive(Debug)]
pub enum RethServiceMessage {
    /// Apply a fork-choice update. The ack is sent when Reth applied it and has
    /// `confirmed_hash` on disk: the block tree migrates that block into the block index
    /// after the ack, and the block index tip must be a block Reth still has after an
    /// unclean stop. A dropped `response` means the update failed.
    ForkChoice {
        update: ForkChoiceUpdateMessage,
        response: oneshot::Sender<()>,
    },
    ConnectToPeer {
        peer: RethPeerInfo,
        response: oneshot::Sender<eyre::Result<()>>,
    },
    GetPeeringInfo {
        response: oneshot::Sender<eyre::Result<RethPeerInfo>>,
    },
}

// Represents the fork-choice hashes we feed to Reth. Each field is an ancestor of `head`:
// - `head_hash`: current canonical tip (latest block we want Reth to follow).
// - `confirmed_hash`: migration/safe block, roughly `migration_depth` behind head.
// - `finalized_hash`: prune/finalized block, `block_tree_depth` behind the live head (the
//   block that has left the block tree and is therefore irreversible). On restart the head
//   rolls back to the confirmed tip, so the startup FCU's `finalized_hash` is
//   `block_tree_depth - migration_depth` behind `head_hash` (see `ForkChoiceMarkers::from_index`).
//   It never goes below the stored `irys_database::FinalizedBlock`, which is written before
//   each FCU, so `finalized_hash` never moves back across a restart or a partition recovery.
#[derive(Debug, Clone, Copy, Default)]
pub struct ForkChoiceUpdate {
    pub head_hash: B256,
    pub confirmed_hash: B256,
    pub finalized_hash: B256,
}

#[tracing::instrument(level = "trace", skip_all, err)]
async fn evm_block_hash_from_block_hash(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    irys_hash: H256,
) -> eyre::Result<B256> {
    debug!(block.hash = %irys_hash, "Resolving EVM block hash for Irys block");

    let irys_header =
        crate::block_tree_service::get_block_header(block_tree, db, irys_hash, false)?
            .ok_or_else(|| eyre!("Block header not found for hash {}", irys_hash))?;
    debug!(
        block.hash = %irys_hash,
        block.evm_block_hash = %irys_header.evm_block_hash,
        block.height = irys_header.height,
        "Resolved Irys block to EVM block"
    );
    Ok(irys_header.evm_block_hash)
}

/// Whether Reth's database (not its in-memory canonical state) holds `evm_block_hash`.
/// This is the lookup Reth's startup unwind uses to find the block index tip.
fn is_block_on_disk(adapter: &IrysRethNodeAdapter, evm_block_hash: B256) -> eyre::Result<bool> {
    Ok(adapter
        .reth_node
        .provider
        .database_provider_ro()?
        .block_number(evm_block_hash)?
        .is_some())
}

impl RethService {
    pub fn spawn_service(
        handle: IrysRethNodeAdapter,
        database_provider: DatabaseProvider,
        block_tree: BlockTreeReadGuard,
        cmd_rx: UnboundedReceiver<Traced<RethServiceMessage>>,
        runtime_handle: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        let (shutdown_signal, shutdown) = reth::tasks::shutdown::signal();

        let service = Self {
            shutdown,
            cmd_rx,
            handle,
            db: database_provider,
            block_tree,
        };

        let join_handle = runtime_handle.spawn(
            async move {
                if let Err(err) = service.run().await {
                    error!(
                        custom.error = %err,
                        "Reth service terminated with error"
                    );
                }
            }
            .in_current_span(),
        );

        TokioServiceHandle {
            name: "reth_service".to_string(),
            handle: join_handle,
            shutdown_signal,
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn run(mut self) -> eyre::Result<()> {
        info!("Starting Reth service");

        loop {
            tokio::select! {
                biased;

                _ = &mut self.shutdown => {
                    info!("Shutdown signal received for Reth service");
                    break;
                }

                command = self.cmd_rx.recv() => {
                    match command {
                        Some(traced) => {
                            let (command, parent_span) = traced.into_parts();
                            let span = tracing::trace_span!(parent: &parent_span, "reth_handle_command");
                            self.handle_command(command).instrument(span).await?;
                        }
                        None => {
                            info!("Reth service command channel closed");
                            break;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn handle_command(&mut self, command: RethServiceMessage) -> eyre::Result<()> {
        match command {
            RethServiceMessage::ForkChoice { update, response } => {
                let applied = self.handle_forkchoice(update).await?;
                self.wait_until_block_on_disk(applied.confirmed_hash)
                    .await?;
                let _ = response.send(());
            }
            RethServiceMessage::ConnectToPeer { peer, response } => {
                let result = self.connect_to_peer(peer);
                let _ = response.send(result);
            }
            RethServiceMessage::GetPeeringInfo { response } => {
                let result = self.get_peering_info();
                let _ = response.send(result);
            }
        }
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn handle_forkchoice(
        &mut self,
        update: ForkChoiceUpdateMessage,
    ) -> eyre::Result<ForkChoiceUpdate> {
        debug!(?update, "Received fork choice update command");

        let resolved = self.resolve_new_fcu(update).await?;
        self.process_fcu(resolved).await
    }

    /// Waits until Reth has `evm_block_hash` on disk, or the service shuts down. Fails
    /// after `ON_DISK_WAIT_LIMIT`, which stops the node.
    ///
    /// Reth makes a block canonical in memory when it applies a fork-choice update and
    /// writes it to disk later, on its own persistence task. Nothing else orders the
    /// block index after Reth's disk, so without this wait an unclean stop can leave the
    /// block index tip above Reth's disk tip, and the node then cannot start.
    async fn wait_until_block_on_disk(&mut self, evm_block_hash: B256) -> eyre::Result<()> {
        let handle = &self.handle;
        wait_until_on_disk_with_probe(
            evm_block_hash,
            &mut self.shutdown,
            || is_block_on_disk(handle, evm_block_hash),
            || {
                handle
                    .reth_node
                    .provider
                    .database_provider_ro()
                    .and_then(|provider| provider.best_block_number())
                    .map_err(eyre::Report::from)
            },
        )
        .await
    }

    #[tracing::instrument(level = "trace", skip_all, err, ret)]
    async fn resolve_new_fcu(
        &self,
        new_fcu: ForkChoiceUpdateMessage,
    ) -> eyre::Result<ForkChoiceUpdate> {
        debug!("Resolving new fork choice update");

        let ForkChoiceUpdateMessage {
            head_hash,
            confirmed_hash,
            finalized_hash,
        } = new_fcu;

        let evm_head_hash =
            evm_block_hash_from_block_hash(&self.block_tree, &self.db, head_hash).await?;

        let evm_confirmed_hash =
            evm_block_hash_from_block_hash(&self.block_tree, &self.db, confirmed_hash).await?;

        let evm_finalized_hash =
            evm_block_hash_from_block_hash(&self.block_tree, &self.db, finalized_hash).await?;

        Ok(ForkChoiceUpdate {
            head_hash: evm_head_hash,
            confirmed_hash: evm_confirmed_hash,
            finalized_hash: evm_finalized_hash,
        })
    }

    async fn process_fcu(&self, fcu: ForkChoiceUpdate) -> eyre::Result<ForkChoiceUpdate> {
        let ForkChoiceUpdate {
            head_hash,
            confirmed_hash,
            finalized_hash,
        } = fcu;

        tracing::debug!(
            fcu.head = %head_hash,
            fcu.confirmed = %confirmed_hash,
            fcu.finalized = %finalized_hash,
            "Updating Reth fork choice"
        );
        let handle = self.handle.clone();
        let eth_api = handle.eth_api();

        let get_blocks = async || {
            let latest_before = eth_api.block_by_number(BlockNumberOrTag::Latest, false);
            let safe_before = eth_api.block_by_number(BlockNumberOrTag::Safe, false);
            let finalized_before = eth_api.block_by_number(BlockNumberOrTag::Finalized, false);
            futures::try_join!(latest_before, safe_before, finalized_before)
        };
        let (latest_before, safe_before, finalized_before) = get_blocks().await?;

        tracing::debug!(
            eth_api.latest_block = ?latest_before.as_ref().map(|b| (b.header.number, b.header.hash)),
            eth_api.safe_block = ?safe_before.as_ref().map(|b| (b.header.number, b.header.hash)),
            eth_api.finalized_block = ?finalized_before.as_ref().map(|b| (b.header.number, b.header.hash)),
            "Reth state before fork choice update"
        );

        handle
            .update_forkchoice_full(head_hash, Some(confirmed_hash), Some(finalized_hash))
            .await
            .map_err(|e| {
                error!(
                    custom.error = %e,
                    fcu.message = ?fcu,
                    "Failed to update Reth fork choice"
                );
                eyre!("Error updating reth with forkchoice {:?} - {}", &fcu, &e)
            })?;

        debug!("Fork choice update sent to Reth, fetching current state");

        let (latest_after, safe_after, finalized_after) = get_blocks().await?;
        tracing::debug!(
            eth_api.latest_block = ?latest_after.as_ref().map(|b| (b.header.number, b.header.hash)),
            eth_api.safe_block = ?safe_after.as_ref().map(|b| (b.header.number, b.header.hash)),
            eth_api.finalized_block = ?finalized_after.as_ref().map(|b| (b.header.number, b.header.hash)),
            "Reth state after fork choice update"
        );

        let latest_after = latest_after.unwrap();
        eyre::ensure!(
            head_hash == latest_after.header.hash,
            "head hashes don't match post FCU"
        );
        eyre::ensure!(
            confirmed_hash == safe_after.unwrap().header.hash,
            "safe/confirmed hashes don't match post FCU"
        );
        eyre::ensure!(
            finalized_hash == finalized_after.unwrap().header.hash,
            "finalized hashes don't match post FCU"
        );

        record_reth_fcu_head_height(latest_after.header.number);

        Ok(fcu)
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    fn connect_to_peer(&self, peer: RethPeerInfo) -> eyre::Result<()> {
        info!(
            reth_peer.id = %peer.peer_id,
            reth_peer.address = %peer.peering_tcp_addr,
            "Connecting to peer"
        );
        self.handle
            .network
            .add_peer(peer.peer_id, peer.peering_tcp_addr);
        debug!(reth_peer.id = %peer.peer_id, "Peer connection initiated");
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    fn get_peering_info(&self) -> eyre::Result<RethPeerInfo> {
        let handle = self.handle.clone();
        let peer_id = *handle.network.peer_id();
        let local_addr = handle.network.local_addr();

        debug!(
            reth_peer.id = %peer_id,
            reth_peer.local_address = %local_addr,
            "Returning peering info"
        );

        Ok(RethPeerInfo {
            peer_id,
            peering_tcp_addr: local_addr,
        })
    }
}

/// Polls `is_on_disk` until it returns `Ok(true)`, `ON_DISK_WAIT_LIMIT` elapses,
/// or `shutdown` fires.
async fn wait_until_on_disk_with_probe<F, G>(
    evm_block_hash: B256,
    shutdown: &mut Shutdown,
    mut is_on_disk: F,
    mut disk_tip: G,
) -> eyre::Result<()>
where
    F: FnMut() -> eyre::Result<bool>,
    G: FnMut() -> eyre::Result<u64>,
{
    let started = Instant::now();
    let mut next_warning = started + ON_DISK_WAIT_WARN_INTERVAL;
    while !is_on_disk()? {
        let waited = started.elapsed();
        eyre::ensure!(
            waited < ON_DISK_WAIT_LIMIT,
            "Reth did not write block {evm_block_hash} to disk within {}s; its persistence \
             is stuck",
            ON_DISK_WAIT_LIMIT.as_secs(),
        );
        let now = Instant::now();
        if now >= next_warning {
            let reth_disk_tip = disk_tip();
            warn!(
                evm_block.hash = %evm_block_hash,
                reth.disk_tip = ?reth_disk_tip,
                waited_secs = waited.as_secs(),
                "Waiting for Reth to write the confirmed block to disk before the block index takes it"
            );
            next_warning = now + ON_DISK_WAIT_WARN_INTERVAL;
        }
        tokio::select! {
            biased;
            _ = &mut *shutdown => {
                eyre::bail!(
                    "shut down before Reth wrote block {evm_block_hash} to disk"
                );
            }
            _ = tokio::time::sleep(ON_DISK_POLL_INTERVAL) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth::tasks::shutdown::signal;

    #[tokio::test(start_paused = true)]
    async fn wait_until_on_disk_succeeds_after_delayed_persistence() {
        let (_signal, mut shutdown) = signal();
        let mut polls = 0_usize;
        wait_until_on_disk_with_probe(
            B256::repeat_byte(0x11),
            &mut shutdown,
            || {
                polls += 1;
                Ok(polls >= 4)
            },
            || Ok(10),
        )
        .await
        .expect("returns Ok once block appears on disk");
        assert_eq!(polls, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_on_disk_times_out_when_persistence_is_stuck() {
        let (_signal, mut shutdown) = signal();
        let mut tip_reads = 0_usize;
        let err = wait_until_on_disk_with_probe(
            B256::repeat_byte(0x22),
            &mut shutdown,
            || Ok(false),
            || {
                tip_reads += 1;
                Ok(42)
            },
        )
        .await
        .expect_err("must fail after ON_DISK_WAIT_LIMIT");
        assert!(
            err.to_string().contains("persistence is stuck"),
            "unexpected timeout error: {err}"
        );
        assert!(
            tip_reads >= 5,
            "expected periodic warnings during 60s wait, got {tip_reads}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_on_disk_aborts_on_shutdown() {
        let (signal, mut shutdown) = signal();
        tokio::spawn(async move {
            tokio::time::sleep(ON_DISK_POLL_INTERVAL * 2).await;
            signal.fire();
        });
        let err = wait_until_on_disk_with_probe(
            B256::repeat_byte(0x33),
            &mut shutdown,
            || Ok(false),
            || Ok(0),
        )
        .await
        .expect_err("must fail when shutdown fires mid-wait");
        assert!(
            err.to_string().contains("shut down before Reth wrote"),
            "unexpected shutdown error: {err}"
        );
    }
}
