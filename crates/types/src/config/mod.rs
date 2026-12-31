use eyre::ensure;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{ops::Deref, sync::Arc};

pub mod consensus;
pub mod node;
pub mod submodules;
pub use consensus::*;
pub use node::*;
pub use submodules::*;

use crate::hardfork_config::Activation;
use crate::irys::IrysSigner;
use crate::storage_pricing::phantoms::{Irys, IrysPrice, NetworkFee, Usd};
use crate::storage_pricing::{
    Amount, ReplicaCount, calculate_perm_fee_from_config, calculate_term_fee,
};
use crate::{
    DataLedger, H256, IrysPeerId, MAX_STORED_INGRESS_PROOFS_PER_SIGNER, U256, UnixTimestamp,
};

/// Ergonomic and cheaply copyable Configuration that has the consensus and user-defined configs extracted out
#[derive(Debug, Clone)]
pub struct Config(Arc<CombinedConfigInner>);

/// Request size limit of the reth engine client. This is the jsonrpsee default
/// (`TEN_MB_SIZE_BYTES`) of `HttpClientBuilder::default()`.
pub const ENGINE_CLIENT_MAX_REQUEST_BYTES: u64 = 10 * 1024 * 1024;

/// Allowance for the non-calldata part of the payload JSON (header fields,
/// withdrawals, tx envelopes).
const ENGINE_PAYLOAD_OVERHEAD_BYTES: u64 = 1024 * 1024;

/// EIP-7623 floor cost per calldata token. A zero byte is one token, so the
/// densest calldata a block can hold is `gas_limit / 10` bytes.
const EIP_7623_FLOOR_GAS_PER_BYTE: u64 = 10;

/// Largest engine payload JSON a block under `gas_limit` can produce: floor-limited
/// calldata bytes, doubled for hex encoding, plus `ENGINE_PAYLOAD_OVERHEAD_BYTES`.
fn worst_case_engine_payload_bytes(gas_limit: u64) -> u64 {
    (gas_limit / EIP_7623_FLOOR_GAS_PER_BYTE)
        .saturating_mul(2)
        .saturating_add(ENGINE_PAYLOAD_OVERHEAD_BYTES)
}

/// Highest `reth.max_gas_limit` whose worst-case engine payload fits the engine
/// client request limit.
fn max_gas_limit_for_engine_request_limit() -> u64 {
    ((ENGINE_CLIENT_MAX_REQUEST_BYTES - ENGINE_PAYLOAD_OVERHEAD_BYTES) / 2 + 1)
        * EIP_7623_FLOOR_GAS_PER_BYTE
        - 1
}

impl Config {
    pub fn new(node_config: NodeConfig, peer_id: IrysPeerId) -> Self {
        let consensus = node_config.consensus_config();

        Self(Arc::new(CombinedConfigInner {
            consensus,
            mempool: node_config.mempool(),
            vdf: node_config.vdf(),
            node_config,
            peer_id,
        }))
    }

    pub fn new_with_random_peer_id(node_config: NodeConfig) -> Self {
        let peer_id = IrysPeerId::random();
        Self::new(node_config, peer_id)
    }

    pub fn peer_id(&self) -> IrysPeerId {
        self.0.peer_id
    }

    /// Returns a new Config with `expected_genesis_hash` set.
    /// Used by Genesis nodes to align their consensus hash with peers
    /// after the genesis block hash becomes known.
    pub fn with_expected_genesis_hash(self, hash: H256) -> Self {
        let inner = &*self.0;
        let mut consensus = inner.consensus.clone();
        consensus.expected_genesis_hash = Some(hash);
        Self(Arc::new(CombinedConfigInner {
            consensus,
            node_config: inner.node_config.clone(),
            vdf: inner.vdf.clone(),
            mempool: inner.mempool.clone(),
            peer_id: inner.peer_id,
        }))
    }

    /// The data tree geometry. `validate` checks it at load, so it cannot fail here.
    pub fn data_tree_geometry(&self) -> irys_data_tree::Geometry {
        self.consensus
            .data_tree_geometry()
            .expect("data tree geometry is validated at load")
    }

    pub fn irys_signer(&self) -> IrysSigner {
        // TODO: store the IrysSigner somewhere so we don't have to clone it all the time (& also memoize the address)
        IrysSigner {
            signer: self.node_config.mining_key.clone(),
            chain_id: self.consensus.chain_id,
            data_tree_geometry: self.data_tree_geometry(),
        }
    }

    /// Get the number of ingress proofs required at a given timestamp (in seconds).
    pub fn number_of_ingress_proofs_total_at(&self, timestamp: UnixTimestamp) -> u8 {
        self.0
            .consensus
            .hardforks
            .number_of_ingress_proofs_total_at(timestamp)
    }

    /// Get the number of ingress proofs from assignees required at a given timestamp (in seconds).
    pub fn number_of_ingress_proofs_from_assignees_at(&self, timestamp: UnixTimestamp) -> u8 {
        self.0
            .consensus
            .hardforks
            .number_of_ingress_proofs_from_assignees_at(timestamp)
    }

    /// Replica count that Publish storage fees (term and perm) pay for at a given timestamp.
    /// Before Delta the fees use the ingress proof total. From Delta they use the replica
    /// partitions in a slot, which is what the network stores.
    pub fn publish_replica_count_at(&self, timestamp: UnixTimestamp) -> ReplicaCount {
        match self.0.consensus.hardforks.delta_for_block(timestamp) {
            Activation::Active(_) => self.0.consensus.num_partitions_per_slot,
            Activation::Inactive => {
                ReplicaCount::new(u64::from(self.number_of_ingress_proofs_total_at(timestamp)))
            }
        }
    }

    /// Epochs a term fee pays for at a given timestamp. A term slot is kept `epoch_length`
    /// epochs after its last write, so from Delta a tx pays for the full `epoch_length` at
    /// every height. Before Delta it pays for the epochs left in the current height cycle.
    pub fn term_storage_epochs_at(
        &self,
        timestamp: UnixTimestamp,
        block_height: u64,
        epoch_length: u64,
    ) -> u64 {
        match self.0.consensus.hardforks.delta_for_block(timestamp) {
            Activation::Active(_) => epoch_length,
            Activation::Inactive => crate::ledger_expiry::calculate_submit_ledger_expiry(
                block_height,
                self.0.consensus.epoch.num_blocks_in_epoch,
                epoch_length,
            ),
        }
    }

    /// Term fee that the required Publish `perm_fee` prices the ingress proof rewards on, at a
    /// given timestamp. The fee split takes the rewards from the tx's own `term_fee`, so from
    /// Delta the required `perm_fee` uses it too and the storage share stays funded. Before
    /// Delta it uses the expected term fee.
    pub fn proof_reward_term_fee_at(
        &self,
        timestamp: UnixTimestamp,
        tx_term_fee: U256,
        expected_term_fee: U256,
    ) -> U256 {
        match self.0.consensus.hardforks.delta_for_block(timestamp) {
            Activation::Active(_) => tx_term_fee,
            Activation::Inactive => expected_term_fee,
        }
    }

    /// Total ingress proof reward of a Publish tx at a given timestamp. See
    /// `ConsensusConfig::ingress_proof_reward_pool_at`.
    pub fn ingress_proof_reward_pool_at(
        &self,
        timestamp: UnixTimestamp,
        term_fee: U256,
    ) -> eyre::Result<U256> {
        self.0
            .consensus
            .ingress_proof_reward_pool_at(timestamp, term_fee)
    }

    /// Required `term_fee` of a tx on `ledger` at a given timestamp. Picks the epoch length,
    /// the replica count and the epochs to pay for here, at one timestamp, so no caller can
    /// mix inputs from different rules. Publish and Submit use the Submit epoch length and
    /// `publish_replica_count_at`. OneYear and ThirtyDay use the Cascade epoch length and one
    /// replica per partition in a slot, and fail when Cascade is not configured. The caller
    /// picks the EMA price.
    pub fn required_term_fee_at(
        &self,
        ledger: DataLedger,
        timestamp: UnixTimestamp,
        block_height: u64,
        bytes_to_store: u64,
        ema_price: Amount<(IrysPrice, Usd)>,
    ) -> eyre::Result<U256> {
        let (epoch_length, replica_count) = match ledger {
            DataLedger::Publish | DataLedger::Submit => (
                self.0.consensus.epoch.submit_ledger_epoch_length,
                self.publish_replica_count_at(timestamp),
            ),
            DataLedger::OneYear | DataLedger::ThirtyDay => {
                let cascade = self.0.consensus.hardforks.cascade.as_ref().ok_or_else(|| {
                    eyre::eyre!("Cascade hardfork not configured for {ledger:?} ledger")
                })?;
                let epoch_length = if ledger == DataLedger::OneYear {
                    cascade.one_year_epoch_length
                } else {
                    cascade.thirty_day_epoch_length
                };
                (epoch_length, self.0.consensus.num_partitions_per_slot)
            }
        };
        calculate_term_fee(
            bytes_to_store,
            self.term_storage_epochs_at(timestamp, block_height, epoch_length),
            &self.0.consensus,
            replica_count,
            ema_price,
            timestamp,
        )
    }

    /// Required Publish `perm_fee` at a given timestamp. Picks the replica count and the
    /// ingress proof reward pool here, at one timestamp, so no caller can mix inputs from
    /// different rules. `expected_term_fee` is the term fee the same Publish tx must pay.
    pub fn required_publish_perm_fee_at(
        &self,
        timestamp: UnixTimestamp,
        bytes_to_store: u64,
        ema_price: Amount<(IrysPrice, Usd)>,
        tx_term_fee: U256,
        expected_term_fee: U256,
    ) -> eyre::Result<Amount<(NetworkFee, Irys)>> {
        let ingress_proof_reward = self.ingress_proof_reward_pool_at(
            timestamp,
            self.proof_reward_term_fee_at(timestamp, tx_term_fee, expected_term_fee),
        )?;
        calculate_perm_fee_from_config(
            bytes_to_store,
            &self.0.consensus,
            self.publish_replica_count_at(timestamp),
            ingress_proof_reward,
            ema_price,
            timestamp,
        )
    }

    // validate configuration invariants
    pub fn validate(&self) -> eyre::Result<()> {
        ensure!(
            self.node_config.storage.max_pending_write_bytes != Some(0),
            "storage.max_pending_write_bytes must be > 0 (or omitted for the derived default): \
             a zero ceiling stops chunk-body migration from ever writing"
        );
        ensure!(
            self.node_config.storage.entropy_sweep_max_bytes > 0,
            "storage.entropy_sweep_max_bytes must be > 0: a hold is at least one chunk"
        );
        // Packing takes this value modulo each chunk offset (`div_ceil(2)` of
        // it). Zero panics on the first packed chunk.
        ensure!(
            self.node_config.storage.num_writes_before_sync > 0,
            "storage.num_writes_before_sync must be > 0: packing sync uses it as a divisor"
        );
        ensure!(
            self.node_config.max_peer_response_bytes > 0,
            "max_peer_response_bytes must be > 0: a zero ceiling rejects every peer response body"
        );
        ensure!(
            self.consensus.reth.gas_limit <= self.consensus.reth.max_gas_limit,
            "reth.gas_limit ({}) must not be above reth.max_gas_limit ({})",
            self.consensus.reth.gas_limit,
            self.consensus.reth.max_gas_limit
        );
        // The engine client rejects any request above its size limit locally, and
        // that rejection marks the block invalid. The gas limit must therefore keep
        // every valid payload under the limit.
        let worst_case_payload_bytes =
            worst_case_engine_payload_bytes(self.consensus.reth.max_gas_limit);
        ensure!(
            worst_case_payload_bytes <= ENGINE_CLIENT_MAX_REQUEST_BYTES,
            "reth.max_gas_limit ({}) allows an engine payload of up to {} bytes, above the engine \
              client request limit of {} bytes: valid blocks would be rejected as invalid \
              (maximum allowed reth.max_gas_limit: {})",
            self.consensus.reth.max_gas_limit,
            worst_case_payload_bytes,
            ENGINE_CLIENT_MAX_REQUEST_BYTES,
            max_gas_limit_for_engine_request_limit()
        );
        // block_tree_depth must exceed block_migration_depth to prevent premature pruning
        ensure!(
            (self.consensus.block_migration_depth as u64) < self.consensus.block_tree_depth,
            "Block tree depth ({}) must be strictly greater than block migration depth ({}) - cache.prune(depth-1) retains exactly depth blocks, so equal values risk pruning the migration block",
            &self.consensus.block_tree_depth,
            &self.consensus.block_migration_depth
        );
        // A tip move by one block keeps the old tip as the fork point, and the cache
        // window check rejects a fork point that the prune would evict.
        ensure!(
            self.consensus.block_tree_depth >= 2,
            "Block tree depth ({}) must be at least 2: the block-tree cache must keep the old tip when the tip moves by one block",
            &self.consensus.block_tree_depth
        );

        // Zero leaves nothing to confirm a block against: `lookup_via_block_tree`
        // asserts a positive depth, and it also zeroes the reset-window floor
        // checked below, which would let `vdf.reset_frequency = 0` through.
        ensure!(
            self.consensus.block_migration_depth > 0,
            "block_migration_depth must be > 0: a block needs at least one confirmation to migrate"
        );
        // Divisor of the EMA interval-boundary computation (`height % interval`).
        ensure!(
            self.consensus.ema.price_adjustment_interval > 0,
            "ema.price_adjustment_interval must be > 0: EMA block selection takes the height modulo it"
        );
        // Divisor of the VDF reset-boundary computation (`step % reset_frequency`).
        ensure!(
            self.consensus.vdf.reset_frequency > 0,
            "vdf.reset_frequency must be > 0: VDF reset-step selection takes the step number modulo it"
        );

        // ensure that txs aren't removed from the mempool due to expired anchors before a block migrates
        ensure!(
            self.consensus.block_migration_depth
                <= u32::from(self.consensus.mempool.tx_anchor_expiry_depth),
            "tx_anchor_expiry_depth ({}) must be >= block_migration_depth ({})",
            self.consensus.mempool.tx_anchor_expiry_depth,
            self.consensus.block_migration_depth,
        );

        // A new ingress proof anchors to the latest migrated block. Proof
        // generation can run before the tip's own migration, so that block can
        // sit `block_migration_depth + 1` below the tip. A node signs only an
        // anchor that stays valid for `block_migration_depth` more blocks. The
        // window must span both, so it must exceed twice the migration depth.
        // That also keeps the proof valid for the next block, because
        // `block_migration_depth` is > 0.
        ensure!(
            u32::from(self.consensus.mempool.ingress_proof_anchor_expiry_depth)
                > self.consensus.block_migration_depth.saturating_mul(2),
            "ingress_proof_anchor_expiry_depth ({}) must be > 2 * block_migration_depth ({}): \
             a new ingress proof must stay inside its anchor window until its tx migrates",
            self.consensus.mempool.ingress_proof_anchor_expiry_depth,
            self.consensus.block_migration_depth.saturating_mul(2),
        );

        // Commitment anchors must survive at least until their anchor block
        // migrates; but they may outlive the reorg window (resolved from the
        // finalized index below the floor), so they are NOT capped at
        // block_tree_depth.
        ensure!(
            self.consensus.block_migration_depth
                <= u32::from(self.consensus.mempool.commitment_anchor_expiry_depth),
            "commitment_anchor_expiry_depth ({}) must be >= block_migration_depth ({})",
            self.consensus.mempool.commitment_anchor_expiry_depth,
            self.consensus.block_migration_depth,
        );

        if self.node_config.node_mode.joins_existing_network() {
            ensure!(
                self.consensus.expected_genesis_hash.is_some(),
                "expected_genesis_hash must be set in consensus config for Miner and Observer nodes"
            );
            // A joining node bootstraps genesis over HTTP from the first trusted
            // peer, so an empty list leaves it nothing to join through. Without
            // this rule the node panics in `fetch_genesis_from_trusted_peer`
            // after a full startup instead of failing on its config.
            ensure!(
                !self.node_config.trusted_peers.is_empty(),
                "trusted_peers must list at least one peer for Miner and Observer nodes: \
                 a joining node fetches the genesis block from a trusted peer (see SETUP.md)"
            );
        }

        // `run_vdf` broadcasts mining seeds only from its free-run path, so a
        // node that never free-runs emits none and its partition mining services
        // never receive a seed to mine against.
        ensure!(
            !(self.node_config.node_mode.mines()
                && matches!(self.node_config.vdf.free_run, VdfFreeRun::Disabled)),
            "vdf.free_run = \"Disabled\" cannot be combined with a mining node_mode: \
             mining seeds are broadcast only by the local VDF free-run, so the node \
             would never mine"
        );

        // Pledging drives creates the partition assignments an Observer node
        // is defined as not having. Reject the pair rather than silently
        // letting one win.
        ensure!(
            !(matches!(self.node_config.node_mode, NodeMode::Observer)
                && self.node_config.stake_pledge_drives),
            "node_mode = \"Observer\" cannot be combined with stake_pledge_drives = true: \
             pledging drives assigns partitions to mine, which an Observer node never does"
        );

        // Chunk/partition/recall sizing must be non-zero. Zero breaks every
        // chunk-offset and slot computation: e.g. ledger-expiry `compute_chunk_range`
        // / `expired_submit_range` would make the §4b/§4c filter silently no-op
        // (range_end collapses to 0), while the refund walk bails — an asymmetric
        // silent bypass. `chunk_size == 0` is the same hazard one level down:
        // `submit_tx_start_offset` returns `None` (→ tx read as "not expired") while
        // `filter_transactions_by_chunk_range` bails loud. The `div_ceil` below would
        // also panic on a zero recall range. Reject loudly here. (NC-0042)
        ensure!(self.consensus.chunk_size > 0, "chunk_size must be > 0");
        if let Some(delta) = &self.consensus.hardforks.delta {
            ensure!(
                delta.capacity_chunk_reward_percent.amount
                    <= crate::storage_pricing::PRECISION_SCALE,
                "hardforks.delta.capacity_chunk_reward_percent must be <= 1.0 (100%)"
            );
            ensure!(
                delta.ingress_proof_reward_pool_percent.amount
                    <= crate::storage_pricing::PRECISION_SCALE,
                "hardforks.delta.ingress_proof_reward_pool_percent must be <= 1.0 (100%)"
            );
            ensure!(
                delta.token_price_safe_range.amount <= crate::storage_pricing::PRECISION_SCALE,
                "hardforks.delta.token_price_safe_range must be <= 1.0 (100%)"
            );
            // Divisor of the EMA interval-boundary computation (`height % interval`).
            ensure!(
                delta.ema_price_adjustment_interval > 0,
                "hardforks.delta.ema_price_adjustment_interval must be > 0: EMA block selection takes the height modulo it"
            );
        }
        // Entropy packing emits whole SHA-256 hashes, so a chunk size that is
        // not a multiple of the hash size leaves the chunk's tail unpacked.
        ensure!(
            self.consensus
                .chunk_size
                .is_multiple_of(crate::merkle::HASH_SIZE as u64),
            "chunk_size must be a multiple of {}",
            crate::merkle::HASH_SIZE
        );
        ensure!(
            self.consensus.mempool.max_data_tx_chunks > 0,
            "mempool.max_data_tx_chunks must be > 0"
        );
        ensure!(
            self.consensus.mempool.max_data_tx_chunks <= u64::from(irys_data_tree::MAX_CHUNK_COUNT),
            "mempool.max_data_tx_chunks ({}) must be <= {} (MAX_CHUNK_COUNT)",
            self.consensus.mempool.max_data_tx_chunks,
            irys_data_tree::MAX_CHUNK_COUNT
        );
        self.consensus
            .data_tree_geometry()
            .map_err(|error| error.wrap_err("invalid data tree geometry"))?;
        ensure!(
            self.consensus.chunk_size <= ConsensusConfig::CHUNK_SIZE,
            "chunk_size ({}) must be <= {}: C/CUDA packing does not support larger chunks",
            self.consensus.chunk_size,
            ConsensusConfig::CHUNK_SIZE
        );
        ensure!(
            self.consensus.num_chunks_in_partition > 0,
            "num_chunks_in_partition must be > 0"
        );
        ensure!(
            self.consensus.num_chunks_in_recall_range > 0,
            "num_chunks_in_recall_range must be > 0"
        );
        // Conservative chunk count ceiling matching RocksDB
        // `RelativeChunkOffset(i32)` and `chunk_index_in_placement`: leaves
        // room for `0..=i32::MAX - 1` chunk offsets plus a one-past-the-end
        // offset in `i32`.
        ensure!(
            self.consensus.num_chunks_in_partition <= u64::from(i32::MAX as u32),
            "num_chunks_in_partition ({}) must be <= {} (i32::MAX): RelativeChunkOffset is signed i32",
            self.consensus.num_chunks_in_partition,
            i32::MAX
        );
        if let Some(resize) = self.consensus.hardforks.fission {
            resize.validate(&self.consensus)?;
        }
        // Zero → genesis capacity math hits log10(0) / NaN during epoch-snapshot build.
        ensure!(
            self.consensus.num_partitions_per_slot.get() > 0,
            "num_partitions_per_slot must be > 0"
        );
        let ingress_proofs_total = self
            .consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_total;
        let assignee_proofs = self
            .consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees;
        // Zero promotes Publish txs without any ingress proof.
        ensure!(
            ingress_proofs_total > 0,
            "consensus.hardforks.frontier.number_of_ingress_proofs_total must be > 0"
        );
        ensure!(
            self.consensus.hardforks.frontier.max_ingress_proofs_per_tx > 0,
            "consensus.hardforks.frontier.max_ingress_proofs_per_tx must be > 0"
        );
        let max_proofs_per_tx = self.consensus.hardforks.frontier.max_ingress_proofs_per_tx;
        ensure!(
            u16::from(ingress_proofs_total) <= max_proofs_per_tx,
            "consensus.hardforks.frontier.number_of_ingress_proofs_total \
             ({ingress_proofs_total}) must be <= max_ingress_proofs_per_tx \
             ({max_proofs_per_tx})"
        );
        let max_proofs_per_signer = self
            .consensus
            .hardforks
            .frontier
            .max_ingress_proofs_per_signer_per_tx;
        ensure!(
            max_proofs_per_signer > 0,
            "consensus.hardforks.frontier.max_ingress_proofs_per_signer_per_tx must be > 0"
        );
        ensure!(
            max_proofs_per_signer <= max_proofs_per_tx,
            "consensus.hardforks.frontier.max_ingress_proofs_per_signer_per_tx \
             ({max_proofs_per_signer}) must be <= max_ingress_proofs_per_tx \
             ({max_proofs_per_tx})"
        );
        ensure!(
            max_proofs_per_signer <= u16::from(MAX_STORED_INGRESS_PROOFS_PER_SIGNER),
            "consensus.hardforks.frontier.max_ingress_proofs_per_signer_per_tx \
             ({max_proofs_per_signer}) must be <= MAX_STORED_INGRESS_PROOFS_PER_SIGNER \
             ({MAX_STORED_INGRESS_PROOFS_PER_SIGNER})"
        );
        let max_proofs_per_block = self
            .consensus
            .hardforks
            .frontier
            .max_ingress_proofs_per_block;
        ensure!(
            max_proofs_per_block >= max_proofs_per_tx,
            "consensus.hardforks.frontier.max_ingress_proofs_per_block \
             ({max_proofs_per_block}) must be >= max_ingress_proofs_per_tx \
             ({max_proofs_per_tx})"
        );
        // Assignee proofs are a subset of the total proofs.
        ensure!(
            assignee_proofs <= ingress_proofs_total,
            "consensus.hardforks.frontier.number_of_ingress_proofs_from_assignees ({assignee_proofs}) \
             must be <= number_of_ingress_proofs_total ({ingress_proofs_total})",
        );
        // Validation clamps the assignee requirement to the miners assigned to the Submit
        // slot, at most `num_partitions_per_slot`. A larger value is never applied.
        ensure!(
            u64::from(assignee_proofs) <= self.consensus.num_partitions_per_slot.get(),
            "consensus.hardforks.frontier.number_of_ingress_proofs_from_assignees ({assignee_proofs}) \
             must be <= num_partitions_per_slot ({})",
            self.consensus.num_partitions_per_slot,
        );

        // ensure that the VDF step cache is >= chunks_per_partition.div_ceil(chunks_per_recall_range)
        let minimum_step_capacity = self
            .consensus
            .num_chunks_in_partition
            .div_ceil(self.consensus.num_chunks_in_recall_range);
        ensure!(
            self.consensus.vdf.max_allowed_vdf_fork_steps >= minimum_step_capacity,
            "vdf.max_allowed_vdf_fork_steps ({}) is smaller than the minimum required to store all recall ranges for a partition ({})",
            &self.consensus.vdf.max_allowed_vdf_fork_steps,
            &minimum_step_capacity
        );
        ensure!(
            self.vdf.validation_batch_size > 0,
            "vdf.validation_batch_size must be > 0"
        );
        ensure!(
            self.vdf.progress_timeout_secs > 0,
            "vdf.progress_timeout_secs must be > 0 (zero would make every wait_for_step instantly bail and reject every block)"
        );
        // Divisor of num_iterations_per_checkpoint(); zero panics at VDF pre-flight.
        ensure!(
            self.consensus.vdf.num_checkpoints_in_vdf_step > 0,
            "vdf.num_checkpoints_in_vdf_step must be > 0"
        );
        // Checked after the checkpoint count, which this value is clamped to, so
        // a zero there reports itself rather than surfacing here. Rayon reads
        // `num_threads(0)` as "size the pool yourself", so a pinned zero would
        // widen the pool to every core instead of narrowing it.
        ensure!(
            self.vdf.parallel_verification_thread_limit > 0,
            "vdf.parallel_verification_thread_limit must be > 0; remove the setting to derive it from the core count"
        );
        // Else iterations-per-checkpoint floor to 0 and VDF steps do no sequential work.
        ensure!(
            self.consensus.vdf.sha_1s_difficulty
                >= self.consensus.vdf.num_checkpoints_in_vdf_step as u64,
            "vdf.sha_1s_difficulty ({}) must be >= vdf.num_checkpoints_in_vdf_step ({})",
            self.consensus.vdf.sha_1s_difficulty,
            self.consensus.vdf.num_checkpoints_in_vdf_step,
        );

        // A reorg within block_migration_depth changes the reset seed of a boundary the VDF
        // loop already crossed only when the loop is about a reset window or more past the
        // fork point (see `irys_vdf::first_divergent_boundary`). With the VDF clocked at ~1
        // step/sec a block spans ~block_time steps, so the confirmation lag is
        // block_migration_depth blocks ≈ block_migration_depth * block_time steps. A reset
        // window of 2x that makes such reorgs, and the recompute they cost, rare unless the
        // chain runs much slower than block_time. This is a heuristic, not a bound, and the
        // loop never waits on it: see `design/docs/vdf-reset-seed-fork-handling.md`.
        let reset_window_steps = self.consensus.vdf.reset_frequency as u64;
        let confirmation_lag_steps = (self.consensus.block_migration_depth as u64)
            .saturating_mul(self.consensus.difficulty_adjustment.block_time);
        // Reject rather than clamp: a saturating 2x would floor the requirement and
        // could accept an under-sized reset window when the true 2x overflows u64.
        let required_reset_window_steps =
            confirmation_lag_steps.checked_mul(2).ok_or_else(|| {
                eyre::eyre!(
                    "2x the confirmation lag overflows u64 (confirmation lag {} steps = block_migration_depth {} x block_time {}s); reduce block_migration_depth or block_time",
                    confirmation_lag_steps,
                    self.consensus.block_migration_depth,
                    self.consensus.difficulty_adjustment.block_time,
                )
            })?;
        ensure!(
            reset_window_steps >= required_reset_window_steps,
            "vdf.reset_frequency ({} steps) must be >= 2x the confirmation lag ({} steps = block_migration_depth {} x block_time {}s); a smaller reset window lets reorgs within the migration depth change reset seeds the VDF already folded",
            reset_window_steps,
            required_reset_window_steps,
            self.consensus.block_migration_depth,
            self.consensus.difficulty_adjustment.block_time,
        );

        // ensure that prune_at_capacity_percent is a sane value
        let prune_at_capacity_percent = self.node_config.cache.prune_at_capacity_percent;
        ensure!(
            prune_at_capacity_percent > 0.0,
            "prune_at_capacity_percent ({}) is too low! (must be >0%)",
            prune_at_capacity_percent
        );
        ensure!(
            prune_at_capacity_percent < 100.0,
            "prune_at_capacity_percent ({}) is too high! (must be <100%)",
            prune_at_capacity_percent
        );

        ensure!(
            self.consensus
                .num_chunks_in_partition
                .is_multiple_of(self.consensus.num_chunks_in_recall_range),
            "num_chunks_in_partition must be a multiple of num_chunks_in_recall_range"
        );

        // Validate mempool fields that are converted to NonZeroUsize or used as semaphore/LRU
        // capacities. A value of zero causes an immediate panic at service startup.
        ensure!(
            self.mempool.max_valid_chunks > 0,
            "mempool.max_valid_chunks must be > 0 (used as an LruCache capacity)"
        );
        ensure!(
            self.mempool.max_preheader_chunks_per_item > 0,
            "mempool.max_preheader_chunks_per_item must be > 0 (used as an LruCache capacity inside PriorityPendingChunks)"
        );
        ensure!(
            self.mempool.max_concurrent_chunk_ingress_tasks > 0,
            "mempool.max_concurrent_chunk_ingress_tasks must be > 0 (used as a Semaphore permit count; zero permits would stall the chunk ingress service)"
        );
        // The control-plane carve-out is optional. `0` means "no reserved
        // lane" — chunk and control-plane messages share the chunk-ingress
        // budget (legacy behaviour, kept so a single-permit config like
        // `max_concurrent_chunk_ingress_tasks = 1` remains valid on upgrade).
        // Any positive value reserves that many permits for control-plane
        // work; the value must leave at least one permit for chunk handlers,
        // so it stays strictly less than the total budget.
        ensure!(
            self.mempool.max_control_plane_concurrent_tasks
                < self.mempool.max_concurrent_chunk_ingress_tasks,
            "mempool.max_control_plane_concurrent_tasks ({}) must be strictly less than max_concurrent_chunk_ingress_tasks ({}) (the control-plane lane is carved out of the total budget and must leave at least one permit for chunk handlers)",
            self.mempool.max_control_plane_concurrent_tasks,
            self.mempool.max_concurrent_chunk_ingress_tasks
        );
        if self.mempool.max_control_plane_concurrent_tasks == 0 {
            tracing::warn!(
                total = self.mempool.max_concurrent_chunk_ingress_tasks,
                "mempool.max_control_plane_concurrent_tasks = 0: control-plane messages \
                 share the chunk-ingress budget (legacy single-lane mode). Chunk floods can \
                 starve control-plane work. Set a positive value to reserve permits."
            );
        }
        ensure!(
            self.mempool.max_valid_items > 0,
            "mempool.max_valid_items must be > 0 (used as an LruCache capacity)"
        );
        ensure!(
            self.mempool.max_invalid_items > 0,
            "mempool.max_invalid_items must be > 0 (used as an LruCache capacity)"
        );
        ensure!(
            self.mempool.max_pending_pledge_items > 0,
            "mempool.max_pending_pledge_items must be > 0 (used as an LruCache capacity)"
        );
        ensure!(
            self.mempool.max_pending_chunk_items > 0,
            "mempool.max_pending_chunk_items must be > 0 (a zero-capacity pending chunk cache would silently drop all pre-header chunks)"
        );
        ensure!(
            self.mempool.max_http_chunk_admission > 0,
            "mempool.max_http_chunk_admission must be > 0 (used as a Semaphore permit count; zero permits would reject every public POST /v1/chunk)"
        );
        ensure!(
            self.mempool.max_http_chunk_waiters > 0,
            "mempool.max_http_chunk_waiters must be > 0 (used as a Semaphore permit count; zero waiters would 503 every POST that cannot admit immediately)"
        );
        ensure!(
            self.mempool.http_chunk_admission_timeout_millis > 0,
            "mempool.http_chunk_admission_timeout_millis must be > 0 (a zero timeout would 503 every POST waiting for admission)"
        );

        // Zero satisfies wait_for_active_peers immediately on the empty snapshot,
        // so genesis nodes would skip sync without ever observing a peer.
        ensure!(
            self.node_config.sync.min_active_peers > 0,
            "sync.min_active_peers must be > 0 (zero makes startup skip sync immediately on the empty snapshot)"
        );

        // The sync asks the block index from groups of this many peers.
        ensure!(
            self.node_config.sync.block_index_peer_count > 0,
            "sync.block_index_peer_count must be > 0 (zero asks no peer for the block index)"
        );

        // The sync asks the block index in batches of this size. The server
        // rejects a query above its maximum. Zero asks for
        // `DEFAULT_BLOCK_INDEX_QUERY_LIMIT` entries.
        ensure!(
            self.node_config.sync.block_batch_size <= crate::MAX_BLOCK_INDEX_QUERY_LIMIT,
            "sync.block_batch_size must be <= {} (the server rejects a larger block index query)",
            crate::MAX_BLOCK_INDEX_QUERY_LIMIT
        );

        // For nodes joining an existing network the chain_sync `count == 0`
        // skip path is only recovered via the periodic sync check. If the
        // operator disables the periodic check (or sets the interval to 0), a node that boots
        // before its trusted peers are reachable will stay unsynced
        // indefinitely. Reject that combination at config validation rather
        // than letting the node silently sit cold.
        if self.node_config.node_mode.joins_existing_network() {
            let periodic_disabled = !self.node_config.sync.enable_periodic_sync_check
                || self.node_config.sync.periodic_sync_check_interval_secs == 0;
            ensure!(
                !periodic_disabled,
                "Miner and Observer nodes require sync.enable_periodic_sync_check = true \
                 and sync.periodic_sync_check_interval_secs > 0; without periodic re-engagement \
                 a node that boots before any peers are reachable would stay unsynced indefinitely"
            );
        }

        // publish_ledger_epoch_length must be > 0 if set, and must not overflow when multiplied
        if let Some(n) = self.consensus.epoch.publish_ledger_epoch_length {
            ensure!(
                n > 0,
                "publish_ledger_epoch_length must be > 0 when set (got {})",
                n
            );
            ensure!(
                n.checked_mul(self.consensus.epoch.num_blocks_in_epoch)
                    .is_some(),
                "publish_ledger_epoch_length ({}) * num_blocks_in_epoch ({}) overflows u64",
                n,
                self.consensus.epoch.num_blocks_in_epoch
            );
        }

        // These feed the slot-lifetime / expiry multiply (`epoch_length *
        // num_blocks_in_epoch`) on every path, including test mode where the
        // slot-lifetime > block_tree_depth guard below is skipped. A zero in either
        // collapses every slot's lifetime to 0 blocks (so every slot reads as expired
        // immediately) and can panic the runtime `checked_mul(...).expect(...)` expiry
        // math. Reject unconditionally, matching the publish_ledger_epoch_length check.
        ensure!(
            self.consensus.epoch.num_blocks_in_epoch > 0,
            "num_blocks_in_epoch must be > 0"
        );
        ensure!(
            self.consensus.epoch.submit_ledger_epoch_length > 0,
            "submit_ledger_epoch_length must be > 0"
        );

        // Difficulty params: reject at startup rather than panic/freeze later in
        // producer and validators (calculate_difficulty / adjust_difficulty).
        let diff = &self.consensus.difficulty_adjustment;
        ensure!(
            diff.block_time > 0,
            "difficulty_adjustment.block_time must be > 0"
        );
        ensure!(
            diff.difficulty_adjustment_interval > 0,
            "difficulty_adjustment.difficulty_adjustment_interval must be > 0"
        );
        // Mirror calculate_difficulty's (factor * 100) → u128 / u32 conversions.
        let hundred = Decimal::from(100_u32);
        ensure!(
            diff.max_difficulty_adjustment_factor > Decimal::ONE,
            "difficulty_adjustment.max_difficulty_adjustment_factor ({}) must be > 1",
            diff.max_difficulty_adjustment_factor
        );
        ensure!(
            diff.max_difficulty_adjustment_factor
                .checked_mul(hundred)
                .is_some(),
            "difficulty_adjustment.max_difficulty_adjustment_factor ({}) * 100 overflows Decimal",
            diff.max_difficulty_adjustment_factor
        );
        ensure!(
            diff.min_difficulty_adjustment_factor >= Decimal::ZERO,
            "difficulty_adjustment.min_difficulty_adjustment_factor ({}) must be >= 0",
            diff.min_difficulty_adjustment_factor
        );
        let min_threshold = diff
            .min_difficulty_adjustment_factor
            .checked_mul(hundred)
            .ok_or_else(|| {
                eyre::eyre!(
                    "difficulty_adjustment.min_difficulty_adjustment_factor ({}) * 100 overflows Decimal",
                    diff.min_difficulty_adjustment_factor
                )
            })?;
        ensure!(
            min_threshold <= Decimal::from(u32::MAX),
            "difficulty_adjustment.min_difficulty_adjustment_factor ({}) * 100 must fit in u32",
            diff.min_difficulty_adjustment_factor
        );

        // Else epochs_per_year() floors to 0 and storage fees divide by zero.
        let seconds_per_epoch = diff
            .block_time
            .checked_mul(self.consensus.epoch.num_blocks_in_epoch)
            .ok_or_else(|| {
                eyre::eyre!(
                    "block_time ({}) * num_blocks_in_epoch ({}) overflows u64",
                    diff.block_time,
                    self.consensus.epoch.num_blocks_in_epoch
                )
            })?;
        ensure!(
            seconds_per_epoch <= ConsensusConfig::SECONDS_PER_YEAR,
            "epoch duration ({}s) must be <= one year ({}s); block_time={}, num_blocks_in_epoch={}",
            seconds_per_epoch,
            ConsensusConfig::SECONDS_PER_YEAR,
            diff.block_time,
            self.consensus.epoch.num_blocks_in_epoch,
        );

        // Fee math multiplies years by epochs_per_year() as plain u64, which
        // panics under overflow-checks. Zero divisors are rejected above, so
        // epochs_per_year() cannot panic here.
        let epochs_per_year = self.consensus.epochs_per_year();
        ensure!(
            self.consensus
                .safe_minimum_number_of_years
                .checked_mul(epochs_per_year)
                .is_some(),
            "safe_minimum_number_of_years ({}) * epochs_per_year ({}) overflows u64",
            self.consensus.safe_minimum_number_of_years,
            epochs_per_year
        );

        // NC-0042 / deep-reorg safety: a term-ledger slot's lifetime must exceed
        // the reorg window. Once a slot expires, the promotion filter and refund
        // walk resolve each expired tx's ledger inclusion through the *migrated*
        // block index (`canonical_submit_height` / `migrated_predecessor_total`),
        // which is only branch-invariant BELOW the reorg floor. Deep reorgs
        // can now rewind already-migrated blocks up to `block_tree_depth`
        // deep, so if a slot's lifetime is shorter than that window it could
        // expire while an expired tx's inclusion is still reorg-mutable — two
        // honest nodes could then resolve different inclusions and fork. A slot
        // lives `epoch_length * num_blocks_in_epoch` blocks, so require that to
        // exceed `block_tree_depth` for every ledger whose expiry is resolved
        // this way.
        //
        // Enforced for real networks only: test configs deliberately use tiny
        // epochs and never trigger deep adversarial reorgs (resolution there
        // stays within the controlled, shallow-reorg regime).
        if !self.node_config.run_mode.is_test() {
            let num_blocks_in_epoch = self.consensus.epoch.num_blocks_in_epoch;
            // (config field, epochs-until-expiry) for every ledger whose
            // expired-tx inclusion is resolved via the migrated block index.
            //
            // `publish_ledger_epoch_length` is intentionally NOT in this list:
            // Publish-ledger expiry never resolves an expired tx's inclusion through
            // the migrated-index / by-hash walk this guard protects (only Submit and
            // the Cascade term ledgers do — see `ledger_expiry`), so its lifetime
            // need not exceed `block_tree_depth`. (It has its own overflow check
            // above.)
            let mut slot_lifetimes = vec![(
                "submit_ledger_epoch_length",
                self.consensus.epoch.submit_ledger_epoch_length,
            )];
            // The Cascade term ledgers (OneYear/ThirtyDay) expire and refund via
            // the same migrated-index walk; ThirtyDay is the tightest bound.
            if let Some(cascade) = self.consensus.hardforks.cascade.as_ref() {
                slot_lifetimes.push((
                    "cascade.thirty_day_epoch_length",
                    cascade.thirty_day_epoch_length,
                ));
                slot_lifetimes.push((
                    "cascade.one_year_epoch_length",
                    cascade.one_year_epoch_length,
                ));
            }
            for (field, epoch_length) in slot_lifetimes {
                // checked_mul, not saturating: an overflowing product would clamp to
                // u64::MAX and silently satisfy the `> block_tree_depth` guard below,
                // yet the runtime expiry math (`TermLedger::get_expired_slot_indexes`'s
                // `checked_mul(...).expect(...)`) would then panic on the same overflow.
                // Reject it here, matching the publish_ledger_epoch_length check above.
                let slot_lifetime_blocks = epoch_length
                    .checked_mul(num_blocks_in_epoch)
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "{field} ({epoch_length}) * num_blocks_in_epoch \
                             ({num_blocks_in_epoch}) overflows u64"
                        )
                    })?;
                ensure!(
                    slot_lifetime_blocks > self.consensus.block_tree_depth,
                    "{field} ({epoch_length}) * num_blocks_in_epoch ({num_blocks_in_epoch}) = slot \
                     lifetime {slot_lifetime_blocks} blocks must be > block_tree_depth ({}): \
                     expired-tx promotion/refund resolution reads the migrated block index, which \
                     deep reorgs can rewind up to block_tree_depth deep — a shorter slot lifetime \
                     leaves an expired tx's inclusion reorg-mutable, risking a consensus fork \
                     (NC-0042)",
                    self.consensus.block_tree_depth,
                );
            }

            // Real networks only (test fixtures deliberately use tiny epochs).
            // Expiry/settlement is committed at epoch blocks. The reorg-mutable
            // window is exactly block_tree_depth heights (finalized_height =
            // head - block_tree_depth in forkchoice_markers). Epoch boundaries are
            // num_blocks_in_epoch apart, so num_blocks_in_epoch >= block_tree_depth
            // already leaves at most one boundary reorg-mutable — no reorg can
            // straddle a settled expiry. `>=` is the exact bound; the strict `>`
            // below keeps one extra block of margin.
            ensure!(
                self.consensus.epoch.num_blocks_in_epoch > self.consensus.block_tree_depth,
                "num_blocks_in_epoch ({}) must be > block_tree_depth ({}) so no reorg can straddle a finalized epoch-block expiry",
                self.consensus.epoch.num_blocks_in_epoch,
                self.consensus.block_tree_depth,
            );

            // Tx anchors must resolve INSIDE the reorg window so prevalidation's
            // inclusion/anchor walks can confirm them branch-correctly by-hash. A
            // tx anchored older than the tree would fall to the by-height index/MBH
            // shortcut, which is only branch-invariant below the reorg floor
            // — see `get_previous_tx_inclusions` and the ingress-anchor walk in
            // `block_discovery`. `tx_anchor_expiry_depth` bounds how old a tx anchor
            // can be, so cap it at `block_tree_depth`. (`ingress_proof_anchor_expiry_depth`
            // is deliberately NOT capped: ingress anchors past the floor are resolved
            // from the finalized index, which is safe.)
            ensure!(
                u64::from(self.consensus.mempool.tx_anchor_expiry_depth)
                    <= self.consensus.block_tree_depth,
                "tx_anchor_expiry_depth ({}) must be <= block_tree_depth ({}): a tx anchored older \
                 than the reorg window would be resolved via the by-height index shortcut, which is \
                 only branch-invariant below the reorg floor — risking a consensus fork",
                self.consensus.mempool.tx_anchor_expiry_depth,
                self.consensus.block_tree_depth,
            );

            // The ingress-proof anchor window must be at least the tx-anchor
            // window. Prevalidation builds the ingress anchor set from the by-hash
            // tx-anchor walk (which reaches `tx_anchor_expiry_depth` deep) extended
            // by the finalized block index; a shorter ingress window than the tx
            // window has no shipped use and would make the ingress set narrower
            // than the by-hash walk it is derived from. Keep the ordering explicit.
            // (Not capped above — ingress anchors past the reorg floor are resolved
            // from the finalized index, which is safe.)
            ensure!(
                self.consensus.mempool.ingress_proof_anchor_expiry_depth
                    >= u16::from(self.consensus.mempool.tx_anchor_expiry_depth),
                "ingress_proof_anchor_expiry_depth ({}) must be >= tx_anchor_expiry_depth ({})",
                self.consensus.mempool.ingress_proof_anchor_expiry_depth,
                self.consensus.mempool.tx_anchor_expiry_depth,
            );
        }

        Ok(())
    }
}

impl Deref for Config {
    type Target = CombinedConfigInner;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

#[derive(Debug)]
pub struct CombinedConfigInner {
    pub consensus: ConsensusConfig,
    pub node_config: NodeConfig,
    // composite configs - here to amortize the creation cost
    pub vdf: VdfConfig,
    pub mempool: MempoolConfig,
    pub peer_id: IrysPeerId,
}

impl From<&NodeConfig> for VdfConfig {
    fn from(value: &NodeConfig) -> Self {
        // Exhaustive destructuring of both source structs: adding a field to
        // either `VdfConsensusConfig` or `VdfNodeConfig` without wiring it here
        // becomes a compile error, not a silent drop (the previous field-by-field
        // merge silently dropped `core_pinning`).
        let VdfConsensusConfig {
            reset_frequency,
            num_checkpoints_in_vdf_step,
            max_allowed_vdf_fork_steps,
            sha_1s_difficulty,
        } = value.consensus_config().vdf;
        // `value.vdf` is borrowed through `&NodeConfig`; all its fields are `Copy`,
        // so ref-destructure and copy out (no clone).
        let VdfNodeConfig {
            parallel_verification_thread_limit,
            core_pinning,
            free_run,
            throttle,
            progress_timeout_secs,
            validation_batch_size,
        } = &value.vdf;

        // A pass hands one checkpoint per thread, so the surplus is pure
        // oversubscription — doubly so, since two pools are built from this
        // limit and it also floors `validation_batch_size`. Clamped here
        // because this merge is the only place that sees both halves.
        let parallel_verification_thread_limit =
            (*parallel_verification_thread_limit).min(num_checkpoints_in_vdf_step);

        Self {
            reset_frequency,
            parallel_verification_thread_limit,
            num_checkpoints_in_vdf_step,
            max_allowed_vdf_fork_steps,
            sha_1s_difficulty,
            throttle: *throttle,
            progress_timeout_secs: *progress_timeout_secs,
            validation_batch_size: *validation_batch_size,
            core_pinning: *core_pinning,
            free_run: *free_run,
        }
    }
}

impl From<&NodeConfig> for MempoolConfig {
    fn from(value: &NodeConfig) -> Self {
        let consensus = value.consensus_config().mempool;
        Self {
            max_pending_pledge_items: value.mempool.max_pending_pledge_items,
            max_pledges_per_item: value.mempool.max_pledges_per_item,
            max_pending_chunk_items: value.mempool.max_pending_chunk_items,
            max_chunks_per_item: value.mempool.max_chunks_per_item,
            max_preheader_chunks_per_item: value.mempool.max_preheader_chunks_per_item,
            max_preheader_data_path_bytes: value.mempool.max_preheader_data_path_bytes,
            max_valid_items: value.mempool.max_valid_items,
            max_invalid_items: value.mempool.max_invalid_items,
            max_valid_chunks: value.mempool.max_valid_chunks,
            max_valid_submit_txs: value.mempool.max_valid_submit_txs,
            max_valid_commitment_addresses: value.mempool.max_valid_commitment_addresses,
            max_commitments_per_address: value.mempool.max_commitments_per_address,
            max_pending_ingress_proofs: value.mempool.max_pending_ingress_proofs,
            max_pending_ingress_proofs_per_signer: value
                .mempool
                .max_pending_ingress_proofs_per_signer,
            max_pending_ingress_proofs_per_submit_assigned_signer: value
                .mempool
                .max_pending_ingress_proofs_per_submit_assigned_signer,
            // consensus
            max_data_txs_per_block: consensus.max_data_txs_per_block,
            max_commitment_txs_per_block: consensus.max_commitment_txs_per_block,
            anchor_expiry_depth: consensus.tx_anchor_expiry_depth,
            commitment_fee: consensus.commitment_fee,
            max_concurrent_mempool_tasks: value.mempool.max_concurrent_mempool_tasks,
            max_concurrent_chunk_ingress_tasks: value.mempool.max_concurrent_chunk_ingress_tasks,
            max_control_plane_concurrent_tasks: value.mempool.max_control_plane_concurrent_tasks,
            chunk_writer_buffer_size: value.mempool.chunk_writer_buffer_size,
            max_http_chunk_admission: value.mempool.max_http_chunk_admission,
            max_http_chunk_waiters: value.mempool.max_http_chunk_waiters,
            http_chunk_admission_timeout_millis: value.mempool.http_chunk_admission_timeout_millis,
            http_ingest_waits_for_module_write: value.mempool.http_ingest_waits_for_module_write,
        }
    }
}

/// # VDF (Verifiable Delay Function) Configuration
///
/// Settings for the time-delay proof mechanism used in consensus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VdfConfig {
    /// VDF reset frequency in global steps
    /// Formula: blocks_between_resets × vdf_steps_per_block
    /// Example: 50 blocks × 12 steps = 600 global steps
    /// At 12s/block target, resets occur every ~10 minutes
    pub reset_frequency: usize,

    /// Maximum number of threads to use for parallel VDF verification
    pub parallel_verification_thread_limit: usize,

    /// Number of checkpoints to include in each VDF step
    pub num_checkpoints_in_vdf_step: usize,

    /// Minimum number of steps to store in FIFO VecDeque to allow for network forks
    pub max_allowed_vdf_fork_steps: u64,

    /// Target number of SHA-1 operations per second for VDF calibration
    pub sha_1s_difficulty: u64,

    /// When true, the local step uses a 25ms floor instead of one second.
    /// See `VdfNodeConfig::throttle`.
    pub throttle: bool,

    /// See `VdfNodeConfig::progress_timeout_secs`.
    pub progress_timeout_secs: u64,

    /// See `VdfNodeConfig::validation_batch_size`.
    pub validation_batch_size: usize,

    /// See `VdfNodeConfig::core_pinning`. Controls VDF-thread CPU pinning.
    pub core_pinning: CorePinning,

    /// See `VdfNodeConfig::free_run`. Whether the thread computes its own steps.
    pub free_run: VdfFreeRun,
}

impl VdfConfig {
    /// Returns the number of iterations per checkpoint,
    /// computed as the floor of (step difficulty ÷ number of checkpoints in a step).
    pub fn num_iterations_per_checkpoint(&self) -> u64 {
        self.sha_1s_difficulty / self.num_checkpoints_in_vdf_step as u64
    }
}

/// # Mempool Configuration
///
/// Controls how unconfirmed transactions are managed before inclusion in blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MempoolConfig {
    /// Maximum number of data transactions that can be included in a single block
    pub max_data_txs_per_block: u64,

    /// Maximum number of commitment transactions allowed in a single block
    pub max_commitment_txs_per_block: u64,

    /// The number of blocks a given anchor (tx or block hash) is valid for.
    /// The anchor must be included within the last X blocks otherwise the transaction it anchors will drop.
    pub anchor_expiry_depth: u8,

    /// Maximum number of addresses in the LRU cache for out-of-order stakes and pledges
    /// Controls memory usage for tracking transactions that arrive before their dependencies
    pub max_pending_pledge_items: usize,

    /// Maximum number of pending pledge transactions allowed per address
    /// Limits the resources that can be consumed by a single address
    pub max_pledges_per_item: usize,

    /// Maximum number of transaction data commitments to keep in the pending cache
    /// For transactions whose chunks arrive before the transaction header
    pub max_pending_chunk_items: usize,

    /// Maximum number of chunks that can be cached per data commitment
    /// Prevents memory exhaustion from excessive chunk storage for a single transaction
    pub max_chunks_per_item: usize,

    /// Maximum number of pre-header chunks to keep per data commitment before the header arrives
    /// Limits speculative storage window for out-of-order chunks
    pub max_preheader_chunks_per_item: usize,

    /// Maximum allowed pre-header data_path bytes for chunk proofs
    /// Mitigates DoS on speculative chunk storage before header arrival
    pub max_preheader_data_path_bytes: usize,

    /// Maximum number of valid tx txids to keep track of
    /// Decreasing this will increase the amount of validation the node will have to perform
    pub max_valid_items: usize,

    /// Maximum number of invalid tx txids to keep track of
    /// Decreasing this will increase the amount of validation the node will have to perform
    pub max_invalid_items: usize,

    /// Fee required for commitment transactions (stake, unstake, pledge, unpledge)
    pub commitment_fee: u64,

    /// Maximum number of valid chunk hashes to keep track of
    /// Prevents re-processing and re-gossipping of recently seen chunks
    pub max_valid_chunks: usize,

    /// Maximum number of data transactions to hold in mempool
    /// Prevents unbounded growth. Conservative: max_data_txs_per_block * block_migration_depth * 3
    pub max_valid_submit_txs: usize,

    /// Maximum number of addresses with pending commitment transactions
    /// Prevents unbounded growth. Conservative: num_staked_miners * 3
    pub max_valid_commitment_addresses: usize,

    /// Maximum commitment transactions per address
    /// Limits the resources that can be consumed by a single address
    pub max_commitments_per_address: usize,

    /// See `MempoolNodeConfig::max_pending_ingress_proofs`.
    pub max_pending_ingress_proofs: usize,

    /// See `MempoolNodeConfig::max_pending_ingress_proofs_per_signer`.
    pub max_pending_ingress_proofs_per_signer: usize,

    /// See `MempoolNodeConfig::max_pending_ingress_proofs_per_submit_assigned_signer`.
    pub max_pending_ingress_proofs_per_submit_assigned_signer: usize,

    /// Maximum number of concurrent handlers for mempool messages
    pub max_concurrent_mempool_tasks: usize,

    /// Maximum number of concurrent handlers for chunk ingress messages
    pub max_concurrent_chunk_ingress_tasks: usize,

    /// Reserved concurrency for control-plane messages (`IngestIngressProof`,
    /// `ProcessPendingChunks`) on the chunk ingress service. Carved out of
    /// `max_concurrent_chunk_ingress_tasks` so total peak concurrency is
    /// unchanged; chunk floods still cannot starve control-plane work.
    pub max_control_plane_concurrent_tasks: usize,

    /// Backpressure channel capacity for the async chunk write-behind buffer
    pub chunk_writer_buffer_size: usize,

    /// Max public `POST /v1/chunk` bodies admitted and not yet finished by ingress.
    pub max_http_chunk_admission: usize,
    /// Max decoded public POSTs waiting for an admission permit
    /// (`http_chunk_admission_timeout_millis`).
    pub max_http_chunk_waiters: usize,
    /// Monotonic wait for an admission permit, in milliseconds.
    pub http_chunk_admission_timeout_millis: u64,
    /// See `MempoolNodeConfig::http_ingest_waits_for_module_write`.
    pub http_ingest_waits_for_module_write: bool,
}

impl MempoolConfig {
    /// Creates a `MempoolConfig` with sensible defaults for testing
    #[cfg(any(test, feature = "test-utils"))]
    pub fn testing() -> Self {
        Self {
            max_data_txs_per_block: 100,
            max_commitment_txs_per_block: 100,
            anchor_expiry_depth: 50,
            max_pending_pledge_items: 100,
            max_pledges_per_item: 10,
            max_pending_chunk_items: 100,
            max_chunks_per_item: 100,
            max_preheader_chunks_per_item: 10,
            max_preheader_data_path_bytes: 1024,
            max_valid_items: 1000,
            max_invalid_items: 1000,
            commitment_fee: 100,
            max_valid_chunks: 1000,
            max_valid_submit_txs: 1000,
            max_valid_commitment_addresses: 100,
            max_commitments_per_address: 10,
            max_pending_ingress_proofs: 4096,
            max_pending_ingress_proofs_per_signer: 8,
            max_pending_ingress_proofs_per_submit_assigned_signer: 64,
            max_concurrent_mempool_tasks: 10,
            max_concurrent_chunk_ingress_tasks: 10,
            max_control_plane_concurrent_tasks: 4,
            chunk_writer_buffer_size: 4096,
            max_http_chunk_admission: 256,
            max_http_chunk_waiters: 32,
            http_chunk_admission_timeout_millis: 5000,
            http_ingest_waits_for_module_write: false,
        }
    }
}

pub mod serde_utils {

    use std::time::Duration;

    use rust_decimal::Decimal;
    use serde::{Deserialize as _, Deserializer, Serializer};

    use crate::storage_pricing::Amount;

    /// deserialize the token amount from a float.
    /// The float is expected to be in a format of 1.42.
    pub fn token_amount<'de, T: std::fmt::Debug, D>(deserializer: D) -> Result<Amount<T>, D::Error>
    where
        D: Deserializer<'de>,
    {
        amount_from_float(deserializer, |dec| Amount::<T>::token(dec))
    }

    /// deserialize the percentage amount from a number (not a string).
    ///
    /// The number is expected to be:
    /// - 0.1 (10%)
    /// - 1.0 (100%)
    pub fn percentage_amount<'de, T: std::fmt::Debug, D>(
        deserializer: D,
    ) -> Result<Amount<T>, D::Error>
    where
        D: Deserializer<'de>,
    {
        amount_from_float(deserializer, |dec| Amount::<T>::percentage(dec))
    }

    fn amount_from_float<'de, T: std::fmt::Debug, D>(
        deserializer: D,
        dec_to_amount: impl Fn(Decimal) -> eyre::Result<Amount<T>>,
    ) -> Result<Amount<T>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw_float = f64::deserialize(deserializer)?;
        let decimal = Decimal::try_from(raw_float).map_err(serde::de::Error::custom)?;
        let amount = dec_to_amount(decimal).map_err(serde::de::Error::custom)?;
        Ok(amount)
    }

    /// Deserialize a secp256k1 private key from a hex encoded string slice
    pub fn signing_key_from_hex<'de, D>(
        deserializer: D,
    ) -> Result<k256::ecdsa::SigningKey, D::Error>
    where
        D: Deserializer<'de>,
    {
        let bytes = String::deserialize(deserializer)?;
        let decoded = hex::decode(bytes.as_bytes()).map_err(serde::de::Error::custom)?;
        let key =
            k256::ecdsa::SigningKey::from_slice(&decoded).map_err(serde::de::Error::custom)?;
        Ok(key)
    }

    pub fn serializes_signing_key<S>(
        key: &k256::ecdsa::SigningKey,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Convert to bytes and then hex-encode
        let key_bytes = key.to_bytes();
        let hex_string = hex::encode(key_bytes);
        serializer.serialize_str(&hex_string)
    }

    pub fn serializes_token_amount<S, T>(
        amount: &Amount<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: std::fmt::Debug,
    {
        // Convert to bytes and then hex-encode
        let decimal = amount
            .token_to_decimal()
            .map_err(serde::ser::Error::custom)?;
        let float: f64 = decimal
            .try_into()
            .expect("decimal to be convertible to a f64");
        serializer.serialize_f64(float)
    }

    pub fn serializes_percentage_amount<S, T>(
        amount: &Amount<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: std::fmt::Debug,
    {
        // Convert to bytes and then hex-encode
        let decimal = amount
            .percentage_to_decimal()
            .map_err(serde::ser::Error::custom)?;
        let float: f64 = decimal
            .try_into()
            .expect("decimal to be convertible to a f64");
        serializer.serialize_f64(float)
    }

    /// Deserialize a timestamp drift value (stored as `u64` in TOML) into a `u128`
    pub fn u128_millis_from_u64<'de, D>(deserializer: D) -> Result<u128, D::Error>
    where
        D: Deserializer<'de>,
    {
        let val = u64::deserialize(deserializer)?;
        Ok(val as u128)
    }

    /// Serialize a `u128` timestamp drift value as a `u64` so it can be encoded by `toml`
    /// As this stores time and only 15 seconds, the 128 bit -> 64bit conversion is not a concern
    pub fn u128_millis_to_u64<S>(value: &u128, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // this type conversion is safe as time stores a value of 15 seconds, and not millions of years
        serializer.serialize_u64(*value as u64)
    }

    pub fn duration_from_string<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_duration_string(&s).map_err(serde::de::Error::custom)
    }

    fn parse_duration_string(s: &str) -> Result<Duration, String> {
        if let Some(secs_str) = s.strip_suffix('s') {
            let secs: u64 = secs_str
                .parse()
                .map_err(|_| format!("Invalid duration number: {secs_str}"))?;
            Ok(Duration::from_secs(secs))
        } else if let Some(millis_str) = s.strip_suffix("ms") {
            let millis: u64 = millis_str
                .parse()
                .map_err(|_| format!("Invalid duration number: {millis_str}"))?;
            Ok(Duration::from_millis(millis))
        } else {
            Err(format!("Duration must end with 's' or 'ms': {s}"))
        }
    }

    pub fn serialize_duration_string<S>(
        duration: &Duration,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let s = format!("{}s", duration.as_secs());
        serializer.serialize_str(&s)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{H256, PeerAddress, RethPeerInfo};

    use super::*;
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use toml;

    /// `crates/config/templates`, found from the test's package directory at run time: an
    /// `env!("CARGO_MANIFEST_DIR")` would tie this crate's test binary to one checkout.
    pub(super) fn templates_dir() -> PathBuf {
        let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is set by cargo test and nextest");
        PathBuf::from(manifest_dir)
            .parent()
            .expect("crates/types has a parent directory")
            .join("config")
            .join("templates")
    }

    /// Publish storage fees pay for the ingress proof total before Delta and for the
    /// slot replica count from Delta.
    #[test]
    fn publish_replica_count_switches_at_delta() {
        use crate::hardfork_config::Delta;
        use crate::storage_pricing::{Amount, ReplicaCount};

        let activation = UnixTimestamp::from_secs(1_000);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.num_partitions_per_slot = ReplicaCount::new(10);
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 3;
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Amount::percentage(rust_decimal_macros::dec!(0.5))
                .unwrap(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);

        assert_eq!(
            config.publish_replica_count_at(UnixTimestamp::from_secs(999)),
            ReplicaCount::new(3)
        );
        assert_eq!(
            config.publish_replica_count_at(activation),
            ReplicaCount::new(10)
        );
    }

    /// The ingress proof reward pool is one inclusion reward share for each required proof
    /// before Delta, and `ingress_proof_reward_pool_percent` of `term_fee` in total from Delta.
    #[test]
    fn ingress_proof_reward_pool_switches_at_delta() {
        use crate::hardfork_config::Delta;
        use crate::storage_pricing::Amount;

        let activation = UnixTimestamp::from_secs(1_000);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.immediate_tx_inclusion_reward_percent =
            Amount::percentage(rust_decimal_macros::dec!(0.05)).unwrap();
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 3;
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Amount::percentage(rust_decimal_macros::dec!(0.5))
                .unwrap(),
            ingress_proof_reward_pool_percent: Amount::percentage(rust_decimal_macros::dec!(0.02))
                .unwrap(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let term_fee = U256::from(1_000);

        // 3 proofs x 5% x 1000
        assert_eq!(
            config
                .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(999), term_fee)
                .unwrap(),
            U256::from(150)
        );
        // 2% x 1000, not the 5% inclusion share
        assert_eq!(
            config
                .ingress_proof_reward_pool_at(activation, term_fee)
                .unwrap(),
            U256::from(20)
        );
    }

    /// The derived default (cores - 2) exceeds this on any wide host.
    #[test]
    fn vdf_thread_limit_is_clamped_to_the_checkpoint_count() {
        let mut node_config = NodeConfig::testing();
        let checkpoints = node_config
            .consensus_config()
            .vdf
            .num_checkpoints_in_vdf_step;
        node_config.vdf.parallel_verification_thread_limit = checkpoints * 4;

        assert_eq!(
            node_config.vdf().parallel_verification_thread_limit,
            checkpoints,
            "a limit above the checkpoint count must be clamped to it"
        );
    }

    /// A ceiling, not an assignment — a narrow host keeps its smaller limit.
    #[test]
    fn vdf_thread_limit_below_the_checkpoint_count_is_left_alone() {
        let mut node_config = NodeConfig::testing();
        let checkpoints = node_config
            .consensus_config()
            .vdf
            .num_checkpoints_in_vdf_step;
        assert!(
            checkpoints > 1,
            "test needs headroom below the checkpoint count"
        );
        node_config.vdf.parallel_verification_thread_limit = 1;

        assert_eq!(
            node_config.vdf().parallel_verification_thread_limit,
            1,
            "a limit under the checkpoint count must survive the merge"
        );
    }

    /// The merge only puts a ceiling on the limit, so a pinned zero survives it
    /// and must be refused before it reaches the pool builder.
    #[test]
    fn vdf_thread_limit_of_zero_is_refused() {
        let mut node_config = NodeConfig::testing();
        node_config.vdf.parallel_verification_thread_limit = 0;

        let err = Config::new(node_config, IrysPeerId::random())
            .validate()
            .expect_err("a zero thread limit must fail validation");
        assert!(
            err.to_string()
                .contains("vdf.parallel_verification_thread_limit must be > 0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_deserialize_consensus_config_from_toml() {
        let toml_data = r#"
        chain_id = 1270
        token_price_safe_range = 1.0
        annual_cost_per_gb = 0.01
        decay_rate = 0.01
        chunk_size = 32
        segments_per_chunk = 4
        block_migration_depth = 6
        block_tree_depth = 50
        num_chunks_in_partition = 10
        num_chunks_in_recall_range = 2
        num_partitions_per_slot = 1
        entropy_packing_iterations = 1000
        safe_minimum_number_of_years = 200
        stake_value = 20000.0
        pledge_base_value = 950.0
        pledge_decay = 0.9
        immediate_tx_inclusion_reward_percent = 0.05
        minimum_term_fee_usd = 0.01

        [genesis]
        genesis_price = 1.0
        miner_address = "0x0000000000000000000000000000000000000000"
        reward_address = "0x0000000000000000000000000000000000000000"
        last_epoch_hash = "11111111111111111111111111111111"
        vdf_seed = "11111111111111111111111111111111"
        # Optional: if omitted, defaults to vdf_seed
        # vdf_next_seed = "22222222222222222222222222222222"
        timestamp_millis = 0

        [reth]
        gas_limit = 30000000

        [reth.genesis_evm_state.alloc.0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32]
        balance = "0x152cf4e72a974f1c0000"

        [reth.genesis_evm_state.alloc.0xa93225cbf141438629f1bd906a31a1c5401ce924]
        balance = "0x152cf4e72a974f1c0000"

        [mempool]
        max_data_txs_per_block = 100
        max_data_tx_chunks = 20971520
        max_commitment_txs_per_block = 100
        tx_anchor_expiry_depth = 20
        ingress_proof_anchor_expiry_depth = 200
        commitment_anchor_expiry_depth = 100
        commitment_fee = 100



        [difficulty_adjustment]
        block_time = 1
        difficulty_adjustment_interval = 1209600000
        max_difficulty_adjustment_factor = 4
        min_difficulty_adjustment_factor = 0.25

        [vdf]
        reset_frequency = 1200
        max_allowed_vdf_fork_steps = 60000
        num_checkpoints_in_vdf_step = 25
        sha_1s_difficulty = 1000

        [block_reward_config]
        inflation_cap = 100000000
        half_life_secs = 126144000

        [epoch]
        capacity_scalar = 100
        num_blocks_in_epoch = 100
        submit_ledger_epoch_length = 5

        [ema]
        price_adjustment_interval = 10

        [hardforks.frontier]
        number_of_ingress_proofs_total = 1
        number_of_ingress_proofs_from_assignees = 0

        [hardforks.aurora]
        minimum_commitment_tx_version = 2
        activation_timestamp = "2026-01-15T11:30:00+00:00"

        [hardforks.borealis]
        activation_timestamp = "1970-01-01T00:00:00+00:00"

        [hardforks.cascade]
        activation_timestamp = "1970-01-01T00:00:00+00:00"
        one_year_epoch_length = 365
        thirty_day_epoch_length = 30
        annual_cost_per_gb = 0.028

        # Delta parameters other than the activation take their serde defaults.
        [hardforks.delta]
        activation_timestamp = "1970-01-01T00:00:00+00:00"

        [hardforks.echo]
        activation_height = 0

        [hardforks.fission]
        activation_timestamp = "1970-01-01T00:00:00+00:00"
        partition_chunks = 10
        recall_chunks = 2
        target_ingress_bytes_per_second = 3
        minimum_partition_ids = 0
        entropy_packing_iterations = 1000

        "#;

        // Create the expected config
        let expected_config = ConsensusConfig::testing();
        let expected_toml_data = toml::to_string(&expected_config).unwrap();
        // for debugging purposes
        println!("{expected_toml_data}");

        // Deserialize the TOML string into a ConsensusConfig
        let config = toml::from_str::<ConsensusConfig>(toml_data)
            .expect("Failed to deserialize ConsensusConfig from TOML");

        // Assert the entire struct matches
        assert_eq!(config, expected_config);
    }

    #[test]
    fn test_deserialize_config_from_toml() {
        let toml_data = r#"
        node_mode = "Genesis"
        sync_mode = "Full"
        base_directory = "~/.tmp/.irys"
        consensus = "Testing"
        mining_key = "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0"
        reward_address = "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32"
        peer_filter_mode = "trusted_and_handshake"
        genesis_peer_discovery_timeout_millis = 10000
        stake_pledge_drives = false
        initial_whitelist = ["127.0.0.1:8080"]
        initial_stake_and_pledge_whitelist = [
            "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32",
            "0xa93225cbf141438629f1bd906a31a1c5401ce924"
        ]

        [[trusted_peers]]
        gossip = "127.0.0.1:8081"
        api = "127.0.0.1:8080"

        [trusted_peers.execution]
        peering_tcp_addr = "127.0.0.1:30303"
        peer_id = "0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"

        [[oracles]]
        type = "mock"
        initial_price = 1.0
        incremental_change = 0.00000000000001
        smoothing_interval = 15

        [storage]
        num_writes_before_sync = 1

        [data_sync]
        max_pending_chunk_requests = 1000
        max_storage_throughput_bps = 209715200
        bandwidth_adjustment_interval = "5s"
        chunk_request_timeout = "10s"


        [gossip]
        bind_ip = "127.0.0.1"
        bind_port = 0
        public_ip = "127.0.0.1"
        public_port = 0

        [packing.local]
        cpu_packing_concurrency = 4
        gpu_packing_batch_size = 1024

        [cache]
        cache_clean_lag = 2

        [http]
        bind_ip = "127.0.0.1"
        bind_port = 0
        public_ip = "127.0.0.1"
        public_port = 0

        [reth.network]
        use_random_ports = true
        bind_ip = "0.0.0.0"
        bind_port = 0
        public_ip = "0.0.0.0"
        public_port = 0

        [vdf]
        parallel_verification_thread_limit = 8
        throttle = true

        [mempool]
        max_pending_pledge_items = 100
        max_pledges_per_item = 100
        max_pending_chunk_items = 30
        max_chunks_per_item = 500
        max_preheader_chunks_per_item= 64
        max_preheader_data_path_bytes= 65536
        max_invalid_items = 10_000
        max_valid_items = 10_000
        max_valid_chunks = 10000
        max_valid_submit_txs = 3000
        max_valid_commitment_addresses = 300
        max_commitments_per_address = 20
        "#;

        // Create the expected config
        let mut expected_config = NodeConfig::testing();
        expected_config.consensus = ConsensusOptions::Testing;
        expected_config.base_directory = PathBuf::from("~/.tmp/.irys");
        expected_config.peer_filter_mode = PeerFilterMode::TrustedAndHandshake;
        expected_config.trusted_peers = vec![PeerAddress {
            api: "127.0.0.1:8080".parse().expect("valid SocketAddr expected"),
            gossip: "127.0.0.1:8081".parse().expect("valid SocketAddr expected"),
            execution: RethPeerInfo {
                peering_tcp_addr: "127.0.0.1:30303".parse().unwrap(),
                peer_id: "0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000".parse().unwrap(),
            },
        }];
        expected_config.initial_whitelist = vec!["127.0.0.1:8080".parse().unwrap()];
        expected_config.initial_stake_and_pledge_whitelist = vec![
            "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32"
                .parse()
                .unwrap(),
            "0xa93225cbf141438629f1bd906a31a1c5401ce924"
                .parse()
                .unwrap(),
        ];
        // Set network_defaults to match what deserialization will produce (using default_network_defaults)
        expected_config.network_defaults.bind_ip = "0.0.0.0".to_string();
        // Set explicit IPs to match the old-style TOML config
        expected_config.gossip.public_ip = Some("127.0.0.1".to_string());
        expected_config.gossip.bind_ip = Some("127.0.0.1".to_string());
        expected_config.http.public_ip = Some("127.0.0.1".to_string());
        expected_config.http.bind_ip = Some("127.0.0.1".to_string());
        expected_config.http.expose_internal_api = false;
        expected_config.reth.network.public_ip = Some("0.0.0.0".to_string());
        expected_config.reth.network.bind_ip = Some("0.0.0.0".to_string());
        // TOML doesn't include these fields, so they default to production values
        expected_config.run_mode = RunMode::default();
        expected_config.database = DatabaseConfig::default();
        expected_config.sync = SyncConfig::default();
        expected_config.reth.db_sync_mode = DbSyncMode::Durable;
        expected_config.reth.cross_block_cache_size_megabytes = None;
        expected_config.reth.additional_validation_tasks = 2;
        expected_config.vdf.core_pinning = CorePinning::default();
        // TOML omits `max_control_plane_concurrent_tasks` to mirror operator
        // configs that pre-date the field; the serde fallback uses
        // `MempoolNodeConfig::default()` which intentionally sets `0` (legacy
        // single-lane mode) so a single-permit operator config remains valid
        // on upgrade.
        let mempool_defaults = MempoolNodeConfig::default();
        expected_config.mempool.max_concurrent_mempool_tasks =
            mempool_defaults.max_concurrent_mempool_tasks;
        expected_config.mempool.max_concurrent_chunk_ingress_tasks =
            mempool_defaults.max_concurrent_chunk_ingress_tasks;
        expected_config.mempool.max_control_plane_concurrent_tasks = 0;
        expected_config.mempool.max_http_chunk_admission =
            mempool_defaults.max_http_chunk_admission;
        expected_config.mempool.max_http_chunk_waiters = mempool_defaults.max_http_chunk_waiters;
        // An omitted key takes the production default.
        expected_config.storage.entropy_sweep_interval_millis = 1000;
        expected_config.storage.entropy_sweep_max_bytes = node::DEFAULT_ENTROPY_SWEEP_MAX_BYTES;
        expected_config.storage.entropy_coalesce_hole_bytes =
            node::DEFAULT_ENTROPY_COALESCE_HOLE_BYTES;
        expected_config.storage.entropy_read_grace_ms = node::DEFAULT_ENTROPY_READ_GRACE_MS;
        expected_config.storage.entropy_read_batch_bytes = node::DEFAULT_ENTROPY_READ_BATCH_BYTES;
        expected_config.storage.entropy_readahead_bytes = node::DEFAULT_ENTROPY_READAHEAD_BYTES;
        expected_config.storage.entropy_readahead_cache_bytes =
            node::DEFAULT_ENTROPY_READAHEAD_CACHE_BYTES;
        expected_config.storage.intervals_persist_secs = node::DEFAULT_INTERVALS_PERSIST_SECS;
        // Omitted `min_durable_interval_ms` takes the production default (2000).
        // `NodeConfig::testing()` pins 0 and must not be the expectation here.
        expected_config.storage.min_durable_interval_ms = node::DEFAULT_MIN_DURABLE_INTERVAL_MS;
        // Omitted headroom stays at four fifths of the pending-byte ceiling.
        expected_config.storage.durable_headroom_permille = node::DEFAULT_DURABLE_HEADROOM_PERMILLE;
        // Omitted `recall_direct_io` is the production default (true); `testing()` pins false.
        expected_config.storage.recall_direct_io = StorageSyncConfig::default().recall_direct_io;
        // Omitted `max_cache_size_bytes` takes the production default (64 GiB); `testing()` pins 10 GiB.
        expected_config.cache.max_cache_size_bytes = node::DEFAULT_MAX_CACHE_SIZE_BYTES;
        // for debugging purposes

        let expected_toml_data = toml::to_string(&expected_config).unwrap();
        println!("{expected_toml_data}");

        // Deserialize the TOML string into a NodeConfig
        let config = toml::from_str::<NodeConfig>(toml_data)
            .expect("Failed to deserialize NodeConfig from TOML");

        // Assert the entire struct matches
        assert_eq!(config, expected_config);
    }

    #[rstest::rstest]
    #[case::idle(
        r#"cpu_packing_thread_priority = "idle""#,
        node::CpuPackingThreadPriority::Idle
    )]
    #[case::nice(
        "cpu_packing_thread_priority = { nice = 10 }",
        node::CpuPackingThreadPriority::Nice(10)
    )]
    #[case::negative_nice(
        "cpu_packing_thread_priority = { nice = -5 }",
        node::CpuPackingThreadPriority::Nice(-5)
    )]
    fn cpu_packing_thread_priority_parses_from_toml(
        #[case] raw: &str,
        #[case] expected: node::CpuPackingThreadPriority,
    ) {
        let parsed: node::LocalPackingConfig = toml::from_str(raw).unwrap();
        assert_eq!(parsed.cpu_packing_thread_priority, expected);
    }

    #[test]
    fn test_roundtrip_toml_serdes() {
        let cfg = NodeConfig::testing();
        let enc = toml::to_string_pretty(&cfg).unwrap();
        let dec: NodeConfig = toml::from_str(&enc).unwrap();
        let mut expected = cfg;
        // Unread keys are accepted and not written back.
        expected.storage.entropy_sweep_interval_millis = 1000;
        expected.storage.drop_recall_page_cache = false;
        // A config file cannot change the two read sizes.
        expected.storage.entropy_read_batch_bytes = node::DEFAULT_ENTROPY_SWEEP_MAX_BYTES;
        expected.storage.entropy_readahead_bytes = node::DEFAULT_ENTROPY_SWEEP_MAX_BYTES;
        assert_eq!(expected, dec);
    }

    /// Older configs may still name these keys. The two unread keys parse and
    /// are not written back. A node file cannot change the two read sizes:
    /// both stay at the sweep cap. Code can still assign those fields.
    #[test]
    fn ignored_storage_keys_parse_and_read_sizes_stay_at_the_sweep_cap() {
        let raw = "
            entropy_sweep_interval_millis = 5
            drop_recall_page_cache = true
            entropy_read_batch_bytes = 1
            entropy_readahead_bytes = 1
        ";
        let cfg: StorageSyncConfig = toml::from_str(raw).expect("older keys must still parse");
        assert_eq!(cfg.entropy_sweep_interval_millis, 5);
        assert!(cfg.drop_recall_page_cache);
        assert_eq!(
            cfg.entropy_read_batch_bytes,
            node::DEFAULT_ENTROPY_SWEEP_MAX_BYTES,
            "entropy_read_batch_bytes is still an operator knob"
        );
        assert_eq!(
            cfg.entropy_readahead_bytes,
            node::DEFAULT_ENTROPY_SWEEP_MAX_BYTES,
            "entropy_readahead_bytes is still an operator knob"
        );
        let written = toml::to_string(&cfg).unwrap();
        assert!(
            !written.contains("entropy_sweep_interval_millis"),
            "{written}"
        );
        assert!(!written.contains("drop_recall_page_cache"), "{written}");
        assert!(!written.contains("entropy_read_batch_bytes"), "{written}");
        assert!(!written.contains("entropy_readahead_bytes"), "{written}");

        let overridden = StorageSyncConfig {
            entropy_read_batch_bytes: 256 * 1024,
            entropy_readahead_bytes: 0,
            ..StorageSyncConfig::default()
        };
        assert_eq!(overridden.entropy_read_batch_bytes, 256 * 1024);
        assert_eq!(overridden.entropy_readahead_bytes, 0);
    }

    /// Minimal-but-complete `NodeConfig` TOML fixture missing only the
    /// `[metrics]` block; used by both `metrics_bind_ip_*` tests below.
    /// Mirrors the fixture in `test_deserialize_config_from_toml`.
    const TOML_WITHOUT_METRICS: &str = r#"
        node_mode = "Genesis"
        sync_mode = "Full"
        base_directory = "~/.tmp/.irys"
        consensus = "Testing"
        mining_key = "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0"
        reward_address = "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32"
        peer_filter_mode = "trusted_and_handshake"
        genesis_peer_discovery_timeout_millis = 10000
        stake_pledge_drives = false
        initial_whitelist = ["127.0.0.1:8080"]
        initial_stake_and_pledge_whitelist = [
            "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32",
            "0xa93225cbf141438629f1bd906a31a1c5401ce924"
        ]

        [[trusted_peers]]
        gossip = "127.0.0.1:8081"
        api = "127.0.0.1:8080"

        [trusted_peers.execution]
        peering_tcp_addr = "127.0.0.1:30303"
        peer_id = "0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"

        [[oracles]]
        type = "mock"
        initial_price = 1.0
        incremental_change = 0.00000000000001
        smoothing_interval = 15

        [storage]
        num_writes_before_sync = 1

        [data_sync]
        max_pending_chunk_requests = 1000
        max_storage_throughput_bps = 209715200
        bandwidth_adjustment_interval = "5s"
        chunk_request_timeout = "10s"


        [gossip]
        bind_ip = "127.0.0.1"
        bind_port = 0
        public_ip = "127.0.0.1"
        public_port = 0

        [packing.local]
        cpu_packing_concurrency = 4
        gpu_packing_batch_size = 1024

        [cache]
        cache_clean_lag = 2

        [http]
        bind_ip = "127.0.0.1"
        bind_port = 0
        public_ip = "127.0.0.1"
        public_port = 0

        [reth.network]
        use_random_ports = true
        bind_ip = "0.0.0.0"
        bind_port = 0
        public_ip = "0.0.0.0"
        public_port = 0

        [vdf]
        parallel_verification_thread_limit = 8
        throttle = true

        [mempool]
        max_pending_pledge_items = 100
        max_pledges_per_item = 100
        max_pending_chunk_items = 30
        max_chunks_per_item = 500
        max_preheader_chunks_per_item= 64
        max_preheader_data_path_bytes= 65536
        max_invalid_items = 10_000
        max_valid_items = 10_000
        max_valid_chunks = 10000
        max_valid_submit_txs = 3000
        max_valid_commitment_addresses = 300
        max_commitments_per_address = 20
    "#;

    #[test]
    fn metrics_bind_ip_defaults_to_loopback() {
        // Fixture omits the [metrics] section entirely — tests the
        // #[serde(default)] fall-through for already-deployed configs.
        let cfg: NodeConfig =
            toml::from_str(TOML_WITHOUT_METRICS).expect("minimal config should deserialise");
        assert_eq!(cfg.metrics.bind_ip, "127.0.0.1");
    }

    #[test]
    fn metrics_bind_ip_overridable_via_toml() {
        let toml = format!("{TOML_WITHOUT_METRICS}\n\n[metrics]\nbind_ip = \"10.0.0.5\"\n");
        let cfg: NodeConfig =
            toml::from_str(&toml).expect("config with explicit [metrics] should deserialise");
        assert_eq!(cfg.metrics.bind_ip, "10.0.0.5");
    }

    #[test]
    fn test_parse_testnet_config_template() {
        let template_path = templates_dir().join("testnet_config.toml");

        println!("path: {template_path:?}");

        let template_content = std::fs::read_to_string(&template_path)
            .expect("Failed to read testnet_config.toml template");

        let config = toml::from_str::<NodeConfig>(&template_content)
            .expect("Failed to parse testnet_config.toml template");

        // Basic sanity checks - just verify it parsed successfully
        assert!(matches!(config.node_mode, NodeMode::Miner));

        // Check consensus config fields
        let consensus = config.consensus_config();
        assert_eq!(consensus.chain_id, 1270);
    }

    #[test]
    fn test_parse_mainnet_config_template() {
        let template_path = templates_dir().join("mainnet_config.toml");

        println!("path: {template_path:?}");

        let template_content = std::fs::read_to_string(&template_path)
            .expect("Failed to read mainnet_config.toml template");

        let config = toml::from_str::<NodeConfig>(&template_content)
            .expect("Failed to parse mainnet_config.toml template");

        // Basic sanity checks - just verify it parsed successfully
        assert!(matches!(config.node_mode, NodeMode::Miner));

        // Check consensus config fields
        let consensus = config.consensus_config();
        assert_eq!(consensus.chain_id, 3282);

        // Miner mode requires this pin (Config::validate).
        assert_eq!(
            consensus.expected_genesis_hash,
            Some(H256::from_base58(
                "2Pgf5vJvvFifTnyJy9gTg31Yba2HFh2hC6imqsmJqdF7"
            ))
        );
    }

    #[test]
    fn test_publish_ledger_epoch_length_validation() {
        // Some(0) should fail
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .epoch
            .publish_ledger_epoch_length = Some(0);
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_err());

        // Some(1) should pass
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .epoch
            .publish_ledger_epoch_length = Some(1);
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_ok());

        // None should pass
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .epoch
            .publish_ledger_epoch_length = None;
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_ok());

        // u64::MAX should fail (overflow with num_blocks_in_epoch)
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .epoch
            .publish_ledger_epoch_length = Some(u64::MAX);
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_submit_slot_lifetime_vs_block_tree_depth_validation() {
        // NC-0042 / deep-reorg guard: in non-test (production) mode a term-ledger
        // slot's lifetime (epoch_length * num_blocks_in_epoch) must exceed
        // block_tree_depth, so an expired tx's inclusion is always below the reorg
        // floor where the migrated-index fast path is branch-invariant. The
        // testing default block_tree_depth is 50.

        // Production, lifetime <= block_tree_depth -> rejected.
        let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        // submit_ledger_epoch_length default 5 * num_blocks_in_epoch 5 = 25 <= 50.
        node_config.consensus.get_mut().epoch.num_blocks_in_epoch = 5;
        let config = Config::new_with_random_peer_id(node_config);
        let err = config
            .validate()
            .expect_err("slot lifetime <= block_tree_depth must fail in production")
            .to_string();
        assert!(
            err.contains("NC-0042"),
            "expected the slot-lifetime guard, got: {err}"
        );

        // Production, lifetime > block_tree_depth (default 5 * 100 = 500 > 50) -> ok.
        let node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_ok());

        // Test mode: the guard is skipped even when the invariant is violated.
        let mut node_config = NodeConfig::testing(); // RunMode::Test
        node_config.consensus.get_mut().epoch.num_blocks_in_epoch = 5; // 25 <= 50
        let config = Config::new_with_random_peer_id(node_config);
        assert!(
            config.validate().is_ok(),
            "test-mode configs must skip the slot-lifetime guard"
        );

        // Cascade arm: a Cascade term-ledger whose lifetime <= block_tree_depth is
        // rejected even when Submit passes. submit 5 * 11 = 55 > 50 (ok), but
        // thirty_day 4 * 11 = 44 <= 50 — so the guard must fire on the Cascade arm.
        let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        {
            let c = node_config.consensus.get_mut();
            c.epoch.num_blocks_in_epoch = 11;
            c.hardforks.cascade = Some(crate::hardfork_config::Cascade {
                activation_timestamp: crate::UnixTimestamp::from_secs(0),
                one_year_epoch_length: 365, // 365 * 11 = 4015 > 50 (ok)
                thirty_day_epoch_length: 4, // 4 * 11 = 44 <= 50 (fails)
                annual_cost_per_gb: crate::hardfork_config::Cascade::default_annual_cost_per_gb(),
            });
        }
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("a Cascade term-ledger lifetime <= block_tree_depth must fail")
            .to_string();
        assert!(
            err.contains("cascade.thirty_day_epoch_length") && err.contains("NC-0042"),
            "expected the Cascade thirty-day slot-lifetime guard, got: {err}"
        );

        // Overflow: epoch_length * num_blocks_in_epoch must be rejected (not saturated
        // to u64::MAX), so a config that validates can't later panic in the runtime
        // expiry math (`TermLedger::get_expired_slot_indexes`'s checked_mul.expect).
        let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        {
            let c = node_config.consensus.get_mut();
            c.epoch.num_blocks_in_epoch = 2;
            c.epoch.submit_ledger_epoch_length = u64::MAX; // u64::MAX * 2 overflows
        }
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("an overflowing slot lifetime must be rejected, not saturated")
            .to_string();
        assert!(
            err.contains("overflows u64"),
            "expected the slot-lifetime overflow guard, got: {err}"
        );
    }

    #[test]
    fn mainnet_and_testnet_geometry_match_the_crate() {
        assert_eq!(
            ConsensusConfig::mainnet().data_tree_geometry().unwrap(),
            irys_data_tree::Geometry::MAINNET
        );
        assert_eq!(
            ConsensusConfig::testnet().data_tree_geometry().unwrap(),
            irys_data_tree::Geometry::MAINNET
        );
    }

    #[test]
    fn testing_geometry_matches_the_crate() {
        assert_eq!(
            ConsensusConfig::testing().data_tree_geometry().unwrap(),
            irys_data_tree::Geometry::TESTING
        );
    }

    /// A consensus file written before `segments_per_chunk` existed still loads, with
    /// 4 KiB segments, and hashes the same as one that writes the preset value.
    #[test]
    fn omitted_segments_per_chunk_defaults_to_4kib_segments() {
        let mainnet = ConsensusConfig::mainnet();
        let full = toml::to_string(&mainnet).expect("mainnet consensus serializes");
        let line = format!("segments_per_chunk = {}\n", mainnet.segments_per_chunk);
        assert_eq!(full.matches(line.as_str()).count(), 1, "{full}");
        let without = full.replace(line.as_str(), "");

        let parsed: ConsensusConfig =
            toml::from_str(&without).expect("a config without segments_per_chunk loads");

        assert_eq!(
            parsed.chunk_size / u64::from(parsed.segments_per_chunk),
            consensus::DEFAULT_SEGMENT_SIZE
        );
        assert_eq!(parsed.segments_per_chunk, mainnet.segments_per_chunk);
        assert_eq!(parsed.keccak256_hash(), mainnet.keccak256_hash());
    }

    /// The default is fixed for the standard chunk, so a smaller chunk that omits the
    /// field is refused at load instead of running with some other segment size.
    #[test]
    fn omitted_segments_per_chunk_fails_validation_for_a_small_chunk() {
        let testing = ConsensusConfig::testing();
        let full = toml::to_string(&testing).expect("testing consensus serializes");
        let line = format!("segments_per_chunk = {}\n", testing.segments_per_chunk);
        assert_eq!(full.matches(line.as_str()).count(), 1, "{full}");
        let parsed: ConsensusConfig = toml::from_str(&full.replace(line.as_str(), ""))
            .expect("a config without segments_per_chunk loads");

        let mut node_config = NodeConfig::testing();
        *node_config.consensus.get_mut() = parsed;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("64 segments cannot split a 32-byte chunk");
        assert!(
            err.to_string().contains("invalid data tree geometry"),
            "got: {err}"
        );
    }

    #[test]
    fn admission_cap_does_not_change_data_tree_geometry() {
        let mut consensus = ConsensusConfig::testing();
        let geometry = consensus.data_tree_geometry().unwrap();
        consensus.mempool.max_data_tx_chunks = 1;
        assert_eq!(consensus.data_tree_geometry().unwrap(), geometry);
    }

    #[rstest]
    #[case::not_power_of_two(32, 3)]
    #[case::above_maximum(1 << 20, 512)]
    #[case::not_a_divisor(96, 64)]
    #[case::zero(32, 0)]
    fn validate_rejects_an_invalid_data_tree_geometry(
        #[case] chunk_size: u64,
        #[case] segments_per_chunk: u32,
    ) {
        let mut node_config = NodeConfig::testing();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.chunk_size = chunk_size;
            consensus.segments_per_chunk = segments_per_chunk;
        }
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("an invalid data tree geometry must fail validation");
        assert!(
            err.to_string().contains("invalid data tree geometry"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_rejects_a_chunk_larger_than_packing_supports() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().chunk_size =
            ConsensusConfig::CHUNK_SIZE + crate::merkle::HASH_SIZE as u64;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("packing has a fixed maximum chunk size")
            .to_string();
        assert!(
            err.contains("C/CUDA packing") && err.contains("262144"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_rejects_max_data_tx_chunks_above_tree_limit() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().mempool.max_data_tx_chunks = u64::from(u32::MAX) + 1;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("max_data_tx_chunks must not exceed the tree limit")
            .to_string();
        assert!(err.contains("MAX_CHUNK_COUNT"), "got: {err}");
    }

    #[test]
    fn validate_rejects_a_chunk_size_entropy_cannot_fill() {
        let mut odd = NodeConfig::testing();
        odd.consensus.get_mut().chunk_size = 48;
        let err = Config::new_with_random_peer_id(odd)
            .validate()
            .expect_err("entropy is built from whole 32-byte hashes")
            .to_string();
        assert!(
            err.contains("chunk_size"),
            "expected the chunk size guard, got: {err}"
        );
    }

    #[test]
    fn validate_rejects_zero_writes_before_sync() {
        let mut zero = NodeConfig::testing();
        zero.storage.num_writes_before_sync = 0;
        let err = Config::new_with_random_peer_id(zero)
            .validate()
            .expect_err("num_writes_before_sync = 0 divides packing sync")
            .to_string();
        assert!(
            err.contains("num_writes_before_sync"),
            "expected the sync divisor guard, got: {err}"
        );

        let mut one = NodeConfig::testing();
        one.storage.num_writes_before_sync = 1;
        Config::new_with_random_peer_id(one)
            .validate()
            .expect("a sync interval of 1 is the testing value");
    }

    #[test]
    fn validate_rejects_zero_pending_write_ceiling() {
        let mut node_config = NodeConfig::testing();
        node_config.storage.max_pending_write_bytes = Some(0);
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("a zero pending-write ceiling would halt body migration")
            .to_string();
        assert!(err.contains("max_pending_write_bytes"), "got: {err}");

        let mut node_config = NodeConfig::testing();
        node_config.storage.max_pending_write_bytes = Some(1);
        Config::new_with_random_peer_id(node_config)
            .validate()
            .expect("any positive ceiling is accepted; the worker floors it");

        let mut node_config = NodeConfig::testing();
        node_config.storage.entropy_sweep_max_bytes = 0;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("a zero entropy sweep cap is not a valid pread or pwrite")
            .to_string();
        assert!(err.contains("entropy_sweep_max_bytes"), "got: {err}");

        let mut node_config = NodeConfig::testing();
        node_config.storage.entropy_sweep_max_bytes = 1;
        Config::new_with_random_peer_id(node_config)
            .validate()
            .expect("any positive entropy sweep cap is accepted");
    }

    #[test]
    fn validate_rejects_genesis_gas_limit_above_maximum() {
        let mut node_config = NodeConfig::testing();
        let reth = &mut node_config.consensus.get_mut().reth;
        reth.gas_limit = reth.max_gas_limit + 1;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("a genesis gas limit above the maximum must be rejected")
            .to_string();
        assert!(err.contains("reth.max_gas_limit"), "got: {err}");
    }

    #[test]
    fn validate_rejects_gas_limit_exceeding_engine_request_limit() {
        // Largest gas limit whose worst-case payload still fits.
        let max_gas_limit = (ENGINE_CLIENT_MAX_REQUEST_BYTES - ENGINE_PAYLOAD_OVERHEAD_BYTES) / 2
            * EIP_7623_FLOOR_GAS_PER_BYTE;

        for consensus in [
            ConsensusConfig::testing(),
            ConsensusConfig::testnet(),
            ConsensusConfig::mainnet(),
        ] {
            assert!(consensus.reth.max_gas_limit <= max_gas_limit);
        }

        let mut at_limit = NodeConfig::testing();
        at_limit.consensus.get_mut().reth.max_gas_limit = max_gas_limit;
        Config::new_with_random_peer_id(at_limit)
            .validate()
            .expect("a gas limit at the bound is accepted");

        let mut over = NodeConfig::testing();
        over.consensus.get_mut().reth.max_gas_limit = max_gas_limit + EIP_7623_FLOOR_GAS_PER_BYTE;
        let err = Config::new_with_random_peer_id(over)
            .validate()
            .expect_err("a gas limit above the bound must be rejected")
            .to_string();
        assert!(err.contains("reth.max_gas_limit"), "got: {err}");
        assert!(
            // (10 MiB - 1 MiB) / 2 bytes of calldata at 10 gas per byte, plus the
            // 9 gas that integer division leaves below the next byte.
            err.contains("maximum allowed reth.max_gas_limit: 47185929"),
            "got: {err}"
        );

        let mut max = NodeConfig::testing();
        max.consensus.get_mut().reth.max_gas_limit = u64::MAX;
        let err = Config::new_with_random_peer_id(max)
            .validate()
            .expect_err("u64::MAX must not overflow the bound")
            .to_string();
        assert!(err.contains("engine payload"), "got: {err}");
    }

    #[test]
    fn validate_rejects_zero_peer_response_cap() {
        assert_eq!(
            NodeConfig::testing().max_peer_response_bytes,
            32 * 1024 * 1024,
            "testing() must use the 32 MiB default"
        );
        assert_eq!(
            NodeConfig::testnet().max_peer_response_bytes,
            32 * 1024 * 1024,
            "testnet() must use the 32 MiB default"
        );

        let mut node_config = NodeConfig::testing();
        node_config.max_peer_response_bytes = 0;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("a zero response cap rejects every peer body")
            .to_string();
        assert!(err.contains("max_peer_response_bytes"), "got: {err}");

        let mut node_config = NodeConfig::testing();
        node_config.max_peer_response_bytes = 1;
        Config::new_with_random_peer_id(node_config)
            .validate()
            .expect("any positive cap is accepted");
    }

    #[test]
    fn validate_rejects_zero_block_index_peer_count() {
        let mut node_config = NodeConfig::testing();
        node_config.sync.block_index_peer_count = 0;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("zero peers per block index request")
            .to_string();
        assert!(err.contains("block_index_peer_count"), "got: {err}");

        let mut node_config = NodeConfig::testing();
        node_config.sync.block_index_peer_count = 1;
        Config::new_with_random_peer_id(node_config)
            .validate()
            .expect("any positive peer count is accepted");
    }

    #[test]
    fn validate_rejects_block_batch_size_above_the_block_index_query_maximum() {
        let mut node_config = NodeConfig::testing();
        node_config.sync.block_batch_size = crate::MAX_BLOCK_INDEX_QUERY_LIMIT + 1;
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("batch above the server maximum")
            .to_string();
        assert!(err.contains("block_batch_size"), "got: {err}");

        // Zero asks for `DEFAULT_BLOCK_INDEX_QUERY_LIMIT` entries.
        for block_batch_size in [0, crate::MAX_BLOCK_INDEX_QUERY_LIMIT] {
            let mut node_config = NodeConfig::testing();
            node_config.sync.block_batch_size = block_batch_size;
            Config::new_with_random_peer_id(node_config)
                .validate()
                .expect("batch within the server maximum is accepted");
        }
    }

    #[test]
    fn validate_rejects_epoch_shorter_than_reorg_window() {
        // Expiry+settlement is committed at epoch blocks; a finalized epoch block is
        // irreversible only because it falls block_tree_depth behind head (see
        // forkchoice_markers::finalized_height). If an epoch spans fewer blocks than
        // the reorg window, more than one epoch transition can be unfinalized at once
        // and a single reorg could straddle a settled expiry. Production-only invariant.
        let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        {
            let c = node_config.consensus.get_mut();
            c.epoch.num_blocks_in_epoch = 10;
            c.block_tree_depth = 50; // 10 <= 50 must be rejected
            c.epoch.submit_ledger_epoch_length = 6; // 6*10=60 > 50 so the NC-0042 slot-lifetime guard passes first
        }
        let err = Config::new_with_random_peer_id(node_config)
            .validate()
            .expect_err("epoch shorter than block_tree_depth must be rejected in production")
            .to_string();
        // Assert on a substring UNIQUE to this guard: the NC-0042 message also contains
        // "num_blocks_in_epoch", so keying on that would false-pass without the guard.
        assert!(
            err.contains("straddle"),
            "expected the reorg-window guard, got: {err}"
        );

        // Boundary: EQUAL must also be rejected — the guard is strict `>`. At
        // num_blocks_in_epoch == block_tree_depth at most one epoch transition is
        // reorg-mutable (so `>=` would already be safe); the strict `>` keeps one
        // block of margin, and this pins that we don't weaken it without intent.
        let mut equal_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        {
            let c = equal_config.consensus.get_mut();
            c.epoch.num_blocks_in_epoch = 50;
            c.block_tree_depth = 50; // 50 == 50 must still be rejected (strict >)
            c.epoch.submit_ledger_epoch_length = 6; // 6*50=300 > 50 so NC-0042 passes first
        }
        let equal_err = Config::new_with_random_peer_id(equal_config)
            .validate()
            .expect_err("epoch equal to block_tree_depth must be rejected in production")
            .to_string();
        assert!(
            equal_err.contains("straddle"),
            "expected the reorg-window guard for the equality case, got: {equal_err}"
        );
    }

    #[test]
    fn validate_accepts_epoch_longer_than_reorg_window() {
        let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        {
            let c = node_config.consensus.get_mut();
            c.epoch.num_blocks_in_epoch = 100; // 100 > 50 is fine
            c.block_tree_depth = 50;
            c.epoch.submit_ledger_epoch_length = 6; // 6*100 > 50, NC-0042 also satisfied
        }
        Config::new_with_random_peer_id(node_config)
            .validate()
            .expect("epoch longer than block_tree_depth must validate in production");
    }

    #[test]
    fn test_tx_anchor_expiry_depth_vs_block_tree_depth_validation() {
        // Production: tx_anchor_expiry_depth must not exceed block_tree_depth, so a
        // tx anchor always resolves inside the reorg window (branch-correct by-hash).
        // testing default is block_tree_depth = 50.
        let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        node_config
            .consensus
            .get_mut()
            .mempool
            .tx_anchor_expiry_depth = 60; // > 50
        let config = Config::new_with_random_peer_id(node_config);
        let err = config
            .validate()
            .expect_err("tx_anchor_expiry_depth > block_tree_depth must fail in production")
            .to_string();
        assert!(
            err.contains("tx_anchor_expiry_depth"),
            "expected the tx-anchor vs tree-depth guard, got: {err}"
        );

        // Production: tx_anchor_expiry_depth == block_tree_depth (testing default 50) -> ok.
        let node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_ok());

        // Test mode: the guard is skipped even when violated (tests set tiny
        // block_tree_depth without lowering tx_anchor_expiry_depth).
        let mut node_config = NodeConfig::testing(); // RunMode::Test
        node_config
            .consensus
            .get_mut()
            .mempool
            .tx_anchor_expiry_depth = 60;
        let config = Config::new_with_random_peer_id(node_config);
        assert!(
            config.validate().is_ok(),
            "test-mode configs must skip the tx-anchor vs tree-depth guard"
        );
    }

    #[test]
    fn commitment_anchor_expiry_depth_invariant() {
        // Must be >= block_migration_depth. Unconditional (applies in test mode too).
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .mempool
            .commitment_anchor_expiry_depth = 3; // < block_migration_depth (6)
        let config = Config::new_with_random_peer_id(node_config);
        let _ = config
            .validate()
            .expect_err("commitment_anchor_expiry_depth < block_migration_depth must fail");

        // May EXCEED block_tree_depth (unlike tx_anchor_expiry_depth): validated via
        // finalized index below the reorg floor.
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .mempool
            .commitment_anchor_expiry_depth = 100; // > block_tree_depth (50)
        let config = Config::new_with_random_peer_id(node_config);
        config
            .validate()
            .expect("commitment_anchor_expiry_depth may exceed block_tree_depth");
    }

    #[test]
    fn test_with_expected_genesis_hash() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        assert!(config.consensus.expected_genesis_hash.is_none());

        let hash = H256::from_base58("5VoHFxVrC4WM7VHDwUJrFWZ2yVJXkY3JHEsR2U9bQxXH");
        let updated = config.clone().with_expected_genesis_hash(hash);

        assert_eq!(updated.consensus.expected_genesis_hash, Some(hash));
        assert_eq!(updated.consensus.chain_id, config.consensus.chain_id);
        assert_eq!(updated.peer_id(), config.peer_id());
    }

    #[test]
    fn test_cascade_activation_timestamp_valid() {
        use crate::UnixTimestamp;
        use crate::hardfork_config::Cascade;

        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_ok());

        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(5000),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.validate().is_ok());
    }
}

#[cfg(test)]
mod validate_tests {
    use super::*;
    use crate::{PeerAddress, RethPeerInfo};
    use rstest::rstest;
    use rust_decimal_macros::dec;

    fn valid_config() -> Config {
        Config::new_with_random_peer_id(NodeConfig::testing())
    }

    fn config_with_consensus(f: impl FnOnce(&mut ConsensusConfig)) -> Config {
        let mut nc = NodeConfig::testing();
        f(nc.consensus.get_mut());
        Config::new_with_random_peer_id(nc)
    }

    fn config_with_node(f: impl FnOnce(&mut NodeConfig)) -> Config {
        let mut nc = NodeConfig::testing();
        f(&mut nc);
        Config::new_with_random_peer_id(nc)
    }

    /// A config in a joining mode with every joining precondition already met, so
    /// a test can knock out exactly the one rule it means to exercise instead of
    /// tripping whichever fires first.
    fn joining_config(mode: NodeMode, f: impl FnOnce(&mut NodeConfig)) -> Config {
        config_with_node(|nc| {
            nc.node_mode = mode;
            nc.consensus.get_mut().expected_genesis_hash = Some(H256::zero());
            nc.trusted_peers = vec![PeerAddress {
                api: "127.0.0.1:8080".parse().expect("valid SocketAddr"),
                gossip: "127.0.0.1:8081".parse().expect("valid SocketAddr"),
                execution: RethPeerInfo::default(),
            }];
            f(nc);
        })
    }

    #[test]
    fn valid_testing_config_passes_validation() {
        valid_config()
            .validate()
            .expect("testing config should pass validation");
    }

    #[rstest]
    #[case::tree_depth_equal_to_migration_depth(
        |c: &mut ConsensusConfig| {
            c.block_tree_depth = u64::from(c.block_migration_depth);
        },
        "Block tree depth"
    )]
    #[case::tree_depth_less_than_migration_depth(
        |c: &mut ConsensusConfig| {
            c.block_tree_depth = 1;
            c.block_migration_depth = 2;
        },
        "Block tree depth"
    )]
    #[case::tree_depth_below_two(
        |c: &mut ConsensusConfig| {
            c.block_migration_depth = 0;
            c.block_tree_depth = 1;
        },
        "must be at least 2"
    )]
    #[case::anchor_expiry_less_than_migration_depth(
        |c: &mut ConsensusConfig| {
            c.block_migration_depth = 6;
            c.mempool.tx_anchor_expiry_depth = 5;
        },
        "tx_anchor_expiry_depth"
    )]
    #[case::ingress_proof_anchor_expiry_at_twice_migration_depth(
        |c: &mut ConsensusConfig| {
            c.block_migration_depth = 6;
            c.mempool.ingress_proof_anchor_expiry_depth = 12;
        },
        "must be > 2 * block_migration_depth"
    )]
    fn validate_rejects_depth_invariant_violations(
        #[case] mutate: fn(&mut ConsensusConfig),
        #[case] expected_msg: &str,
    ) {
        let cfg = config_with_consensus(mutate);
        let err = cfg.validate().unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains(expected_msg),
            "expected error containing {expected_msg:?}, got: {err_str}"
        );
    }

    #[test]
    fn validate_rejects_zero_max_ingress_proofs_per_tx() {
        let cfg = config_with_consensus(|consensus| {
            consensus.hardforks.frontier.max_ingress_proofs_per_tx = 0;
        });

        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains("max_ingress_proofs_per_tx must be > 0"),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn validate_rejects_zero_max_ingress_proofs_per_signer_per_tx() {
        let cfg = config_with_consensus(|consensus| {
            consensus
                .hardforks
                .frontier
                .max_ingress_proofs_per_signer_per_tx = 0;
        });

        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains("max_ingress_proofs_per_signer_per_tx must be > 0"),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn validate_rejects_per_signer_ingress_proof_cap_above_group_cap() {
        let cfg = config_with_consensus(|consensus| {
            consensus.hardforks.frontier.max_ingress_proofs_per_tx = 7;
            consensus
                .hardforks
                .frontier
                .max_ingress_proofs_per_signer_per_tx = 8;
        });

        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains(
                "max_ingress_proofs_per_signer_per_tx (8) must be <= max_ingress_proofs_per_tx (7)"
            ),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn validate_rejects_per_signer_ingress_proof_cap_above_store_limit() {
        let cfg = config_with_consensus(|consensus| {
            consensus
                .hardforks
                .frontier
                .max_ingress_proofs_per_signer_per_tx = 9;
        });

        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains(
                "max_ingress_proofs_per_signer_per_tx (9) must be <= \
                 MAX_STORED_INGRESS_PROOFS_PER_SIGNER (8)"
            ),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn validate_accepts_per_signer_ingress_proof_cap_at_store_limit() {
        let cfg = config_with_consensus(|consensus| {
            consensus
                .hardforks
                .frontier
                .max_ingress_proofs_per_signer_per_tx = 8;
        });

        cfg.validate().unwrap();
    }

    #[test]
    fn validate_rejects_required_ingress_proofs_above_group_cap() {
        let cfg = config_with_consensus(|consensus| {
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 10;
            consensus.hardforks.frontier.max_ingress_proofs_per_tx = 9;
            consensus
                .hardforks
                .frontier
                .max_ingress_proofs_per_signer_per_tx = 8;
        });

        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains(
                "number_of_ingress_proofs_total (10) must be <= max_ingress_proofs_per_tx (9)"
            ),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn validate_rejects_ingress_proof_block_cap_below_tx_cap() {
        let cfg = config_with_consensus(|consensus| {
            consensus.hardforks.frontier.max_ingress_proofs_per_tx = 81;
            consensus.hardforks.frontier.max_ingress_proofs_per_block = 80;
        });

        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains(
                "max_ingress_proofs_per_block (80) must be >= max_ingress_proofs_per_tx (81)"
            ),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn validate_accepts_ingress_proof_block_cap_equal_to_tx_cap() {
        let cfg = config_with_consensus(|consensus| {
            consensus.hardforks.frontier.max_ingress_proofs_per_tx = 80;
            consensus.hardforks.frontier.max_ingress_proofs_per_block = 80;
        });

        cfg.validate().unwrap();
    }

    /// The smallest ingress proof anchor window the bound accepts, one block
    /// past twice the migration depth. The 1/3 pair is the one chain tests use.
    #[rstest]
    #[case::presets_migration_depth(6, 13)]
    #[case::chain_tests_migration_depth(1, 3)]
    fn validate_accepts_ingress_proof_anchor_expiry_just_past_twice_migration_depth(
        #[case] block_migration_depth: u32,
        #[case] ingress_proof_anchor_expiry_depth: u16,
    ) {
        config_with_consensus(|c| {
            c.block_migration_depth = block_migration_depth;
            c.mempool.ingress_proof_anchor_expiry_depth = ingress_proof_anchor_expiry_depth;
        })
        .validate()
        .expect("an anchor window of 2 * block_migration_depth + 1 is valid");
    }

    /// Runtime panic / freeze configs that used to pass validate() — message substring match.
    #[rstest]
    #[case::zero_num_partitions_per_slot(
        |c: &mut ConsensusConfig| {
            c.num_partitions_per_slot = crate::storage_pricing::ReplicaCount::new(0);
        },
        "num_partitions_per_slot"
    )]
    #[case::zero_frontier_ingress_proofs_total(
        |c: &mut ConsensusConfig| {
            c.hardforks.frontier.number_of_ingress_proofs_total = 0;
        },
        "number_of_ingress_proofs_total must be > 0"
    )]
    #[case::frontier_assignee_proofs_exceed_total(
        |c: &mut ConsensusConfig| {
            c.num_partitions_per_slot = crate::storage_pricing::ReplicaCount::new(3);
            c.hardforks.frontier.number_of_ingress_proofs_total = 2;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 3;
        },
        "must be <= number_of_ingress_proofs_total"
    )]
    #[case::frontier_assignee_proofs_exceed_slot_replicas(
        |c: &mut ConsensusConfig| {
            c.num_partitions_per_slot = crate::storage_pricing::ReplicaCount::new(2);
            c.hardforks.frontier.number_of_ingress_proofs_total = 3;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 3;
        },
        "must be <= num_partitions_per_slot"
    )]
    #[case::zero_vdf_checkpoints(
        |c: &mut ConsensusConfig| {
            c.vdf.num_checkpoints_in_vdf_step = 0;
        },
        "num_checkpoints_in_vdf_step"
    )]
    #[case::zero_block_time(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.block_time = 0;
        },
        "difficulty_adjustment.block_time"
    )]
    #[case::zero_adjustment_interval(
        |c: &mut ConsensusConfig| {
            // Base validation isolation: Fission has a combined interval check.
            c.hardforks.fission = None;
            c.difficulty_adjustment.difficulty_adjustment_interval = 0;
        },
        "difficulty_adjustment_interval"
    )]
    #[case::max_factor_below_one(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.max_difficulty_adjustment_factor = dec!(0.005);
        },
        "max_difficulty_adjustment_factor"
    )]
    #[case::max_factor_exactly_one(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.max_difficulty_adjustment_factor = dec!(1);
        },
        "must be > 1"
    )]
    #[case::max_factor_times_100_overflows_decimal(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.max_difficulty_adjustment_factor = Decimal::MAX;
        },
        "max_difficulty_adjustment_factor"
    )]
    #[case::negative_min_factor(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.min_difficulty_adjustment_factor = dec!(-1);
        },
        "min_difficulty_adjustment_factor"
    )]
    #[case::min_factor_times_100_overflows_decimal(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.min_difficulty_adjustment_factor = Decimal::MAX;
        },
        "min_difficulty_adjustment_factor"
    )]
    #[case::min_threshold_exceeds_u32(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.min_difficulty_adjustment_factor = dec!(100_000_000);
        },
        "must fit in u32"
    )]
    #[case::sha_difficulty_below_checkpoint_count(
        |c: &mut ConsensusConfig| {
            c.vdf.sha_1s_difficulty = c.vdf.num_checkpoints_in_vdf_step as u64 - 1;
        },
        "sha_1s_difficulty"
    )]
    #[case::epoch_longer_than_a_year(
        |c: &mut ConsensusConfig| {
            c.difficulty_adjustment.block_time = 1;
            c.epoch.num_blocks_in_epoch = ConsensusConfig::SECONDS_PER_YEAR + 1;
        },
        "one year"
    )]
    #[case::epoch_seconds_overflow(
        |c: &mut ConsensusConfig| {
            // A reset window at the cap keeps the reset-frequency guard from
            // tripping first: 2 x migration_depth (2 x 6 = 12 in the testing
            // preset) x block_time <= u64::MAX. This needs a 64-bit host:
            // `usize::MAX` is only 32 bits wide on a 32-bit host. Meanwhile
            // block_time x num_blocks_in_epoch (100 in the testing preset)
            // overflows.
            c.vdf.reset_frequency = usize::MAX;
            c.difficulty_adjustment.block_time = u64::MAX / 16;
        },
        "block_time (1152921504606846975) * num_blocks_in_epoch (100) overflows u64"
    )]
    #[case::perm_storage_years_overflow_epochs(
        |c: &mut ConsensusConfig| {
            c.safe_minimum_number_of_years = u64::MAX;
        },
        "safe_minimum_number_of_years"
    )]
    #[case::zero_max_data_tx_chunks(
        |c: &mut ConsensusConfig| {
            c.mempool.max_data_tx_chunks = 0;
        },
        "max_data_tx_chunks"
    )]
    #[case::zero_block_migration_depth(
        |c: &mut ConsensusConfig| {
            c.block_migration_depth = 0;
        },
        "block_migration_depth must be > 0"
    )]
    #[case::zero_price_adjustment_interval(
        |c: &mut ConsensusConfig| {
            c.ema.price_adjustment_interval = 0;
        },
        "ema.price_adjustment_interval"
    )]
    #[case::zero_reset_frequency(
        |c: &mut ConsensusConfig| {
            c.vdf.reset_frequency = 0;
        },
        "vdf.reset_frequency must be > 0"
    )]
    #[case::partition_chunks_exceed_i32(
        |c: &mut ConsensusConfig| {
            // The value stays a multiple of the recall range. The i32::MAX check runs
            // before the VDF step-capacity check, so that check is not reached.
            c.num_chunks_in_partition =
                (u64::from(i32::MAX as u32) / c.num_chunks_in_recall_range + 1) * c.num_chunks_in_recall_range;
        },
        "i32::MAX"
    )]
    fn validate_rejects_runtime_panic_configs(
        #[case] mutate: fn(&mut ConsensusConfig),
        #[case] expected_msg: &str,
    ) {
        let cfg = config_with_consensus(mutate);
        let err = cfg.validate().unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains(expected_msg),
            "expected error containing {expected_msg:?}, got: {err_str}"
        );
    }

    #[test]
    fn validate_num_chunks_in_partition_i32_max_boundary() {
        let max_chunks = u64::from(i32::MAX as u32);
        let ok_cfg = config_with_consensus(|c| {
            c.hardforks.fission = None;
            c.num_chunks_in_partition = max_chunks;
            c.num_chunks_in_recall_range = max_chunks;
        });
        ok_cfg
            .validate()
            .expect("num_chunks_in_partition == i32::MAX must be accepted");

        let err_cfg = config_with_consensus(|c| {
            c.hardforks.fission = None;
            c.num_chunks_in_partition = max_chunks + 1;
            c.num_chunks_in_recall_range = max_chunks + 1;
        });
        let err = err_cfg
            .validate()
            .expect_err("num_chunks_in_partition == i32::MAX + 1 must be rejected");
        assert!(
            err.to_string().contains("i32::MAX"),
            "expected i32::MAX in error, got: {err}"
        );
    }

    /// Every shipped consensus preset and config template must pass the
    /// zero/range checks, so a stricter rule cannot brick a real network.
    /// Presets run in production mode so the real-network-only checks execute;
    /// templates validate as whole node configs (their own run mode, which
    /// defaults to production).
    #[test]
    fn validate_accepts_shipped_consensus_presets_and_templates() {
        let templates_dir = super::tests::templates_dir();
        let mut node_configs = Vec::new();
        for (label, consensus) in [
            ("mainnet preset", ConsensusConfig::mainnet()),
            ("testnet preset", ConsensusConfig::testnet()),
            ("testing preset", ConsensusConfig::testing()),
        ] {
            let mut node_config = NodeConfig::testing().with_run_mode(RunMode::Production);
            *node_config.consensus.get_mut() = consensus;
            node_configs.push((label, node_config));
        }
        let mainnet_peers = {
            let toml = std::fs::read_to_string(templates_dir.join("mainnet_config.toml")).unwrap();
            toml::from_str::<NodeConfig>(&toml).unwrap().trusted_peers
        };
        for name in ["mainnet_config.toml", "testnet_config.toml"] {
            let toml = std::fs::read_to_string(templates_dir.join(name)).unwrap();
            let mut node_config: NodeConfig = toml::from_str(&toml).unwrap();
            // The testnet template ships an empty peer list for the operator to
            // fill in; any peer satisfies that operator-supplied requirement.
            if node_config.trusted_peers.is_empty() {
                node_config.trusted_peers = mainnet_peers.clone();
            }
            assert!(
                !node_config.run_mode.is_test(),
                "{name} must not run in test mode"
            );
            node_configs.push((name, node_config));
        }
        for (label, node_config) in node_configs {
            let cfg = Config::new_with_random_peer_id(node_config);
            if let Err(err) = cfg.validate() {
                panic!("{label} must validate: {err}");
            }
        }
    }

    #[test]
    fn validate_accepts_epoch_of_exactly_one_year() {
        let cfg = config_with_consensus(|c| {
            c.difficulty_adjustment.block_time = 1;
            c.epoch.num_blocks_in_epoch = ConsensusConfig::SECONDS_PER_YEAR;
        });
        cfg.validate()
            .expect("an epoch of exactly one year must pass (epochs_per_year == 1)");
    }

    #[test]
    fn validate_rejects_reset_frequency_below_reorg_recompute_heuristic() {
        // One step below the 2x confirmation-lag reorg-recompute heuristic, computed from
        // the config so the test stays correct if the testing defaults change.
        let cfg = config_with_consensus(|c| {
            let floor = 2 * c.block_migration_depth as u64 * c.difficulty_adjustment.block_time;
            c.vdf.reset_frequency = floor.saturating_sub(1) as usize;
        });
        let err = cfg.validate().unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("reset_frequency"),
            "expected error about reset_frequency, got: {err_str}"
        );
    }

    #[test]
    fn validate_rejects_miner_mode_without_genesis_hash() {
        let cfg = config_with_node(|nc| {
            nc.node_mode = NodeMode::Miner;
            nc.consensus.get_mut().expected_genesis_hash = None;
        });
        let err = cfg.validate().unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("expected_genesis_hash"),
            "expected error about genesis hash, got: {err_str}"
        );
    }

    #[test]
    fn validate_accepts_genesis_mode_without_genesis_hash() {
        let cfg = config_with_node(|nc| {
            nc.node_mode = NodeMode::Genesis;
            nc.consensus.get_mut().expected_genesis_hash = None;
        });
        cfg.validate()
            .expect("genesis mode should not require expected_genesis_hash");
    }

    #[test]
    fn validate_rejects_insufficient_vdf_fork_steps() {
        let cfg = config_with_consensus(|c| {
            // Base validation isolation: Fission also checks VDF capacity.
            c.hardforks.fission = None;
            c.vdf.max_allowed_vdf_fork_steps = 0;
        });
        let err = cfg.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("max_allowed_vdf_fork_steps"),
            "expected error about vdf fork steps, got: {msg}"
        );
    }

    /// Assignee proofs are accepted once they fit the total and the slot's
    /// replica count. Slot-based copy validation does not depend on proof order,
    /// so a non-zero value is safe to configure.
    #[test]
    fn validate_accepts_assignee_proofs_within_limits() {
        let cfg = config_with_consensus(|c| {
            c.num_partitions_per_slot = crate::storage_pricing::ReplicaCount::new(2);
            c.hardforks.frontier.number_of_ingress_proofs_total = 3;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 2;
        });
        cfg.validate()
            .expect("2 assignee proofs of 3 total with 2 replicas must validate");
    }

    #[rstest]
    #[case::zero_percent(0.0, "too low")]
    #[case::negative_percent(-1.0, "too low")]
    #[case::hundred_percent(100.0, "too high")]
    #[case::over_hundred_percent(200.0, "too high")]
    fn validate_rejects_bad_prune_capacity_percent(
        #[case] percent: f64,
        #[case] expected_msg: &str,
    ) {
        let cfg = config_with_node(|nc| {
            nc.cache.prune_at_capacity_percent = percent;
        });
        let err = cfg.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(expected_msg),
            "expected error containing {expected_msg:?}, got: {msg}"
        );
    }

    #[test]
    fn validate_rejects_ingress_proof_reward_pool_above_term_fee() {
        let cfg = config_with_consensus(|c| {
            c.hardforks.delta = Some(crate::hardfork_config::Delta {
                activation_timestamp: crate::UnixTimestamp::from_secs(1500),
                initial_slots_per_new_ledger:
                    crate::hardfork_config::Delta::default_initial_slots_per_new_ledger(),
                capacity_chunk_reward_percent:
                    crate::hardfork_config::Delta::default_capacity_chunk_reward_percent(),
                ingress_proof_reward_pool_percent: crate::storage_pricing::Amount::percentage(
                    rust_decimal_macros::dec!(1.01),
                )
                .unwrap(),
                token_price_safe_range:
                    crate::hardfork_config::Delta::default_token_price_safe_range(),
                ema_price_adjustment_interval:
                    crate::hardfork_config::Delta::default_ema_price_adjustment_interval(),
            });
        });
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("ingress_proof_reward_pool_percent must be <= 1.0"),
            "unexpected validation error: {err}"
        );
    }

    #[rstest::rstest]
    #[case::safe_range_above_full_price(
        |delta: &mut crate::hardfork_config::Delta| {
            delta.token_price_safe_range =
                crate::storage_pricing::Amount::percentage(rust_decimal_macros::dec!(1.01)).unwrap();
        },
        "hardforks.delta.token_price_safe_range must be <= 1.0"
    )]
    #[case::zero_ema_interval(
        |delta: &mut crate::hardfork_config::Delta| {
            delta.ema_price_adjustment_interval = 0;
        },
        "hardforks.delta.ema_price_adjustment_interval must be > 0"
    )]
    fn validate_rejects_bad_delta_oracle_params(
        #[case] mutate: fn(&mut crate::hardfork_config::Delta),
        #[case] expected_error: &str,
    ) {
        use crate::hardfork_config::Delta;
        let cfg = config_with_consensus(|c| {
            let mut delta = Delta {
                activation_timestamp: crate::UnixTimestamp::from_secs(1500),
                initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
                capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
                ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(
                ),
                token_price_safe_range: Delta::default_token_price_safe_range(),
                ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
            };
            mutate(&mut delta);
            c.hardforks.delta = Some(delta);
        });
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains(expected_error),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn validate_rejects_capacity_chunk_reward_above_full_reward() {
        let cfg = config_with_consensus(|c| {
            c.hardforks.delta = Some(crate::hardfork_config::Delta {
                activation_timestamp: crate::UnixTimestamp::from_secs(1500),
                initial_slots_per_new_ledger:
                    crate::hardfork_config::Delta::default_initial_slots_per_new_ledger(),
                capacity_chunk_reward_percent: crate::storage_pricing::Amount::percentage(
                    rust_decimal_macros::dec!(1.01),
                )
                .unwrap(),
                ingress_proof_reward_pool_percent:
                    crate::hardfork_config::Delta::default_ingress_proof_reward_pool_percent(),
                token_price_safe_range:
                    crate::hardfork_config::Delta::default_token_price_safe_range(),
                ema_price_adjustment_interval:
                    crate::hardfork_config::Delta::default_ema_price_adjustment_interval(),
            });
        });
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("capacity_chunk_reward_percent must be <= 1.0"),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn validate_rejects_misaligned_partition_chunks() {
        let cfg = config_with_consensus(|c| {
            c.num_chunks_in_partition = 11;
            c.num_chunks_in_recall_range = 2;
            c.vdf.max_allowed_vdf_fork_steps = 60_000;
        });
        let err = cfg.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("num_chunks_in_partition must be a multiple"),
            "expected alignment error, got: {msg}"
        );
    }

    #[rstest]
    #[case::max_valid_chunks(
        |nc: &mut NodeConfig| { nc.mempool.max_valid_chunks = 0; },
        "max_valid_chunks"
    )]
    #[case::max_preheader_chunks_per_item(
        |nc: &mut NodeConfig| { nc.mempool.max_preheader_chunks_per_item = 0; },
        "max_preheader_chunks_per_item"
    )]
    #[case::max_concurrent_chunk_ingress_tasks(
        |nc: &mut NodeConfig| { nc.mempool.max_concurrent_chunk_ingress_tasks = 0; },
        "max_concurrent_chunk_ingress_tasks"
    )]
    #[case::max_pending_chunk_items(
        |nc: &mut NodeConfig| { nc.mempool.max_pending_chunk_items = 0; },
        "max_pending_chunk_items"
    )]
    #[case::max_http_chunk_admission(
        |nc: &mut NodeConfig| { nc.mempool.max_http_chunk_admission = 0; },
        "max_http_chunk_admission"
    )]
    #[case::max_http_chunk_waiters(
        |nc: &mut NodeConfig| { nc.mempool.max_http_chunk_waiters = 0; },
        "max_http_chunk_waiters"
    )]
    #[case::http_chunk_admission_timeout_millis(
        |nc: &mut NodeConfig| { nc.mempool.http_chunk_admission_timeout_millis = 0; },
        "http_chunk_admission_timeout_millis"
    )]
    #[case::max_valid_items(
        |nc: &mut NodeConfig| { nc.mempool.max_valid_items = 0; },
        "max_valid_items"
    )]
    #[case::max_invalid_items(
        |nc: &mut NodeConfig| { nc.mempool.max_invalid_items = 0; },
        "max_invalid_items"
    )]
    #[case::max_pending_pledge_items(
        |nc: &mut NodeConfig| { nc.mempool.max_pending_pledge_items = 0; },
        "max_pending_pledge_items"
    )]
    fn validate_rejects_zero_mempool_capacities(
        #[case] mutate: fn(&mut NodeConfig),
        #[case] expected_msg: &str,
    ) {
        let cfg = config_with_node(mutate);
        let err = cfg.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(expected_msg),
            "expected error containing {expected_msg:?}, got: {msg}"
        );
    }

    /// `max_control_plane_concurrent_tasks` is carved out of
    /// `max_concurrent_chunk_ingress_tasks`, so it must be strictly less to
    /// leave at least one permit for chunk handlers. Validate fails fast
    /// rather than letting `spawn_service()` silently clamp.
    #[rstest]
    #[case::equal(30, 30)]
    #[case::greater(40, 30)]
    fn validate_rejects_control_plane_not_less_than_total(
        #[case] control_plane: usize,
        #[case] total: usize,
    ) {
        let cfg = config_with_node(|nc| {
            nc.mempool.max_concurrent_chunk_ingress_tasks = total;
            nc.mempool.max_control_plane_concurrent_tasks = control_plane;
        });
        let err = cfg.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("max_control_plane_concurrent_tasks")
                && msg.contains("max_concurrent_chunk_ingress_tasks"),
            "expected error referencing both fields, got: {msg}"
        );
    }

    /// Backward-compat contract for `max_control_plane_concurrent_tasks`:
    /// existing operator configs that predate this field must continue to
    /// parse and validate. The field's serde default (0 = legacy single-lane
    /// mode, no carve-out) is supplied by `MempoolNodeConfig`'s struct-level
    /// `#[serde(default)]`. The default is intentionally `0` so it satisfies
    /// `< max_concurrent_chunk_ingress_tasks` for any positive override —
    /// including the degenerate `max_concurrent_chunk_ingress_tasks = 1` case
    /// where no carve-out is possible.
    ///
    /// If anyone removes the struct-level `#[serde(default)]` or changes the
    /// `Default` impl to a value that conflicts with the strict-less-than
    /// invariant, this test fails — surfacing the regression at unit-test
    /// time rather than at operator-upgrade time.
    #[test]
    fn old_mempool_toml_missing_control_plane_field_still_parses_and_validates() {
        // Mempool section as it would appear in an operator config that was
        // written before `max_control_plane_concurrent_tasks` and
        // `max_concurrent_chunk_ingress_tasks` existed. Includes the other
        // mempool fields the operator may have tuned, to make sure the
        // missing-field path doesn't depend on absent neighbours.
        let toml_data = r#"
        node_mode = "Genesis"
        sync_mode = "Full"
        base_directory = "~/.tmp/.irys"
        consensus = "Testing"
        mining_key = "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0"
        reward_address = "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32"
        trusted_peers = []

        [storage]
        num_writes_before_sync = 1

        [data_sync]
        max_pending_chunk_requests = 1000
        max_storage_throughput_bps = 209715200
        bandwidth_adjustment_interval = "5s"
        chunk_request_timeout = "10s"

        [gossip]
        bind_ip = "127.0.0.1"
        bind_port = 0
        public_ip = "127.0.0.1"
        public_port = 0

        [packing.local]
        cpu_packing_concurrency = 4
        gpu_packing_batch_size = 1024

        [cache]
        cache_clean_lag = 2

        [http]
        bind_ip = "127.0.0.1"
        bind_port = 0
        public_ip = "127.0.0.1"
        public_port = 0

        [reth.network]
        use_random_ports = true
        bind_ip = "0.0.0.0"
        bind_port = 0
        public_ip = "0.0.0.0"
        public_port = 0

        [vdf]
        parallel_verification_thread_limit = 8

        [mempool]
        max_pending_pledge_items = 100
        max_pledges_per_item = 100
        max_pending_chunk_items = 30
        max_chunks_per_item = 500
        max_preheader_chunks_per_item = 64
        max_preheader_data_path_bytes = 65536
        max_invalid_items = 10000
        max_valid_items = 10000
        max_valid_chunks = 10000
        max_valid_submit_txs = 3000
        max_valid_commitment_addresses = 300
        max_commitments_per_address = 20
        "#;

        let nc = toml::from_str::<NodeConfig>(toml_data)
            .expect("Old mempool TOML missing the new field must still parse");

        assert_eq!(
            nc.mempool.max_control_plane_concurrent_tasks, 0,
            "missing field must take the documented default (0 = legacy single-lane mode)"
        );
        assert_eq!(nc.mempool.max_concurrent_mempool_tasks, 64);
        assert_eq!(
            nc.mempool.max_concurrent_chunk_ingress_tasks, 128,
            "missing field must take the documented default (128)"
        );
        assert_eq!(nc.mempool.max_http_chunk_admission, 512);
        assert_eq!(nc.mempool.max_http_chunk_waiters, 512);
        assert_eq!(nc.mempool.http_chunk_admission_timeout_millis, 5000);
        assert!(!nc.mempool.http_ingest_waits_for_module_write);
        assert_eq!(nc.mempool.max_pending_ingress_proofs, 4096);
        assert_eq!(nc.mempool.max_pending_ingress_proofs_per_signer, 8);
        assert_eq!(
            nc.mempool
                .max_pending_ingress_proofs_per_submit_assigned_signer,
            64
        );

        Config::new_with_random_peer_id(nc)
            .validate()
            .expect("Old mempool TOML missing the new field must pass validation");
    }

    /// Low-concurrency upgrade-path regression: an operator config that
    /// pre-dates `max_control_plane_concurrent_tasks` and tunes
    /// `max_concurrent_chunk_ingress_tasks` to a small value (1-4 on a
    /// constrained host) must still validate after upgrade. With the
    /// fallback default of 0 (legacy single-lane mode), `0 < N` passes
    /// for every positive `N`, including the previously-broken
    /// `max_concurrent_chunk_ingress_tasks = 1` case.
    #[rstest]
    #[case::ingress_one(1)]
    #[case::ingress_two(2)]
    #[case::ingress_three(3)]
    #[case::ingress_four(4)]
    fn old_mempool_toml_with_low_concurrency_chunk_ingress_validates(
        #[case] chunk_ingress_tasks: usize,
    ) {
        let toml_data = format!(
            r#"
            node_mode = "Genesis"
            sync_mode = "Full"
            base_directory = "~/.tmp/.irys"
            consensus = "Testing"
            mining_key = "db793353b633df950842415065f769699541160845d73db902eadee6bc5042d0"
            reward_address = "0x64f1a2829e0e698c18e7792d6e74f67d89aa0a32"
            trusted_peers = []

            [storage]
            num_writes_before_sync = 1

            [data_sync]
            max_pending_chunk_requests = 1000
            max_storage_throughput_bps = 209715200
            bandwidth_adjustment_interval = "5s"
            chunk_request_timeout = "10s"

            [gossip]
            bind_ip = "127.0.0.1"
            bind_port = 0
            public_ip = "127.0.0.1"
            public_port = 0

            [packing.local]
            cpu_packing_concurrency = 4
            gpu_packing_batch_size = 1024

            [cache]
            cache_clean_lag = 2

            [http]
            bind_ip = "127.0.0.1"
            bind_port = 0
            public_ip = "127.0.0.1"
            public_port = 0

            [reth.network]
            use_random_ports = true
            bind_ip = "0.0.0.0"
            bind_port = 0
            public_ip = "0.0.0.0"
            public_port = 0

            [vdf]
            parallel_verification_thread_limit = 8

            [mempool]
            max_concurrent_chunk_ingress_tasks = {chunk_ingress_tasks}
            "#,
        );

        let nc = toml::from_str::<NodeConfig>(&toml_data)
            .expect("Old TOML with low chunk-ingress concurrency must parse");

        assert_eq!(
            nc.mempool.max_control_plane_concurrent_tasks, 0,
            "missing field must take the documented default (0 = legacy single-lane mode)"
        );
        assert_eq!(
            nc.mempool.max_concurrent_chunk_ingress_tasks, chunk_ingress_tasks,
            "operator-tuned chunk-ingress value must be preserved"
        );

        Config::new_with_random_peer_id(nc).validate().expect(
            "Low-concurrency operator config missing control-plane field must pass validation",
        );
    }

    /// Miner-mode nodes that disable the periodic sync check (or set its
    /// interval to 0) have no recovery path from the chain_sync zero-peer
    /// fast-exit — `initialize_sync_mode` returns `Ok(false)` and the
    /// service idles. Validation must reject this combination so a misconfigured
    /// node doesn't silently sit cold.
    #[rstest]
    #[case::disabled(false, 30)]
    #[case::zero_interval(true, 0)]
    fn validate_rejects_miner_mode_without_periodic_sync(
        #[case] enable_periodic: bool,
        #[case] interval_secs: u64,
    ) {
        let cfg = joining_config(NodeMode::Miner, |nc| {
            nc.sync.enable_periodic_sync_check = enable_periodic;
            nc.sync.periodic_sync_check_interval_secs = interval_secs;
        });
        let err = cfg
            .validate()
            .expect_err("miner-mode without periodic sync must fail validation");
        let msg = err.to_string();
        assert!(
            msg.contains("Miner and Observer nodes") && msg.contains("periodic"),
            "expected error referencing Miner-node/periodic-sync requirement; got: {msg}"
        );
    }

    /// Genesis-mode nodes do not need the periodic sync check (they sync
    /// from local state and the genesis-discovery window). Validation must
    /// permit `enable_periodic_sync_check = false` for genesis.
    #[test]
    fn validate_allows_genesis_mode_without_periodic_sync() {
        let cfg = config_with_node(|nc| {
            nc.node_mode = NodeMode::Genesis;
            nc.sync.enable_periodic_sync_check = false;
        });
        cfg.validate()
            .expect("genesis-mode may disable the periodic sync check");
    }

    #[test]
    fn validate_accepts_observer_mode() {
        joining_config(NodeMode::Observer, |_| {})
            .validate()
            .expect("observer config meeting the joining rules should validate");
    }

    /// A joining node bootstraps genesis from the first trusted peer, so an empty
    /// list cannot work. Before this rule it panicked deep in startup instead.
    #[rstest]
    #[case::miner(NodeMode::Miner)]
    #[case::observer(NodeMode::Observer)]
    fn validate_rejects_joining_mode_without_trusted_peers(#[case] mode: NodeMode) {
        let err = joining_config(mode, |nc| nc.trusted_peers.clear())
            .validate()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("trusted_peers"),
            "expected the trusted_peers rule to fire, got: {err}"
        );
    }

    /// Genesis starts the network, so it has nothing to join through and needs no
    /// trusted peers. `NodeConfig::testing()` ships an empty list, which is why
    /// every other test in this module can leave it alone.
    #[test]
    fn validate_allows_genesis_mode_without_trusted_peers() {
        let cfg = config_with_node(|nc| {
            nc.node_mode = NodeMode::Genesis;
            nc.trusted_peers.clear();
        });
        cfg.validate().expect("genesis needs no trusted peers");
    }

    #[test]
    fn validate_rejects_observer_mode_without_genesis_hash() {
        let cfg = config_with_node(|nc| {
            nc.node_mode = NodeMode::Observer;
            nc.consensus.get_mut().expected_genesis_hash = None;
        });
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("expected_genesis_hash"),
            "expected the genesis-hash rule to fire, got: {err}"
        );
    }

    #[rstest]
    #[case::disabled(false, 30)]
    #[case::zero_interval(true, 0)]
    fn validate_rejects_observer_mode_without_periodic_sync(
        #[case] enable_periodic: bool,
        #[case] interval_secs: u64,
    ) {
        let cfg = joining_config(NodeMode::Observer, |nc| {
            nc.sync.enable_periodic_sync_check = enable_periodic;
            nc.sync.periodic_sync_check_interval_secs = interval_secs;
        });
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("periodic_sync_check"),
            "expected the periodic-sync rule to fire, got: {err}"
        );
    }

    /// Mining seeds are broadcast only from the VDF free-run path, so a mining
    /// node with the free-run off would never mine. Reject rather than let it
    /// idle and look healthy.
    #[rstest]
    #[case::genesis(NodeMode::Genesis)]
    #[case::miner(NodeMode::Miner)]
    fn validate_rejects_free_run_disabled_for_a_mining_mode(#[case] mode: NodeMode) {
        // Genesis is not a joining mode, so build it through the plain helper.
        let cfg = if mode.joins_existing_network() {
            joining_config(mode, |nc| nc.vdf.free_run = VdfFreeRun::Disabled)
        } else {
            config_with_node(|nc| {
                nc.node_mode = mode;
                nc.vdf.free_run = VdfFreeRun::Disabled;
            })
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("free_run"),
            "expected the free_run rule to fire, got: {err}"
        );
    }

    /// The whole point of the setting: a non-mining node may turn the free-run
    /// off, and may also force it on.
    #[rstest]
    #[case::disabled(VdfFreeRun::Disabled)]
    #[case::enabled(VdfFreeRun::Enabled)]
    #[case::auto(VdfFreeRun::Auto)]
    fn validate_accepts_any_free_run_for_an_observer(#[case] free_run: VdfFreeRun) {
        joining_config(NodeMode::Observer, |nc| nc.vdf.free_run = free_run)
            .validate()
            .expect("an observer may choose any free-run setting");
    }

    /// `Enabled` is only an override of the benchmark, never of the mining
    /// requirement, so it stays legal everywhere.
    #[test]
    fn validate_accepts_free_run_enabled_for_a_miner() {
        joining_config(NodeMode::Miner, |nc| {
            nc.vdf.free_run = VdfFreeRun::Enabled;
        })
        .validate()
        .expect("a miner may force the free-run on");
    }

    #[test]
    fn validate_rejects_observer_with_stake_pledge_drives() {
        let cfg = joining_config(NodeMode::Observer, |nc| {
            nc.stake_pledge_drives = true;
        });
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("stake_pledge_drives"),
            "expected the stake_pledge_drives rule to fire, got: {err}"
        );
    }

    /// The rollback switch for HTTP chunk ingest defaults to the
    /// non-waiting path, parses from an operator `[mempool]` section, and
    /// reaches the runtime `MempoolConfig` the chunk ingress service reads.
    #[test]
    fn http_ingest_waits_for_module_write_defaults_off_and_reaches_runtime_config() {
        assert!(
            !NodeConfig::testing()
                .mempool
                .http_ingest_waits_for_module_write
        );
        assert!(!MempoolNodeConfig::default().http_ingest_waits_for_module_write);
        assert!(!MempoolConfig::testing().http_ingest_waits_for_module_write);

        let parsed: MempoolNodeConfig =
            toml::from_str("http_ingest_waits_for_module_write = true").expect("parse");
        assert!(parsed.http_ingest_waits_for_module_write);

        let mut node_config = NodeConfig::testing();
        node_config.mempool.http_ingest_waits_for_module_write = true;
        let config = Config::new_with_random_peer_id(node_config);
        assert!(config.mempool.http_ingest_waits_for_module_write);
    }

    #[rstest]
    #[case::submit(5)]
    #[case::thirty_day(30)]
    #[case::one_year(365)]
    fn term_storage_epochs_full_term_from_delta(#[case] epoch_length: u64) {
        use crate::hardfork_config::Delta;

        let activation = UnixTimestamp::from_secs(1_000);
        let before = UnixTimestamp::from_secs(999);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let blocks_in_epoch = config.consensus.epoch.num_blocks_in_epoch;
        let last_cycle_height = blocks_in_epoch * epoch_length - 1;
        for height in [
            0,
            blocks_in_epoch,
            3 * blocks_in_epoch + 1,
            last_cycle_height,
        ] {
            assert_eq!(
                config.term_storage_epochs_at(before, height, epoch_length),
                crate::ledger_expiry::calculate_submit_ledger_expiry(
                    height,
                    blocks_in_epoch,
                    epoch_length
                ),
            );
            assert_eq!(
                config.term_storage_epochs_at(activation, height, epoch_length),
                epoch_length
            );
        }
        assert_eq!(
            config.term_storage_epochs_at(before, last_cycle_height, epoch_length),
            1
        );
    }

    fn config_with_delta_at(activation: UnixTimestamp, cascade: bool) -> Config {
        use crate::hardfork_config::Delta;

        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        if !cascade {
            consensus.hardforks.cascade = None;
        }
        Config::new_with_random_peer_id(node_config)
    }

    #[rstest]
    #[case::publish(DataLedger::Publish)]
    #[case::submit(DataLedger::Submit)]
    #[case::one_year(DataLedger::OneYear)]
    #[case::thirty_day(DataLedger::ThirtyDay)]
    fn required_term_fee_uses_ledger_inputs(#[case] ledger: DataLedger) {
        let activation = UnixTimestamp::from_secs(1_000);
        let config = config_with_delta_at(activation, true);
        let consensus = &config.consensus;
        let cascade = consensus
            .hardforks
            .cascade
            .as_ref()
            .expect("testing config has Cascade");
        let epoch_length = match ledger {
            DataLedger::Publish | DataLedger::Submit => consensus.epoch.submit_ledger_epoch_length,
            DataLedger::OneYear => cascade.one_year_epoch_length,
            DataLedger::ThirtyDay => cascade.thirty_day_epoch_length,
        };
        let ema_price = Amount::token(Decimal::ONE).expect("ema price");
        let bytes_to_store = 1 << 40;
        let height = 3;

        for (timestamp, before_delta) in
            [(UnixTimestamp::from_secs(999), true), (activation, false)]
        {
            let epochs = if before_delta {
                crate::ledger_expiry::calculate_submit_ledger_expiry(
                    height,
                    consensus.epoch.num_blocks_in_epoch,
                    epoch_length,
                )
            } else {
                epoch_length
            };
            let replica_count = match ledger {
                DataLedger::Publish | DataLedger::Submit if before_delta => ReplicaCount::new(
                    u64::from(config.number_of_ingress_proofs_total_at(timestamp)),
                ),
                _ => consensus.num_partitions_per_slot,
            };
            let expected = calculate_term_fee(
                bytes_to_store,
                epochs,
                consensus,
                replica_count,
                ema_price,
                timestamp,
            )
            .expect("expected term fee");
            assert_eq!(
                config
                    .required_term_fee_at(ledger, timestamp, height, bytes_to_store, ema_price)
                    .expect("required term fee"),
                expected,
                "{ledger:?} at {timestamp:?}"
            );
        }
    }

    #[rstest]
    #[case::one_year(DataLedger::OneYear)]
    #[case::thirty_day(DataLedger::ThirtyDay)]
    fn required_term_fee_errors_without_cascade(#[case] ledger: DataLedger) {
        let config = config_with_delta_at(UnixTimestamp::from_secs(1_000), false);
        let ema_price = Amount::token(Decimal::ONE).expect("ema price");
        assert!(
            config
                .required_term_fee_at(
                    ledger,
                    UnixTimestamp::from_secs(1_000),
                    3,
                    1 << 40,
                    ema_price
                )
                .is_err()
        );
    }

    #[test]
    fn mempool_config_serde_roundtrip_and_strict_fields() {
        let cfg = MempoolConfig::testing();
        let toml_str = toml::to_string(&cfg).expect("serialize MempoolConfig");
        let decoded: MempoolConfig = toml::from_str(&toml_str).expect("deserialize MempoolConfig");
        assert_eq!(decoded, cfg);

        // Unknown fields must be rejected (`#[serde(deny_unknown_fields)]`).
        let with_unknown = format!("{toml_str}\nextra_unknown_field = 123\n");
        assert!(toml::from_str::<MempoolConfig>(&with_unknown).is_err());

        // Required fields must not silently fall back to defaults.
        assert!(toml::from_str::<MempoolConfig>("").is_err());
    }
}
