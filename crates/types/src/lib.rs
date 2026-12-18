//! Contains a common set of types used across all of the `irys` crates.
//!
//! This module implements a single location where these types are managed,
//! making them easy to reference and maintain.
#[cfg(feature = "db")]
pub mod app_state;
#[cfg(feature = "db")]
pub mod arbiter_handle;
pub mod block;
pub mod block_production;
pub mod block_stream;
#[cfg(feature = "db")]
pub mod chainspec;
pub mod chunk;
pub mod chunked;
pub mod commitment_common;
pub mod commitment_v1;
pub mod commitment_v2;
pub mod config;
pub mod consensus_context;
pub mod conversions;
pub mod data_tree;
pub mod difficulty_adjustment_config;
pub mod gossip;
pub mod hardfork_config;
mod header_commitment;
#[cfg(feature = "test-utils")]
pub use header_commitment::{
    ingress_proof_group_hash_count, mining_hash_count, reset_ingress_proof_group_hash_count,
    reset_mining_hash_count,
};
pub mod ingress;
pub mod irys;
pub mod ledger_expiry;
mod merkle;
pub mod node_version;
pub mod partition;
pub mod partition_packing;
pub mod partition_resize;
pub mod peer_list;
pub mod peer_response;
pub use config::node::DEFAULT_MAX_PEER_RESPONSE_BYTES;
pub use peer_response::{ResponseBodyTooLarge, accumulate_response_bytes};
pub mod precompile;
pub mod range_specifier;
pub mod receipt;
pub mod serialization;
pub mod shutdown;
pub mod signature;
pub mod simple_rng;
pub mod storage;
pub mod storage_pricing;
pub mod system_ledger;
pub mod time;
pub mod transaction;
pub mod transaction_metadata;
pub mod tx_known_status;
pub mod tx_source;
pub mod version;
pub mod versioning;
pub mod versions;

pub mod canonical;
pub mod traced;

pub mod block_provider;
pub mod h256;
pub mod remote_packing;
pub mod rlp;

pub mod address;
mod peer_id;

pub use address::IrysAddress;

use std::sync::{Arc, atomic::AtomicU64};

pub use block::*;
pub use commitment_common::*;
pub use commitment_v1::*;
pub use commitment_v2::*;
pub use config::*;
pub use difficulty_adjustment_config::*;
pub use gossip::*;
pub use hardfork_config::MAX_STORED_INGRESS_PROOFS_PER_SIGNER;
pub use peer_id::*;
pub use serialization::*;
pub use shutdown::*;
pub use signature::*;
pub use storage::*;
pub use storage_pricing::*;
pub use system_ledger::*;
pub use time::*;
pub use transaction::*;
pub use transaction_metadata::*;
pub use tx_source::*;

pub use alloy_primitives::{/* Address, */ Signature};

#[cfg(feature = "db")]
pub use app_state::*;
#[cfg(feature = "db")]
pub use arbiter_handle::*;
#[cfg(feature = "arbitrary")]
pub use arbitrary::Arbitrary;
pub use chunk::*;
pub use conversions::{AddressParseError, parse_address, u256_from_le_bytes};
pub use data_tree::{ChunkKey, DataCommitment, DataRoot, IngressRoot, generate_signer_chunk_root};
pub use merkle::*;
pub use node_version::*;
pub use nodit::Interval;
pub use peer_list::*;
pub use receipt::*;
pub use reth_codecs::Compact;
pub use rlp::*;
pub use simple_rng::*;
pub use traced::*;
pub use tx_known_status::*;
pub use version::*;
pub use versioning::*;
pub use versions::*;

pub type AtomicVdfStepNumber = Arc<AtomicU64>;
