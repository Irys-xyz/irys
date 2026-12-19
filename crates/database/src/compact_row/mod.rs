//! Storage codec for block headers, data transactions, commitments and cache roots.
//!
//! A legacy row keeps the public Compact bytes. A new row uses selector `0x81`
//! or `0x82`, or cache flag bit 15. Public Compact stays unchanged.

mod cache;
mod commitment;
mod data_tx;
mod error;
mod header;
mod io;
mod ledger;
mod proof;

#[cfg(test)]
mod tests;

pub(crate) use cache::{decode_cache, encode_cache};
pub(crate) use commitment::{
    DecodedCommitment, bind_commitment, decode_commitment, encode_commitment,
};
pub(crate) use data_tx::{DecodedDataTx, bind_data_tx, decode_data_tx, encode_data_tx};
pub(crate) use error::RowError;
pub(crate) use header::{DecodedBlock, bind_block, decode_block, encode_block};
pub(crate) use io::Layout;
pub(crate) use proof::{decode_proof_list, encode_proof_list};
