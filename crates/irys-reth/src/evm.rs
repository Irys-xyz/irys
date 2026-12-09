use core::convert::Infallible;
use std::sync::Arc;

use alloy_consensus::{Block, Header, Transaction as _};
use alloy_dyn_abi::DynSolValue;
use alloy_eips::eip7685::Requests;
use alloy_eips::eip7928::{BlockAccessIndex, BlockAccessList};
use alloy_primitives::{Address, Bytes, FixedBytes, Log, LogData, U256};
use alloy_rpc_types_engine::ExecutionData;
use evm2::block::StateUpdate;
use evm2::block::ethereum::final_block_gas_used;
use evm2::ethereum::{TxEnvelope, eip1559, eip2930, eip7702, legacy};
use evm2::evm::handler::DefaultTxHandlerHooks;
use evm2::evm::{Bal, Database, Db, DynDatabase};
use evm2::interpreter::{GasTracker, InstrStop, MessageExt, MessageKind, MessageResultExt};
use evm2::registry::{HandlerError, HandlerResult, TxHandler, TxRegistry, TxRequest, handler};
use evm2::{BaseEvmTypes, Evm, EvmFeatures, SpecId, TxResult, TxStateChanges};
use reth::primitives::{SealedBlock, SealedHeader};
use reth::providers::BlockExecutionResult;
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks};
use reth_ethereum_primitives::{EthPrimitives, Receipt, TransactionSigned};
use reth_evm::precompile_cache::PrecompileCacheMap;
use reth_evm::{
    BlockAssembler, BlockAssemblerInput, BlockExecutionError, BlockExecutionOutput, BlockExecutor,
    BlockExecutorFactory, BlockValidationError, BundleState, CommitChanges, ConfigureEngineEvm,
    ConfigureEvm, EvmEnvFor, EvmFor, ExecutableTxIterator, ExecutionCtxFor, ExecutorTx, GasOutput,
    NextBlockEnvAttributes, SpecFor, TxExecutionResultFor, TxResultWithStateFor,
};
use reth_evm_ethereum::{
    EthBlockAssembler, EthBlockExecutionCtx, EthBlockExecutor, EthBlockExecutorFactory,
    EthEvmConfig, EthEvmEnv, EthTransactionResultWithState, EvmFactory, RethReceiptBuilder,
};
use thiserror::Error;
use tracing::trace;

use crate::shadow_tx::{self, ShadowTransaction};

/// Shadow-transaction validation and execution errors surfaced as `HandlerError::External`.
///
/// Reth's `EthInvalidTxError` maps `HandlerError::External` to `BlockValidationError::InvalidTx`,
/// so the engine reports payload status `INVALID` and the payload builder skips the transaction.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ShadowTxError {
    #[error("failed to decode shadow tx: {0}")]
    Decode(String),
    #[error("shadow tx balance overflow")]
    BalanceOverflow,
    #[error("account {0} does not exist for shadow tx balance decrement")]
    MissingAccount(Address),
}

/// Irys block executor that handles execution of both regular and shadow transactions.
///
/// Irys runs the Ethereum pre-block steps (`apply_pre_execution_changes` rejects withdrawals, then
/// delegates) and no Ethereum post-block step (`finish_with_prepared_block_access_list` replaces
/// the `EthBlockExecutor` version).
///
/// Parity verified against Reth `v2.12.1` / `evm2 1.0.0`:
/// - Pre-block: DAO fork drain (genesis-only, unused on Irys), EIP-4788 beacon roots (Cancun+),
///   and EIP-2935 history storage (Prague+).
/// - Post-block (skipped on Irys): EIP-6110 deposit logs, pre-merge block/ommer rewards,
///   Shanghai withdrawal credits, Prague EIP-7002/7251 request system calls, and Amsterdam
///   EIP-8282 builder deposit/exit request system calls.
///
/// At each Reth / evm2 upgrade, compare both functions upstream: adopt any new post-block steps
/// that Irys wants, and check that every new pre-block step is wanted, because it runs without a
/// change here.
#[expect(missing_debug_implementations)]
pub struct IrysBlockExecutor<'a> {
    inner: EthBlockExecutor<'a, BaseEvmTypes, &'a RethReceiptBuilder>,
}

impl<'a> IrysBlockExecutor<'a> {
    /// Access the inner block executor.
    pub const fn inner(&self) -> &EthBlockExecutor<'a, BaseEvmTypes, &'a RethReceiptBuilder> {
        &self.inner
    }

    /// Access the inner block executor mutably.
    pub const fn inner_mut(
        &mut self,
    ) -> &mut EthBlockExecutor<'a, BaseEvmTypes, &'a RethReceiptBuilder> {
        &mut self.inner
    }
}

impl<'a> BlockExecutor for IrysBlockExecutor<'a> {
    type Transaction = TransactionSigned;
    type Receipt = Receipt;
    type Evm = Evm<'a, BaseEvmTypes>;
    type TransactionResultWithState =
        EthTransactionResultWithState<BaseEvmTypes, alloy_consensus::TxType>;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.inner.set_state_hook(hook)
    }

    fn convert_block_access_list(
        block_access_list: &BlockAccessList,
    ) -> Result<Self::BlockAccessList, BlockExecutionError> {
        EthBlockExecutor::<BaseEvmTypes, &'a RethReceiptBuilder>::convert_block_access_list(
            block_access_list,
        )
    }

    fn set_block_access_list(&mut self, block_access_list: Arc<Self::BlockAccessList>) {
        self.inner.set_block_access_list(block_access_list);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.inner.set_block_access_index(index);
    }

    fn enable_block_access_list_builder(&mut self) {
        self.inner.enable_block_access_list_builder();
    }

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.inner.take_block_access_list()
    }

    /// Irys has no withdrawals: a block with any withdrawal is invalid. It is rejected here,
    /// before any transaction runs. The other pre-block steps are the Ethereum ones.
    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        if self
            .inner
            .context()
            .withdrawals
            .as_ref()
            .is_some_and(|withdrawals| !withdrawals.is_empty())
        {
            return Err(BlockValidationError::msg("Irys blocks have no withdrawals").into());
        }
        self.inner.apply_pre_execution_changes()
    }

    fn into_state(self) -> BundleState {
        self.inner.into_state()
    }

    fn validate_transaction_gas_limit(
        &mut self,
        transaction_gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        self.inner
            .validate_transaction_gas_limit(transaction_gas_limit)
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        transaction: impl ExecutorTx<Self>,
        commit: impl FnOnce(&TxResult<BaseEvmTypes>, TxStateChanges<'_>) -> CommitChanges,
    ) -> Result<Option<GasOutput>, BlockExecutionError> {
        self.inner
            .execute_transaction_with_commit_condition(transaction, commit)
    }

    fn execute_transaction_without_commit(
        &mut self,
        transaction: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        self.inner.execute_transaction_without_commit(transaction)
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        self.inner.commit_transaction(output)
    }

    fn receipts(&self) -> &[Self::Receipt] {
        self.inner.receipts()
    }

    fn finish_with_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        let (output, bal) = self.finish_with_prepared_block_access_list()?;
        Ok((output, bal.map(Into::into)))
    }

    /// Irys has no post-block steps. None of the steps in `EthBlockExecutor::finish` applies:
    /// - EIP-7685 requests (deposit logs, EIP-7002 / EIP-7251 / EIP-8282 system calls): Irys has
    ///   no requests. Every block's requests are empty, so its header carries `EMPTY_REQUESTS_HASH`.
    /// - Block and ommer rewards: Ethereum pays them only before the Merge, and Irys starts after
    ///   it.
    /// - Withdrawal credits: Irys has no withdrawals; `apply_pre_execution_changes` rejects a block
    ///   with any.
    /// - DAO-fork drain: it runs only at the activation block, which for Irys is genesis, and
    ///   genesis is never executed.
    fn finish_with_prepared_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<Bal>), BlockExecutionError> {
        let mut inner = self.inner.inner;
        let separate_block_gas = inner.evm.version().feature(EvmFeatures::EIP8037);
        let gas_used = final_block_gas_used(
            separate_block_gas,
            inner.cumulative_gas_used,
            inner.block_regular_gas_used,
            inner.block_state_gas_used,
        );
        let block_access_list = inner.evm.state_mut().take_bal_builder();
        let result = BlockExecutionResult {
            receipts: inner.receipts,
            requests: Requests::default(),
            gas_used,
            blob_gas_used: inner.blob_gas_used,
        };
        Ok((
            BlockExecutionOutput::new(result, inner.block_state.into_bundle()),
            block_access_list,
        ))
    }
}

/// Irys block assembler that ensures proper ordering and inclusion of shadow transactions.
#[derive(Debug, Clone)]
pub struct IrysBlockAssembler<ChainSpec = reth_chainspec::ChainSpec> {
    inner: EthBlockAssembler<ChainSpec>,
}

impl<ChainSpec> IrysBlockAssembler<ChainSpec> {
    /// Creates a new [`IrysBlockAssembler`].
    pub const fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self {
            inner: EthBlockAssembler::new(chain_spec),
        }
    }
}

impl<F, ChainSpec> BlockAssembler<F> for IrysBlockAssembler<ChainSpec>
where
    F: for<'a> BlockExecutorFactory<
            ExecutionCtx<'a> = EthBlockExecutionCtx<'a>,
            Transaction = TransactionSigned,
            Receipt = Receipt,
        > + 'static,
    ChainSpec: EthChainSpec + EthereumHardforks + 'static,
{
    type Block = Block<TransactionSigned>;

    fn assemble_block(
        &self,
        input: BlockAssemblerInput<'_, '_, F>,
    ) -> Result<Block<TransactionSigned>, BlockExecutionError> {
        self.inner.assemble_block(input, None, None, None)
    }
}

/// Factory for creating Irys block executors with shadow transaction support.
#[derive(Debug, Clone)]
pub struct IrysBlockExecutorFactory {
    inner: EthBlockExecutorFactory<RethReceiptBuilder, ChainSpec, IrysEvmFactory>,
}

impl IrysBlockExecutorFactory {
    /// Creates a new [`IrysBlockExecutorFactory`] with the given receipt builder, chain spec, and
    /// EVM factory.
    pub const fn new(
        receipt_builder: RethReceiptBuilder,
        spec: Arc<ChainSpec>,
        evm_factory: IrysEvmFactory,
    ) -> Self {
        Self {
            inner: EthBlockExecutorFactory::new_with_receipt_builder(
                receipt_builder,
                spec,
                evm_factory,
            ),
        }
    }

    /// Exposes the receipt builder.
    #[must_use]
    pub const fn receipt_builder(&self) -> &RethReceiptBuilder {
        self.inner.receipt_builder()
    }

    /// Exposes the chain specification.
    #[must_use]
    pub const fn spec(&self) -> &Arc<ChainSpec> {
        self.inner.chain_spec()
    }

    /// Exposes the EVM factory.
    #[must_use]
    pub const fn evm_factory(&self) -> &IrysEvmFactory {
        self.inner.evm_factory()
    }
}

impl BlockExecutorFactory for IrysBlockExecutorFactory {
    type EvmFactory = IrysEvmFactory;
    type EvmTypes = BaseEvmTypes;
    type Transaction = TransactionSigned;
    type Receipt = Receipt;
    type Evm<'a> = Evm<'a, BaseEvmTypes>;
    type EvmEnv = EthEvmEnv<BaseEvmTypes>;
    type ExecutionCtx<'a>
        = EthBlockExecutionCtx<'a>
    where
        Self: 'a;
    type Executor<'a>
        = IrysBlockExecutor<'a>
    where
        Self: 'a;

    fn create_executor<'a>(
        &'a self,
        evm: Self::Evm<'a>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a>
    where
        Self: 'a,
    {
        IrysBlockExecutor {
            inner: EthBlockExecutor::new(
                evm,
                ctx,
                self.inner.chain_spec().as_ref(),
                self.inner.receipt_builder(),
            ),
        }
    }

    fn evm_factory(&self) -> &Self::EvmFactory {
        self.inner.evm_factory()
    }

    fn evm_with_env<'a, DB>(&self, db: DB, evm_env: Self::EvmEnv) -> Self::Evm<'a>
    where
        DB: DynDatabase + 'a,
    {
        self.inner.evm_with_env(db, evm_env)
    }
}

/// Irys EVM configuration that integrates shadow transaction support.
#[derive(Debug, Clone)]
pub struct IrysEvmConfig {
    pub inner: EthEvmConfig<ChainSpec, IrysEvmFactory>,
    pub executor_factory: IrysBlockExecutorFactory,
    pub assembler: IrysBlockAssembler<ChainSpec>,
}

impl IrysEvmConfig {
    /// Creates a new [`IrysEvmConfig`] for the given chain spec.
    pub fn new(chain_spec: Arc<ChainSpec>) -> Self {
        let evm_factory = IrysEvmFactory::new();
        Self {
            inner: EthEvmConfig::new_with_evm_factory(chain_spec.clone(), evm_factory),
            assembler: IrysBlockAssembler::new(chain_spec.clone()),
            executor_factory: IrysBlockExecutorFactory::new(
                RethReceiptBuilder::default(),
                chain_spec,
                evm_factory,
            ),
        }
    }
}

impl ConfigureEngineEvm<ExecutionData> for IrysEvmConfig {
    fn evm_env_for_payload(&self, payload: &ExecutionData) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.evm_env_for_payload(payload)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a ExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        self.inner.context_for_payload(payload)
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &ExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        self.inner.tx_iterator_for_payload(payload)
    }
}

impl ConfigureEvm for IrysEvmConfig {
    type Primitives = EthPrimitives;
    type Error = Infallible;
    type NextBlockEnvCtx = NextBlockEnvAttributes;
    type BlockExecutorFactory = IrysBlockExecutorFactory;
    type BlockAssembler = IrysBlockAssembler<ChainSpec>;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.executor_factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.assembler
    }

    fn evm_with_precompile_cache<'a, DB>(
        &self,
        db: DB,
        evm_env: EvmEnvFor<Self>,
        cache_map: PrecompileCacheMap<SpecFor<Self>>,
        metrics_enabled: bool,
    ) -> EvmFor<'a, Self>
    where
        DB: Database + 'a,
    {
        self.inner
            .evm_with_precompile_cache(db, evm_env, cache_map, metrics_enabled)
    }

    fn evm_env(&self, header: &Header) -> Result<EthEvmEnv<BaseEvmTypes>, Infallible> {
        self.inner.evm_env(header)
    }

    fn next_evm_env(
        &self,
        parent: &Header,
        attributes: &NextBlockEnvAttributes,
    ) -> Result<EthEvmEnv<BaseEvmTypes>, Self::Error> {
        self.inner.next_evm_env(parent, attributes)
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<Block<TransactionSigned>>,
    ) -> Result<EthBlockExecutionCtx<'a>, Infallible>
    where
        Self: 'a,
    {
        self.inner.context_for_block(block)
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<EthBlockExecutionCtx<'_>, Infallible> {
        self.inner.context_for_next_block(parent, attributes)
    }

    fn reuses_prewarm_results(&self) -> bool {
        self.inner.reuses_prewarm_results()
    }

    fn prewarm_tx_result<'a>(
        &self,
        tx: &TransactionSigned,
        result: TxResultWithStateFor<Self>,
    ) -> Option<TxExecutionResultFor<'a, Self>>
    where
        Self: 'a,
    {
        self.inner.prewarm_tx_result(tx, result)
    }

    fn speculative_next_evm_env(
        &self,
        parent: &SealedHeader,
        beneficiary: Address,
    ) -> Option<EvmEnvFor<Self>> {
        self.inner.speculative_next_evm_env(parent, beneficiary)
    }
}

/// EVM factory for Irys that installs shadow-transaction handlers and disables EIP-4844 blobs.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct IrysEvmFactory {}

impl IrysEvmFactory {
    /// Creates a new [`IrysEvmFactory`].
    pub const fn new() -> Self {
        Self {}
    }

    /// Creates a standalone `evm2::Evm` configured with Irys's transaction registry.
    pub fn create_evm<'a, DB: Database + 'a>(
        &self,
        db: DB,
        env: EthEvmEnv<BaseEvmTypes>,
    ) -> Evm<'a, BaseEvmTypes> {
        let spec = env.spec;
        let config = self.execution_config(spec, env.version);
        let registry = self.tx_registry(spec);
        let precompiles = self.precompiles(spec);
        let mut evm = Evm::<BaseEvmTypes>::new_with_execution_config(
            config,
            spec,
            env.block,
            registry,
            Db::new(db),
            precompiles,
        );
        self.configure_evm(&mut evm);
        evm
    }
}

impl EvmFactory for IrysEvmFactory {
    type Types = BaseEvmTypes;
    type SpecId = SpecId;

    fn spec_id(&self, spec: SpecId) -> SpecId {
        spec
    }

    fn tx_registry(&self, spec: SpecId) -> TxRegistry<BaseEvmTypes, TxResult<BaseEvmTypes>> {
        irys_tx_registry(spec)
    }
}

/// Builds the Irys transaction registry for `spec_id`.
///
/// Wraps Legacy, EIP-2930, EIP-1559, and EIP-7702 handlers with shadow-transaction interception.
/// Type `3` (EIP-4844) is intentionally omitted so blob-carrying transactions are always rejected
/// with `HandlerError::UnsupportedTransactionType(3)` even when Cancun is active.
fn irys_tx_registry(spec_id: SpecId) -> TxRegistry<BaseEvmTypes, TxResult<BaseEvmTypes>> {
    let mut registry = TxRegistry::new().with_handler(
        0,
        TxEnvelope::as_legacy,
        irys_tx_handler(
            legacy::prepare_with_hooks::<BaseEvmTypes, DefaultTxHandlerHooks>,
            legacy::execute_prepared::<BaseEvmTypes, DefaultTxHandlerHooks>,
        ),
    );

    if spec_id.enables(SpecId::BERLIN) {
        registry.register(
            1,
            TxEnvelope::as_eip2930,
            irys_tx_handler(
                eip2930::prepare_with_hooks::<BaseEvmTypes, DefaultTxHandlerHooks>,
                eip2930::execute_prepared::<BaseEvmTypes, DefaultTxHandlerHooks>,
            ),
        );
    }
    if spec_id.enables(SpecId::LONDON) {
        registry.register(
            2,
            TxEnvelope::as_eip1559,
            irys_tx_handler(
                eip1559::prepare_with_hooks::<BaseEvmTypes, DefaultTxHandlerHooks>,
                eip1559::execute_prepared::<BaseEvmTypes, DefaultTxHandlerHooks>,
            ),
        );
    }
    // EIP-4844 (type 3) is intentionally unregistered: Irys keeps Cancun active but disables blobs.
    if spec_id.enables(SpecId::PRAGUE) {
        registry.register(
            4,
            TxEnvelope::as_eip7702,
            irys_tx_handler(
                eip7702::prepare_with_hooks::<BaseEvmTypes, DefaultTxHandlerHooks>,
                eip7702::execute_prepared::<BaseEvmTypes, DefaultTxHandlerHooks>,
            ),
        );
    }

    registry
}

enum PreparedIrysTx<P> {
    Shadow { log: Log, to_address: Address },
    Standard(P),
}

fn irys_tx_handler<Tx, Prepared, P, E>(
    std_prepare: P,
    std_execute: E,
) -> impl TxHandler<BaseEvmTypes, Tx, TxResult<BaseEvmTypes>>
where
    P: Fn(&mut TxRequest<'_, '_, BaseEvmTypes, Tx>) -> HandlerResult<Prepared>,
    E: Fn(TxRequest<'_, '_, BaseEvmTypes, Tx>, Prepared) -> HandlerResult<TxResult<BaseEvmTypes>>,
{
    handler(
        move |req: &mut TxRequest<'_, '_, BaseEvmTypes, Tx>| {
            let Some(to_address) = req.envelope.to() else {
                return std_prepare(req).map(PreparedIrysTx::Standard);
            };
            let shadow_tx = match shadow_tx::detect_and_decode_from_parts(
                Some(to_address),
                req.envelope.input(),
            ) {
                Ok(Some(tx)) => tx,
                Ok(None) => {
                    trace!("Not a shadow tx");
                    return std_prepare(req).map(PreparedIrysTx::Standard);
                }
                Err(e) => {
                    return Err(HandlerError::external(ShadowTxError::Decode(e.to_string())));
                }
            };

            let log = apply_shadow_tx(
                req.host,
                &shadow_tx,
                req.envelope.max_priority_fee_per_gas(),
            )?;
            Ok(PreparedIrysTx::Shadow { log, to_address })
        },
        move |req: TxRequest<'_, '_, BaseEvmTypes, Tx>, prepared: PreparedIrysTx<Prepared>| {
            match prepared {
                PreparedIrysTx::Standard(std_prepared) => std_execute(req, std_prepared),
                PreparedIrysTx::Shadow { log, to_address } => {
                    // Report a valid call frame to tracers (e.g., debug_traceTransaction / callTracer)
                    // without running EVM bytecode.
                    if req.host.inspector().is_some() {
                        let mut message = MessageExt {
                            kind: MessageKind::Call,
                            depth: req.host.initial_call_depth(),
                            gas_limit: req.envelope.gas_limit(),
                            destination: to_address,
                            call_target: to_address,
                            caller: req.tx.signer(),
                            input: req.envelope.input().clone().into(),
                            value: req.envelope.value(),
                            code_address: to_address,
                            ..MessageExt::default()
                        };
                        let halted = MessageResultExt {
                            stop: InstrStop::Return,
                            gas: GasTracker::new(0),
                            output: Bytes::new(),
                            ..MessageResultExt::default()
                        };
                        req.host.execute_halted_message(&mut message, halted)?;
                    }

                    // `Evm::finish_executed_tx` populates `TxResult::logs` from `state.take_logs()`,
                    // so emit the log through `host.log` rather than setting `TxResult::logs` directly.
                    req.host.log(log);

                    Ok(TxResult::<BaseEvmTypes> {
                        status: true,
                        total_gas_spent: 0,
                        state_gas_spent: 0,
                        refunded: 0,
                        floor_gas: 0,
                        stop: InstrStop::Return,
                        output: Bytes::new(),
                        created_address: None,
                        logs: Vec::new(),
                        ext: (),
                        ..TxResult::<BaseEvmTypes>::default()
                    })
                }
            }
        },
    )
}

/// Validates and applies a shadow transaction's priority fee and state transition on `host`.
///
/// Any error returned causes `evm2::Evm::execute_tx` to call `state.clear_transaction_state()`,
/// leaving zero partial state behind even if priority fee distribution succeeded before the
/// packet operation failed.
fn apply_shadow_tx(
    host: &mut Evm<'_, BaseEvmTypes>,
    shadow_tx: &ShadowTransaction,
    max_priority_fee_per_gas: Option<u128>,
) -> HandlerResult<Log> {
    trace!("executing shadow transaction");

    // Fee source is the EIP-1559 *envelope* tip (raw wei, not × gas), not the borsh packet.
    // CL pins this field to the generator fee (interim). HARD FORK follow-up: charge the fee
    // from the packet so the validated object is SSOT —
    // design/docs/shadow-tx-priority-fee-in-packet-hardfork.md
    let total_fee = U256::from(max_priority_fee_per_gas.unwrap_or(0));

    let fee_payer_address = match shadow_tx {
        ShadowTransaction::V1 { packet, .. } => packet.fee_payer_address(),
    };

    let is_block_reward = matches!(
        shadow_tx,
        ShadowTransaction::V1 {
            packet: shadow_tx::TransactionPacket::BlockReward(_),
            ..
        }
    );

    if is_block_reward && !total_fee.is_zero() {
        tracing::error!(
            tx.priority_fee = %total_fee,
            "Block reward transaction with non-zero priority fee"
        );
        return Err(HandlerError::PriorityFeeGreaterThanMaxFee);
    }

    let beneficiary = host.block().beneficiary;
    distribute_priority_fee(host, total_fee, fee_payer_address, beneficiary)?;
    execute_shadow_packet(host, shadow_tx, beneficiary)
}

/// Distributes shadow transaction priority fees to the block beneficiary BEFORE executing the
/// shadow packet.
fn distribute_priority_fee(
    host: &mut Evm<'_, BaseEvmTypes>,
    total_fee: U256,
    fee_payer_address: Option<Address>,
    beneficiary: Address,
) -> HandlerResult<()> {
    if total_fee.is_zero() {
        return Ok(());
    }

    let Some(target) = fee_payer_address else {
        trace!("No target address for shadow transaction, skipping priority fee distribution");
        return Ok(());
    };

    if target == beneficiary {
        let account = host.state_mut().account(&target)?;
        if !account.exists() {
            tracing::warn!(
                fee.target = %target,
                fee.total_fee = %total_fee,
                "Shadow transaction priority fee failed: target account does not exist for same-address transfer"
            );
            return Err(HandlerError::InsufficientFunds {
                fee: total_fee,
                balance: U256::ZERO,
            });
        }
        trace!(
            fee.address = %target,
            fee.target = %target,
            fee.total_fee = %total_fee,
            "Priority fee payer and beneficiary are the same address, no-op transfer"
        );
        return Ok(());
    }

    tracing::debug!(
        fee.beneficiary = %beneficiary,
        fee.target = %target,
        fee.total_fee = %total_fee,
        "Distributing priority fee"
    );

    {
        let mut target_account = host.state_mut().account(&target)?;
        if !target_account.exists() {
            tracing::warn!(
                fee.target = %target,
                "Target account does not exist, cannot deduct priority fee"
            );
            return Err(HandlerError::InsufficientFunds {
                fee: total_fee,
                balance: U256::ZERO,
            });
        }
        let balance = target_account.balance();
        if balance < total_fee {
            tracing::warn!(
                fee.target = %target,
                account.balance = %balance,
                fee.required = %total_fee,
                "Target has insufficient balance for priority fee"
            );
            return Err(HandlerError::InsufficientFunds {
                fee: total_fee,
                balance,
            });
        }
        target_account.set_balance(balance.saturating_sub(total_fee));
    }

    {
        let mut beneficiary_account = host.state_mut().account(&beneficiary)?;
        let original_balance = beneficiary_account.balance();
        let new_balance = original_balance
            .checked_add(total_fee)
            .ok_or_else(|| HandlerError::external(ShadowTxError::BalanceOverflow))?;
        beneficiary_account.set_balance(new_balance);
    }

    Ok(())
}

fn execute_shadow_packet(
    host: &mut Evm<'_, BaseEvmTypes>,
    shadow_tx: &ShadowTransaction,
    beneficiary: Address,
) -> HandlerResult<Log> {
    let topic = shadow_tx.topic();

    match shadow_tx {
        ShadowTransaction::V1 { packet, .. } => match packet {
            shadow_tx::TransactionPacket::UnstakeRefund(balance_increment)
            | shadow_tx::TransactionPacket::TermFeeReward(balance_increment)
            | shadow_tx::TransactionPacket::IngressProofReward(balance_increment)
            | shadow_tx::TransactionPacket::PermFeeRefund(balance_increment)
            | shadow_tx::TransactionPacket::UnpledgeRefund(balance_increment) => {
                apply_balance_increment(host, balance_increment.target, balance_increment.amount)?;
                Ok(create_shadow_log(
                    balance_increment.target,
                    vec![topic],
                    vec![
                        DynSolValue::Uint(balance_increment.amount, 256),
                        DynSolValue::Address(balance_increment.target),
                    ],
                ))
            }
            shadow_tx::TransactionPacket::BlockReward(block_reward_increment) => {
                apply_balance_increment(host, beneficiary, block_reward_increment.amount)?;
                Ok(create_shadow_log(
                    beneficiary,
                    vec![topic],
                    vec![
                        DynSolValue::Uint(block_reward_increment.amount, 256),
                        DynSolValue::Address(beneficiary),
                    ],
                ))
            }
            shadow_tx::TransactionPacket::Stake(balance_decrement)
            | shadow_tx::TransactionPacket::StorageFees(balance_decrement)
            | shadow_tx::TransactionPacket::Pledge(balance_decrement) => {
                apply_balance_decrement(host, balance_decrement)?;
                Ok(create_shadow_log(
                    balance_decrement.target,
                    vec![topic],
                    vec![
                        DynSolValue::Uint(balance_decrement.amount, 256),
                        DynSolValue::Address(balance_decrement.target),
                    ],
                ))
            }
            shadow_tx::TransactionPacket::UnstakeDebit(unstake_debit) => {
                // Fee-only via priority fee (already processed). Emit a log only.
                Ok(create_shadow_log(
                    unstake_debit.target,
                    vec![topic],
                    vec![DynSolValue::Address(unstake_debit.target)],
                ))
            }
            shadow_tx::TransactionPacket::Unpledge(unpledge_debit) => {
                // Fee-only via priority fee (already processed). Emit a log only.
                Ok(create_shadow_log(
                    unpledge_debit.target,
                    vec![topic],
                    vec![DynSolValue::Address(unpledge_debit.target)],
                ))
            }
            shadow_tx::TransactionPacket::UpdateRewardAddress(update_reward_address_debit) => {
                // Fee-only via priority fee (already processed). Emit a log only.
                Ok(create_shadow_log(
                    update_reward_address_debit.target,
                    vec![topic],
                    vec![
                        DynSolValue::Address(update_reward_address_debit.target),
                        DynSolValue::Address(update_reward_address_debit.new_reward_address),
                    ],
                ))
            }
        },
    }
}

fn apply_balance_increment(
    host: &mut Evm<'_, BaseEvmTypes>,
    target: Address,
    amount: U256,
) -> HandlerResult<()> {
    let mut account = host.state_mut().account(&target)?;
    let original_balance = account.balance();
    let new_balance = original_balance
        .checked_add(amount)
        .ok_or_else(|| HandlerError::external(ShadowTxError::BalanceOverflow))?;
    // `set_balance` touches the account; `State::finalize_transaction` applies EIP-161 cleanup
    // automatically if a zero increment leaves an account empty.
    account.set_balance(new_balance);
    trace!(
        account.target_address = %target,
        account.original_balance = %original_balance,
        account.increment_amount = %amount,
        account.final_balance = %new_balance,
        "Applied shadow balance increment"
    );
    Ok(())
}

fn apply_balance_decrement(
    host: &mut Evm<'_, BaseEvmTypes>,
    balance_decrement: &shadow_tx::BalanceDecrement,
) -> HandlerResult<()> {
    let mut account = host.state_mut().account(&balance_decrement.target)?;
    if !account.exists() {
        tracing::warn!(
            "account {} does not exist for balance decrement",
            balance_decrement.target
        );
        return Err(HandlerError::external(ShadowTxError::MissingAccount(
            balance_decrement.target,
        )));
    }
    let balance = account.balance();
    if balance < balance_decrement.amount {
        tracing::warn!(
            account.target_address = %balance_decrement.target,
            account.required = %balance_decrement.amount,
            account.balance = %balance,
            account.irys_ref = ?balance_decrement.irys_ref,
            "Shadow transaction failed: insufficient balance for decrement"
        );
        return Err(HandlerError::InsufficientFunds {
            fee: balance_decrement.amount,
            balance,
        });
    }
    account.set_balance(balance.saturating_sub(balance_decrement.amount));
    Ok(())
}

fn create_shadow_log(
    target: Address,
    topics: Vec<FixedBytes<32>>,
    params: Vec<DynSolValue>,
) -> Log {
    let encoded_data = DynSolValue::Tuple(params).abi_encode();
    Log {
        address: target,
        data: LogData::new(topics, encoded_data.into())
            .expect("System log creation should not fail"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::transaction::Recovered;
    use alloy_consensus::{TxEip1559, TxEip4844, TxLegacy};
    use alloy_primitives::{Address, B256, TxKind, U256};
    use evm2::bytecode::Bytecode;
    use evm2::env::BlockEnv;
    use evm2::evm::{AccountInfo, EmptyDB};
    use evm2::interpreter::Word;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct TestDb {
        accounts: BTreeMap<Address, AccountInfo>,
    }

    impl Database for TestDb {
        type Error = Infallible;

        fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(self.accounts.get(address).cloned())
        }

        fn get_code_by_hash(&mut self, _code_hash: &B256) -> Result<Bytecode, Self::Error> {
            Ok(Bytecode::default())
        }

        fn get_storage(&mut self, _address: &Address, _key: &Word) -> Result<Word, Self::Error> {
            Ok(Word::ZERO)
        }

        fn get_block_hash(&mut self, _number: &Word) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    /// Ensure EVM layer rejects EIP-4844 blob-carrying transactions regardless of mempool filters.
    #[test]
    fn evm_rejects_eip4844_blob_fields_in_transact_raw() {
        let factory = IrysEvmFactory::new();
        let env = EthEvmEnv::new(SpecId::CANCUN, BlockEnv::<BaseEvmTypes>::default(), 1);
        let mut evm = factory.create_evm(EmptyDB::default(), env);

        let tx = Recovered::new_unchecked(
            TxEnvelope::Eip4844(
                TxEip4844 {
                    chain_id: 1,
                    nonce: 0,
                    gas_limit: 21_000,
                    max_fee_per_gas: 0,
                    max_priority_fee_per_gas: 0,
                    to: Address::random(),
                    value: U256::ZERO,
                    access_list: Default::default(),
                    blob_versioned_hashes: vec![B256::ZERO],
                    max_fee_per_blob_gas: 1,
                    input: Bytes::new(),
                }
                .into(),
            ),
            Address::random(),
        );

        let res = evm.transact(&tx);
        assert!(
            matches!(res, Err(HandlerError::UnsupportedTransactionType(3))),
            "expected UnsupportedTransactionType(3) for EIP-4844, got: {res:?}"
        );
    }

    /// Ensure a regular non-shadow, non-blob transaction executes successfully at the EVM layer.
    #[test]
    fn evm_processes_normal_tx_success() {
        let factory = IrysEvmFactory::new();
        let block = BlockEnv::<BaseEvmTypes> {
            gas_limit: U256::from(30_000_000_u64),
            basefee: U256::ZERO,
            ..Default::default()
        };
        let env = EthEvmEnv::new(SpecId::CANCUN, block, 1);
        let mut evm = factory.create_evm(EmptyDB::default(), env);

        let tx = Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(1),
                nonce: 0,
                gas_price: 0,
                gas_limit: 21_000,
                to: TxKind::Call(Address::random()),
                value: U256::ZERO,
                input: Bytes::new(),
            }),
            Address::random(),
        );

        let res = evm.transact(&tx);
        assert!(res.is_ok(), "expected Ok, got: {res:?}");
        let result = res.unwrap().discard();
        assert!(result.is_success(), "expected success, got: {result:?}");
    }

    mod shadow_tx_errors {
        use super::*;
        use crate::shadow_tx::{
            BalanceDecrement, BalanceIncrement, IRYS_SHADOW_EXEC, SHADOW_TX_DESTINATION_ADDR,
            TransactionPacket, UnstakeDebit, encode_prefixed_input,
        };

        const BENEFICIARY: Address = Address::repeat_byte(0xBE);
        const TARGET: Address = Address::repeat_byte(0x7A);

        fn evm_with_balances(balances: &[(Address, U256)]) -> Evm<'static, BaseEvmTypes> {
            let mut db = TestDb::default();
            for (address, balance) in balances {
                db.accounts
                    .insert(*address, AccountInfo::default().with_balance(*balance));
            }
            let block = BlockEnv::<BaseEvmTypes> {
                beneficiary: BENEFICIARY,
                ..Default::default()
            };
            let env = EthEvmEnv::new(SpecId::CANCUN, block, 1);
            IrysEvmFactory::new().create_evm(db, env)
        }

        fn shadow_tx_env(input: Bytes, priority_fee: u128) -> Recovered<TxEnvelope> {
            Recovered::new_unchecked(
                TxEnvelope::Eip1559(TxEip1559 {
                    chain_id: 1,
                    nonce: 0,
                    gas_limit: 0,
                    max_fee_per_gas: priority_fee,
                    max_priority_fee_per_gas: priority_fee,
                    to: TxKind::Call(*SHADOW_TX_DESTINATION_ADDR),
                    value: U256::ZERO,
                    access_list: Default::default(),
                    input,
                }),
                Address::random(),
            )
        }

        fn packet_tx_env(packet: TransactionPacket, priority_fee: u128) -> Recovered<TxEnvelope> {
            let shadow_tx = ShadowTransaction::new_v1(packet, FixedBytes::ZERO);
            shadow_tx_env(encode_prefixed_input(&shadow_tx), priority_fee)
        }

        fn stake(amount: U256) -> TransactionPacket {
            TransactionPacket::Stake(BalanceDecrement {
                amount,
                target: TARGET,
                irys_ref: FixedBytes::ZERO,
            })
        }

        fn unstake_debit(target: Address) -> TransactionPacket {
            TransactionPacket::UnstakeDebit(UnstakeDebit {
                target,
                irys_ref: FixedBytes::ZERO,
            })
        }

        fn lack_of_funds(fee: U256, balance: U256) -> HandlerError {
            HandlerError::InsufficientFunds { fee, balance }
        }

        fn assert_invalid_tx(
            balances: &[(Address, U256)],
            tx: Recovered<TxEnvelope>,
            expected: HandlerError,
        ) {
            let mut evm = evm_with_balances(balances);
            let res = evm.transact(&tx);
            match res {
                Err(err) => assert_eq!(err, expected),
                Ok(executed) => panic!(
                    "expected Err({expected:?}), got Ok({:?})",
                    executed.discard()
                ),
            }
        }

        #[test]
        fn decrement_with_insufficient_balance_is_invalid_tx() {
            assert_invalid_tx(
                &[(TARGET, U256::from(10))],
                packet_tx_env(stake(U256::from(11)), 0),
                lack_of_funds(U256::from(11), U256::from(10)),
            );
        }

        #[test]
        fn priority_fee_with_insufficient_balance_is_invalid_tx() {
            assert_invalid_tx(
                &[(TARGET, U256::from(10))],
                packet_tx_env(unstake_debit(TARGET), 11),
                lack_of_funds(U256::from(11), U256::from(10)),
            );
        }

        #[test]
        fn priority_fee_from_missing_account_is_invalid_tx() {
            assert_invalid_tx(
                &[],
                packet_tx_env(unstake_debit(TARGET), 11),
                lack_of_funds(U256::from(11), U256::ZERO),
            );
        }

        #[test]
        fn priority_fee_from_missing_beneficiary_account_is_invalid_tx() {
            assert_invalid_tx(
                &[],
                packet_tx_env(unstake_debit(BENEFICIARY), 11),
                lack_of_funds(U256::from(11), U256::ZERO),
            );
        }

        #[test]
        fn priority_fee_credit_overflow_is_invalid_tx() {
            let mut evm = evm_with_balances(&[(TARGET, U256::from(10)), (BENEFICIARY, U256::MAX)]);
            let res = evm.transact(&packet_tx_env(unstake_debit(TARGET), 1));
            match res {
                Err(err) => assert_eq!(
                    err.external_ref::<ShadowTxError>(),
                    Some(&ShadowTxError::BalanceOverflow)
                ),
                Ok(executed) => panic!("expected overflow error, got Ok({:?})", executed.discard()),
            }
        }

        #[test]
        fn balance_increment_overflow_is_invalid_tx() {
            let packet = TransactionPacket::TermFeeReward(BalanceIncrement {
                amount: U256::ONE,
                target: TARGET,
                irys_ref: FixedBytes::ZERO,
            });
            let mut evm = evm_with_balances(&[(TARGET, U256::MAX)]);
            let res = evm.transact(&packet_tx_env(packet, 0));
            match res {
                Err(err) => assert_eq!(
                    err.external_ref::<ShadowTxError>(),
                    Some(&ShadowTxError::BalanceOverflow)
                ),
                Ok(executed) => panic!("expected overflow error, got Ok({:?})", executed.discard()),
            }
        }

        #[test]
        fn failed_shadow_tx_leaves_no_state() {
            let mut evm = evm_with_balances(&[(TARGET, U256::from(10))]);
            // The priority fee is paid, then the decrement fails.
            {
                let res = evm.transact(&packet_tx_env(stake(U256::from(10)), 1));
                assert!(
                    matches!(res, Err(HandlerError::InsufficientFunds { .. })),
                    "expected InsufficientFunds, got: {res:?}"
                );
            }

            // Beneficiary must not have received the priority fee, and target must still have 10.
            let result = evm
                .transact(&packet_tx_env(stake(U256::from(9)), 1))
                .expect("expected Ok after failed shadow tx rollback")
                .commit();
            assert!(result.is_success());
            assert_eq!(result.logs.len(), 1);
            assert_eq!(
                evm.read_account_info(&BENEFICIARY)
                    .unwrap()
                    .map(|a| a.balance),
                Some(U256::from(1))
            );
        }

        #[test]
        fn undecodable_shadow_tx_is_invalid_tx() {
            let mut input = IRYS_SHADOW_EXEC.to_vec();
            input.push(0xFF);
            let mut evm = evm_with_balances(&[]);
            let res = evm.transact(&shadow_tx_env(input.into(), 0));
            match res {
                Err(err) => assert!(
                    matches!(
                        err.external_ref::<ShadowTxError>(),
                        Some(ShadowTxError::Decode(_))
                    ),
                    "expected ShadowTxError::Decode, got: {err:?}"
                ),
                Ok(executed) => panic!("expected decode error, got Ok({:?})", executed.discard()),
            }
        }
    }

    /// Irys and Ethereum (`EthBlockExecutor`) execution of the same block. Irys runs no
    /// post-block step: no EIP-7002 / EIP-7251 system calls, no EIP-7685 requests, and no
    /// withdrawal credits.
    mod post_block_steps {
        use super::*;
        use alloy_consensus::{SignableTransaction as _, TxEip1559};
        use alloy_eips::eip4895::{Withdrawal, Withdrawals};
        use alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS;
        use alloy_eips::eip7002::{
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_CODE,
        };
        use alloy_eips::eip7251::{
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_CODE,
        };
        use alloy_network::TxSignerSync as _;
        use alloy_primitives::b256;
        use alloy_signer_local::PrivateKeySigner;
        use alloy_trie::TrieAccount;
        use alloy_trie::root::{state_root_unhashed, storage_root_unhashed};
        use reth_chainspec::{Chain, ChainSpecBuilder};
        use reth_primitives_traits::SignerRecoverable as _;
        use std::borrow::Cow;
        use std::collections::BTreeMap;

        type RecoveredSigned = reth_primitives_traits::Recovered<TransactionSigned>;

        const CHAIN_ID: u64 = 1;

        /// `PUSH1 1, PUSH0, SSTORE, STOP`: writes 1 to slot 0 when called.
        const WRITE_SLOT_ZERO_CODE: [u8; 5] = [0x60, 0x01, 0x5f, 0x55, 0x00];

        enum Executor {
            /// `EthBlockExecutor`: all Ethereum pre- and post-block steps.
            Ethereum,
            Irys,
        }

        struct Outcome {
            result: Result<BlockExecutionResult<Receipt>, BlockExecutionError>,
            bundle: BundleState,
            state_root: B256,
        }

        fn prague_chain_spec() -> Arc<ChainSpec> {
            Arc::new(
                ChainSpecBuilder::default()
                    .chain(Chain::from_id(CHAIN_ID))
                    .genesis(Default::default())
                    .prague_activated()
                    .build(),
            )
        }

        fn contract(code: &[u8]) -> AccountInfo {
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code)))
        }

        fn signed_call(signer: &PrivateKeySigner, to: Address, input: Bytes) -> RecoveredSigned {
            let mut tx = TxEip1559 {
                chain_id: CHAIN_ID,
                nonce: 0,
                gas_limit: 1_000_000,
                max_fee_per_gas: 1_000_000_000,
                max_priority_fee_per_gas: 0,
                to: TxKind::Call(to),
                // 1 wei: the minimum request fee of the request predeploys (the excess is zero).
                value: U256::from(1),
                access_list: Default::default(),
                input,
            };
            let signature = signer.sign_transaction_sync(&mut tx).unwrap();
            TransactionSigned::Eip1559(tx.into_signed(signature))
                .try_into_recovered()
                .unwrap()
        }

        /// Executes one block with `tx` on a fresh state and returns the execution result, the
        /// state changes and the state root. `account` is put into the state before the block.
        fn execute(
            executor: Executor,
            account: Option<(Address, AccountInfo)>,
            withdrawals: Option<&Withdrawals>,
            sender: Address,
            tx: &RecoveredSigned,
        ) -> Outcome {
            let factory = IrysBlockExecutorFactory::new(
                RethReceiptBuilder::default(),
                prague_chain_spec(),
                IrysEvmFactory::new(),
            );

            let mut initial_accounts = vec![(
                sender,
                AccountInfo::default().with_balance(U256::from(10_u128.pow(20))),
            )];
            initial_accounts.extend(account);
            let mut db = TestDb::default();
            for (address, info) in &initial_accounts {
                db.accounts.insert(*address, info.clone());
            }

            let block = BlockEnv::<BaseEvmTypes> {
                number: U256::from(1),
                timestamp: U256::from(1),
                gas_limit: U256::from(30_000_000_u64),
                basefee: U256::ZERO,
                ..Default::default()
            };
            let env = EthEvmEnv::new(SpecId::PRAGUE, block, CHAIN_ID);
            let evm = factory.evm_with_env(Db::new(db), env);
            let ctx = EthBlockExecutionCtx {
                parent_hash: B256::ZERO,
                parent_beacon_block_root: Some(B256::ZERO),
                ommers: &[],
                withdrawals: withdrawals.map(|w| Cow::Borrowed(w.as_slice())),
                extra_data: Bytes::new(),
                tx_count_hint: None,
                slot_number: None,
            };
            let inner =
                EthBlockExecutor::new(evm, ctx, factory.spec().as_ref(), factory.receipt_builder());

            let (result, bundle) = match executor {
                Executor::Ethereum => run(inner, tx, |e| e.block_state().clone().into_bundle()),
                Executor::Irys => run(IrysBlockExecutor { inner }, tx, |e| {
                    e.inner.block_state().clone().into_bundle()
                }),
            };

            let state_root = state_root(&initial_accounts, &bundle);
            Outcome {
                result,
                bundle,
                state_root,
            }
        }

        /// State root after the block: the initial accounts (no storage) with the bundle's changes
        /// applied, hashed into the Ethereum state trie.
        fn state_root(initial_accounts: &[(Address, AccountInfo)], bundle: &BundleState) -> B256 {
            let mut accounts: BTreeMap<Address, (AccountInfo, BTreeMap<U256, U256>)> =
                initial_accounts
                    .iter()
                    .map(|(address, info)| (*address, (info.clone(), BTreeMap::new())))
                    .collect();
            for (address, account) in &bundle.state {
                let Some(info) = &account.info else {
                    accounts.remove(address);
                    continue;
                };
                let entry = accounts
                    .entry(*address)
                    .or_insert_with(|| (info.clone(), BTreeMap::new()));
                if account.was_destroyed() {
                    entry.1.clear();
                }
                entry.0 = info.clone();
                for (slot, value) in &account.storage {
                    entry.1.insert(*slot, value.present_value);
                }
            }
            state_root_unhashed(accounts.into_iter().map(|(address, (info, storage))| {
                let storage_root = storage_root_unhashed(
                    storage
                        .into_iter()
                        .filter(|(_, value)| !value.is_zero())
                        .map(|(slot, value)| (B256::from(slot), value)),
                );
                let account = TrieAccount {
                    nonce: info.nonce,
                    balance: info.balance,
                    storage_root,
                    code_hash: info.code_hash,
                };
                (address, account)
            }))
        }

        fn run<E>(
            mut executor: E,
            tx: &RecoveredSigned,
            snapshot_bundle: impl Fn(&E) -> BundleState,
        ) -> (
            Result<BlockExecutionResult<Receipt>, BlockExecutionError>,
            BundleState,
        )
        where
            E: BlockExecutor<Transaction = TransactionSigned, Receipt = Receipt>,
            E::Evm: evm2::interpreter::Host<BaseEvmTypes>,
            for<'a> reth_primitives_traits::Recovered<&'a TransactionSigned>: ExecutorTx<E>,
        {
            if let Err(err) = executor.apply_pre_execution_changes() {
                return (Err(err), snapshot_bundle(&executor));
            }
            if let Err(err) = executor.execute_transaction(tx.as_recovered_ref()) {
                return (Err(err), snapshot_bundle(&executor));
            }
            let pre_finish_bundle = snapshot_bundle(&executor);
            match executor.finish() {
                Ok(output) => (Ok(output.result), output.state),
                Err(err) => (Err(err), pre_finish_bundle),
            }
        }

        /// Executes the same block with the Ethereum and the Irys executor. Both must succeed with
        /// the same receipts and gas, and Irys must return no requests.
        fn execute_both(
            account: Option<(Address, AccountInfo)>,
            to: Address,
            input: Bytes,
        ) -> (Outcome, Outcome) {
            let signer = PrivateKeySigner::random();
            let tx = signed_call(&signer, to, input);
            let ethereum = execute(
                Executor::Ethereum,
                account.clone(),
                None,
                signer.address(),
                &tx,
            );
            let irys = execute(Executor::Irys, account, None, signer.address(), &tx);

            let ethereum_result = ethereum.result.as_ref().unwrap();
            let irys_result = irys.result.as_ref().unwrap();
            assert!(
                ethereum_result.receipts.iter().all(|r| r.success),
                "tx must succeed"
            );
            assert_eq!(irys_result.receipts, ethereum_result.receipts);
            assert_eq!(irys_result.gas_used, ethereum_result.gas_used);
            assert_eq!(irys_result.blob_gas_used, ethereum_result.blob_gas_used);
            assert!(
                irys_result.requests.is_empty(),
                "Irys block must have no requests, got {:?}",
                irys_result.requests
            );
            (ethereum, irys)
        }

        fn storage_value(bundle: &BundleState, address: Address, slot: U256) -> U256 {
            bundle
                .state
                .get(&address)
                .and_then(|account| account.storage.get(&slot))
                .map_or(U256::ZERO, |slot| slot.present_value)
        }

        /// No account at the request predeploy addresses: skipping the system calls changes no
        /// state.
        #[test]
        fn no_system_contract_accounts_give_same_state() {
            let (ethereum, irys) = execute_both(None, Address::repeat_byte(0x11), Bytes::new());
            assert!(ethereum.result.unwrap().requests.is_empty());
            assert_eq!(irys.state_root, ethereum.state_root);
        }

        /// An account with a balance but no code at a system contract address: the system call
        /// only touches it, so skipping the call does not change the state root.
        #[rstest::rstest]
        #[case::withdrawal_requests(WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS)]
        #[case::consolidation_requests(CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS)]
        fn system_contract_address_without_code_gives_same_state(#[case] address: Address) {
            let funded = AccountInfo::default().with_balance(U256::from(1_000));
            let (ethereum, irys) = execute_both(
                Some((address, funded)),
                Address::repeat_byte(0x11),
                Bytes::new(),
            );
            assert_eq!(irys.state_root, ethereum.state_root);
        }

        /// Code at a system contract address: Ethereum calls it, Irys does not.
        #[rstest::rstest]
        #[case::withdrawal_requests(WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS)]
        #[case::consolidation_requests(CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS)]
        fn system_contract_is_not_called(#[case] address: Address) {
            let (ethereum, irys) = execute_both(
                Some((address, contract(&WRITE_SLOT_ZERO_CODE))),
                Address::repeat_byte(0x11),
                Bytes::new(),
            );
            assert_eq!(
                storage_value(&ethereum.bundle, address, U256::ZERO),
                U256::from(1),
                "test setup: Ethereum execution must call the contract"
            );
            assert_eq!(storage_value(&irys.bundle, address, U256::ZERO), U256::ZERO);
            assert_ne!(irys.state_root, ethereum.state_root);
        }

        /// A request predeploy with its real code is called by a user tx: Ethereum execution
        /// produces a request, Irys execution does not.
        #[rstest::rstest]
        #[case::withdrawal(
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
            &WITHDRAWAL_REQUEST_PREDEPLOY_CODE,
            // validator pubkey (48 bytes) + amount (8 bytes)
            56
        )]
        #[case::consolidation(
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
            &CONSOLIDATION_REQUEST_PREDEPLOY_CODE,
            // source pubkey (48 bytes) + target pubkey (48 bytes)
            96
        )]
        fn request_predeploy_call_gives_no_requests(
            #[case] address: Address,
            #[case] code: &Bytes,
            #[case] input_len: usize,
        ) {
            let input = Bytes::from(vec![0xab; input_len]);
            let (ethereum, _irys) = execute_both(Some((address, contract(code))), address, input);
            assert!(
                !ethereum.result.unwrap().requests.is_empty(),
                "test setup: Ethereum execution must produce a request"
            );
        }

        /// Irys execution does not parse deposit logs. The Ethereum run checks the test setup.
        #[test]
        fn deposit_log_is_not_parsed() {
            // The chain spec has no deposit contract (as for Irys), so Ethereum execution reads
            // deposit logs from the mainnet address.
            let address = MAINNET_DEPOSIT_CONTRACT_ADDRESS;
            // `PUSH32 DepositEvent topic, PUSH0, PUSH0, LOG1, STOP`: a log with no data.
            let mut code = vec![0x7f];
            code.extend_from_slice(
                b256!("0x649bbc62d0e31342afea4e5cd82d4049e7e1ee912fc0889aa790803be39038c5")
                    .as_slice(),
            );
            code.extend_from_slice(&[0x5f, 0x5f, 0xa1, 0x00]);
            let account = Some((address, contract(&code)));
            let signer = PrivateKeySigner::random();
            let tx = signed_call(&signer, address, Bytes::new());

            let ethereum = execute(
                Executor::Ethereum,
                account.clone(),
                None,
                signer.address(),
                &tx,
            );
            let irys = execute(Executor::Irys, account, None, signer.address(), &tx);

            assert!(
                matches!(
                    ethereum.result,
                    Err(BlockExecutionError::Validation(
                        BlockValidationError::DepositRequestDecode(_)
                    ))
                ),
                "test setup: Ethereum execution must parse the deposit log, got {:?}",
                ethereum.result.map(|_| ())
            );
            let irys_result = irys.result.unwrap();
            assert_eq!(irys_result.receipts[0].logs.len(), 1);
            assert!(irys_result.requests.is_empty());
            assert_eq!(irys.state_root, ethereum.state_root);
        }

        /// A block with a withdrawal: Ethereum credits it, Irys rejects the block as invalid.
        #[test]
        fn block_with_withdrawals_is_invalid() {
            let signer = PrivateKeySigner::random();
            let tx = signed_call(&signer, Address::repeat_byte(0x11), Bytes::new());
            let withdrawals = Withdrawals::new(vec![Withdrawal {
                index: 0,
                validator_index: 0,
                address: Address::repeat_byte(0x22),
                amount: 1,
            }]);

            let ethereum = execute(
                Executor::Ethereum,
                None,
                Some(&withdrawals),
                signer.address(),
                &tx,
            );
            let irys = execute(
                Executor::Irys,
                None,
                Some(&withdrawals),
                signer.address(),
                &tx,
            );

            assert!(
                ethereum.result.is_ok(),
                "test setup: Ethereum accepts withdrawals"
            );
            assert!(
                matches!(irys.result, Err(BlockExecutionError::Validation(_))),
                "expected an invalid-block error, got {:?}",
                irys.result.map(|_| ())
            );

            let no_withdrawals = execute(
                Executor::Irys,
                None,
                Some(&Withdrawals::default()),
                signer.address(),
                &tx,
            );
            assert!(
                no_withdrawals.result.is_ok(),
                "an empty withdrawal list must be valid, got {:?}",
                no_withdrawals.result.map(|_| ())
            );
        }
    }
}
