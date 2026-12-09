use std::sync::{Arc, Mutex, PoisonError};

use reth::chainspec::EthereumChainSpecParser;
use reth_chainspec::ChainSpec;
use reth_cli::chainspec::ChainSpecParser;

static PARSE_LOCK: Mutex<()> = Mutex::new(());
static PENDING_CHAIN_SPEC: Mutex<Option<Arc<ChainSpec>>> = Mutex::new(None);

struct ClearPendingGuard;

impl Drop for ClearPendingGuard {
    fn drop(&mut self) {
        *PENDING_CHAIN_SPEC
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// [`ChainSpecParser`] that injects an already-constructed Irys [`ChainSpec`] into upstream
/// Reth CLI commands (`stage unwind`, `init-state`) without mutating private command fields.
#[derive(Debug, Clone, Default)]
pub(crate) struct IrysChainSpecParser;

impl IrysChainSpecParser {
    /// Runs `parse_fn` with `chainspec` registered for the default `"irys"` chain name.
    pub(crate) fn parse_with_chainspec<T>(
        chainspec: Arc<ChainSpec>,
        parse_fn: impl FnOnce() -> T,
    ) -> T {
        let _lock = PARSE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        *PENDING_CHAIN_SPEC
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(chainspec);
        let _clear = ClearPendingGuard;
        parse_fn()
    }
}

impl ChainSpecParser for IrysChainSpecParser {
    type ChainSpec = ChainSpec;

    const SUPPORTED_CHAINS: &'static [&'static str] = &["irys"];

    fn parse(s: &str) -> eyre::Result<Arc<Self::ChainSpec>> {
        if s == "irys"
            && let Some(spec) = PENDING_CHAIN_SPEC
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .cloned()
        {
            return Ok(spec);
        }
        EthereumChainSpecParser::parse(s)
    }
}
