use std::cell::RefCell;
use std::sync::Arc;

use reth::chainspec::EthereumChainSpecParser;
use reth_chainspec::ChainSpec;
use reth_cli::chainspec::ChainSpecParser;

thread_local! {
    static PENDING_CHAIN_SPEC: RefCell<Option<Arc<ChainSpec>>> = const { RefCell::new(None) };
}

struct ClearPendingGuard;

impl Drop for ClearPendingGuard {
    fn drop(&mut self) {
        PENDING_CHAIN_SPEC.with(|pending| pending.borrow_mut().take());
    }
}

/// [`ChainSpecParser`] that injects an already-constructed Irys [`ChainSpec`] into upstream
/// Reth CLI commands (`stage unwind`, `init-state`) without mutating private command fields.
#[derive(Debug, Clone, Default)]
pub(crate) struct IrysChainSpecParser;

impl IrysChainSpecParser {
    /// Runs `parse_fn` with `chainspec` registered for the `"irys"` chain name.
    pub(crate) fn parse_with_chainspec<T>(
        chainspec: Arc<ChainSpec>,
        parse_fn: impl FnOnce() -> T,
    ) -> T {
        PENDING_CHAIN_SPEC.with(|pending| {
            *pending.borrow_mut() = Some(chainspec);
        });
        let _clear = ClearPendingGuard;
        parse_fn()
    }
}

impl ChainSpecParser for IrysChainSpecParser {
    type ChainSpec = ChainSpec;

    const SUPPORTED_CHAINS: &'static [&'static str] = &["irys"];

    fn parse(s: &str) -> eyre::Result<Arc<Self::ChainSpec>> {
        if s == "irys"
            && let Some(spec) = PENDING_CHAIN_SPEC.with(|pending| pending.borrow().clone())
        {
            return Ok(spec);
        }
        EthereumChainSpecParser::parse(s)
    }
}
