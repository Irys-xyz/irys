use alloy_primitives::B256;
use clap::Parser as _;
use irys_types::NodeConfig;
use reth::beacon_consensus::EthBeaconConsensus;
use reth_chainspec::ChainSpec;
use reth_cli_commands::stage::unwind::Command;
use reth_node_ethereum::{EthEvmConfig, EthereumNode};
use std::sync::Arc;

use crate::chainspec_parser::IrysChainSpecParser;

/// Unwinds reth so that `target` (an EVM block hash) becomes its tip.
///
/// Targets by hash, not number. Validation requires an EVM block's number to
/// equal its Irys block's height, but a database written by an older build can
/// hold blocks where they differ. Unwinding to the Irys height would then remove
/// the very EVM block the startup FCU points at.
pub async fn unwind_to(
    config: &NodeConfig,
    chainspec: Arc<ChainSpec>,
    target: B256,
    runtime: reth::tasks::Runtime,
) -> eyre::Result<()> {
    // Runs standard EthereumNode unwind since unwinding doesn't need Irys-specific execution logic.
    let datadir = config.reth_data_dir();
    let datadir_str = datadir
        .to_str()
        .ok_or_else(|| eyre::eyre!("reth data dir is not valid UTF-8: {}", datadir.display()))?;
    let target_str = target.to_string();

    let cmd = IrysChainSpecParser::parse_with_chainspec(chainspec, || {
        Command::<IrysChainSpecParser>::parse_from([
            "reth",
            "--chain",
            "irys",
            "--datadir",
            datadir_str,
            "to-block",
            &target_str,
        ])
    });

    let components = |spec: Arc<ChainSpec>| {
        (
            EthEvmConfig::new(spec.clone()),
            Arc::new(EthBeaconConsensus::new(spec)),
        )
    };

    cmd.execute::<EthereumNode, _, _>(components, runtime)
        .await?;

    Ok(())
}
