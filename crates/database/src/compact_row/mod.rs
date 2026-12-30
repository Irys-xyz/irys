//! Storage codec for block headers, data transactions, commitments and cache roots.
//!
//! Legacy block headers keep the public Compact bytes. All other runtime rows
//! (and newly written block headers) use selector `0x81` or `0x82`. Public
//! Compact stays unchanged. Legacy V4 decoding for migrated tables
//! (`IrysCommitments`, `IrysBlockIndexItems`) lives in `legacy`.

mod cache;
mod commitment;
mod data_tx;
pub(crate) mod error;
mod header;
pub(crate) mod io;
mod ledger;
mod legacy;
mod proof;

#[cfg(test)]
mod tests;

pub(crate) use cache::{decode_cache, encode_cache};
pub(crate) use commitment::{bind_commitment, decode_commitment, encode_commitment};
pub(crate) use data_tx::{bind_data_tx, decode_data_tx, encode_data_tx};
#[cfg(test)]
pub(crate) use header::legacy_header_has_ingress_proofs;
pub(crate) use header::{
    DecodedBlock, bind_block, decode_block, encode_block, legacy_header_has_ingress_proofs_for_key,
};
pub(crate) use legacy::{decode_legacy_commitment, decode_legacy_ledger_index_item};
