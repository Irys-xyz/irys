//! Storage codec for block headers, data transactions, commitments and cache roots.
//!
//! Runtime rows use the storage-tagged layout (selector `0x81` or `0x82`, or
//! cache flag bit 15). Public Compact stays unchanged. Legacy V4 decoding lives
//! in `legacy` solely for the `V4 -> V5` migration path.

mod cache;
mod commitment;
mod data_tx;
mod error;
mod header;
mod io;
mod ledger;
mod legacy;
mod proof;

#[cfg(test)]
mod tests;

pub(crate) use cache::{decode_cache, encode_cache};
pub(crate) use commitment::{bind_commitment, decode_commitment, encode_commitment};
pub(crate) use data_tx::{bind_data_tx, decode_data_tx, encode_data_tx};
pub(crate) use header::{bind_block, decode_block, encode_block};
pub(crate) use legacy::{
    decode_legacy_block, decode_legacy_commitment, legacy_header_has_ingress_proofs,
};
