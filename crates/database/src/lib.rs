//! This crate is a dependency for both chain and actors crates. It exposes
//! database methods for reading and writing from the database as well as some
//! database value types.
pub mod data_ledger;
pub mod database;
/// When data is unconfirmed it is stored in `db_cache` tables. Once the data
/// (which is part of transactions and blocks) is well confirmed it moves from
/// the cache to one of the `db_index` tables.
/// Data in the caches can be pending or in a block still subject to re-org so
/// it is not suitable for mining.
pub mod db_cache;
pub mod system_ledger;

pub mod db;
/// Data in the indexes is confirmed data
pub mod db_index;
pub mod db_metrics;
pub mod irys_consensus_data_db;
pub mod metadata;
pub mod migration;
pub mod provider;
pub mod recovered_mempool_state;
/// Extension traits for custom tables
pub mod reth_ext;
pub mod scoped_tx;
/// Online MDBX env copy + node-local table stripping for snapshot export
pub mod snapshot;
/// Tables & methods specific to submodule databases
pub mod submodule;
/// Local macro definition of chain specific mdbx tables
pub mod tables;
/// Tx-path rebuild from consensus tables. Mining derives a path when the index
/// does not store one.
pub mod tx_path_derive;
/// Saved `tx_root` leaves for transaction receipts.
pub mod tx_root_leaves;

mod compact_row;
mod row_value;

#[cfg(test)]
mod compact_db_acceptance;
#[cfg(test)]
mod legacy_row_fixtures;

pub use data_ledger::*;
pub use database::*;
pub use db::{DatabaseProviderCacheExt, DatabaseProviderTestExt};
pub use db_index::*;
pub use provider::{DatabaseProvider, Env, RethDatabaseProvider};
pub use recovered_mempool_state::*;
pub use scoped_tx::{
    Cache, CacheTable, Consensus, ConsensusTable, DbScope, Reth, ScopedTx, ScopedTxMut,
};
pub use system_ledger::*;

pub mod reth_db {
    pub use reth_db::*;
}
