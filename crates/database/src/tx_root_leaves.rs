//! Saved `tx_root` leaves, so a receipt needs no other transaction header.
//!
//! The row is derived data. A reader must compare the rebuilt root with the
//! block header, and must rebuild from the transaction headers when the row is
//! missing or does not match.

use eyre::{OptionExt as _, ensure};
use irys_types::{BlockHash, data_tree::TxRootLeaf};
use reth_db::transaction::{DbTx, DbTxMut};

use crate::tables::IrysTxRootLeaves;

const HASH_LEN: usize = 32;
const LEAF_LEN: usize = HASH_LEN + size_of::<u64>();
const LEDGER_HEADER_LEN: usize = size_of::<u32>() * 2;

/// Save the leaves of every ledger in one block. Ledgers with no
/// transactions can be left out.
pub fn insert_tx_root_leaves<T: DbTxMut>(
    tx: &T,
    block_hash: BlockHash,
    ledgers: &[(u32, Vec<TxRootLeaf>)],
) -> eyre::Result<()> {
    if ledgers.is_empty() {
        return Ok(());
    }
    tx.put::<IrysTxRootLeaves>(block_hash, encode(ledgers)?)?;
    Ok(())
}

/// Read the leaves of one ledger. `None` when the block or the ledger has no
/// saved leaves.
pub fn tx_root_leaves<T: DbTx>(
    tx: &T,
    block_hash: &BlockHash,
    ledger_id: u32,
) -> eyre::Result<Option<Vec<TxRootLeaf>>> {
    let Some(row) = tx.get::<IrysTxRootLeaves>(*block_hash)? else {
        return Ok(None);
    };
    decode_ledger(&row, ledger_id)
}

/// Per ledger: `be32(ledger_id) ‖ be32(count)`, then `leaf_hash ‖ be64(width)`
/// per leaf.
fn encode(ledgers: &[(u32, Vec<TxRootLeaf>)]) -> eyre::Result<Vec<u8>> {
    let mut row = Vec::new();
    for (ledger_id, leaves) in ledgers {
        row.extend_from_slice(&ledger_id.to_be_bytes());
        row.extend_from_slice(&u32::try_from(leaves.len())?.to_be_bytes());
        for leaf in leaves {
            row.extend_from_slice(&leaf.leaf_hash);
            row.extend_from_slice(&leaf.width.to_be_bytes());
        }
    }
    Ok(row)
}

fn decode_ledger(mut row: &[u8], ledger_id: u32) -> eyre::Result<Option<Vec<TxRootLeaf>>> {
    while !row.is_empty() {
        let (header, rest) = row
            .split_at_checked(LEDGER_HEADER_LEN)
            .ok_or_eyre("tx_root leaf row has a short ledger header")?;
        let id = u32::from_be_bytes(header[..4].try_into()?);
        let count = usize::try_from(u32::from_be_bytes(header[4..].try_into()?))?;
        let len = count
            .checked_mul(LEAF_LEN)
            .ok_or_eyre("tx_root leaf count overflows")?;
        ensure!(rest.len() >= len, "tx_root leaf row is truncated");
        let (leaves, rest) = rest.split_at(len);
        if id == ledger_id {
            return leaves
                .chunks_exact(LEAF_LEN)
                .map(|leaf| {
                    Ok(TxRootLeaf {
                        leaf_hash: leaf[..HASH_LEN].try_into()?,
                        width: u64::from_be_bytes(leaf[HASH_LEN..].try_into()?),
                    })
                })
                .collect::<eyre::Result<Vec<_>>>()
                .map(Some);
        }
        row = rest;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(byte: u8, count: u64) -> Vec<TxRootLeaf> {
        (1..=count)
            .map(|width| TxRootLeaf {
                leaf_hash: [byte; HASH_LEN],
                width,
            })
            .collect()
    }

    #[test]
    fn each_ledger_reads_back_its_own_leaves() {
        let ledgers = vec![(0, leaves(1, 3)), (1, leaves(2, 100)), (11, leaves(3, 1))];
        let row = encode(&ledgers).unwrap();
        for (ledger_id, expected) in ledgers {
            assert_eq!(decode_ledger(&row, ledger_id).unwrap(), Some(expected));
        }
        assert_eq!(decode_ledger(&row, 7).unwrap(), None);
        assert_eq!(decode_ledger(&[], 0).unwrap(), None);
    }

    #[test]
    fn a_damaged_row_is_an_error_not_a_panic() {
        let row = encode(&[(0, leaves(1, 2))]).unwrap();
        for len in 1..row.len() {
            assert!(decode_ledger(&row[..len], 0).is_err(), "length {len}");
        }
        assert!(decode_ledger(&[0xff; 8], 0).is_err());
    }
}
