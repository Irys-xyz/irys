//! Saved `tx_root` leaves, so a receipt needs no other transaction header.
//!
//! The row is derived data. A reader must compare the rebuilt root with the
//! block header, and must rebuild from the transaction headers when the row is
//! missing or does not match.

use eyre::{OptionExt as _, ensure};
use irys_types::{BlockHash, data_tree::TxRootLeaf};
use reth_db::transaction::{DbTx, DbTxMut};

use crate::tables::IrysTxRootLeaves;

const FORMAT_VERSION_V1: u8 = 0x01;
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

/// Wire format: leading `0x01` format version byte, followed by one or more
/// ledger segments: `be32(ledger_id) ‖ be32(count)`, then `leaf_hash ‖ be64(width)`
/// per leaf. Empty segments and duplicate `ledger_id`s are rejected.
fn encode(ledgers: &[(u32, Vec<TxRootLeaf>)]) -> eyre::Result<Vec<u8>> {
    ensure!(!ledgers.is_empty(), "tx_root leaf row must not be empty");
    let mut seen = std::collections::HashSet::with_capacity(ledgers.len());
    let mut row = Vec::new();
    row.push(FORMAT_VERSION_V1);
    for (ledger_id, leaves) in ledgers {
        ensure!(
            !leaves.is_empty(),
            "tx_root leaf segment for ledger {ledger_id} must not be empty"
        );
        ensure!(
            seen.insert(*ledger_id),
            "duplicate ledger_id {ledger_id} in tx_root leaf row"
        );
        row.extend_from_slice(&ledger_id.to_be_bytes());
        row.extend_from_slice(&u32::try_from(leaves.len())?.to_be_bytes());
        for leaf in leaves {
            row.extend_from_slice(&leaf.leaf_hash);
            row.extend_from_slice(&leaf.width.to_be_bytes());
        }
    }
    Ok(row)
}

fn decode_ledger(row: &[u8], ledger_id: u32) -> eyre::Result<Option<Vec<TxRootLeaf>>> {
    let (&version, mut rest) = row.split_first().ok_or_eyre("tx_root leaf row is empty")?;
    ensure!(
        version == FORMAT_VERSION_V1,
        "unsupported tx_root leaf row format version {version:#x}"
    );
    ensure!(!rest.is_empty(), "tx_root leaf row has no ledger segments");

    let mut seen = std::collections::HashSet::new();
    let mut found = None;
    while !rest.is_empty() {
        let (header, after_header) = rest
            .split_at_checked(LEDGER_HEADER_LEN)
            .ok_or_eyre("tx_root leaf row has a short ledger header")?;
        let id = u32::from_be_bytes(header[..4].try_into()?);
        let count = usize::try_from(u32::from_be_bytes(header[4..].try_into()?))?;
        ensure!(count > 0, "tx_root leaf row has an empty ledger segment");
        ensure!(
            seen.insert(id),
            "tx_root leaf row has duplicate ledger_id {id}"
        );
        let len = count
            .checked_mul(LEAF_LEN)
            .ok_or_eyre("tx_root leaf count overflows")?;
        ensure!(after_header.len() >= len, "tx_root leaf row is truncated");
        let (leaves, tail) = after_header.split_at(len);
        if id == ledger_id {
            found = Some(
                leaves
                    .chunks_exact(LEAF_LEN)
                    .map(|leaf| {
                        Ok(TxRootLeaf {
                            leaf_hash: leaf[..HASH_LEN].try_into()?,
                            width: u64::from_be_bytes(leaf[HASH_LEN..].try_into()?),
                        })
                    })
                    .collect::<eyre::Result<Vec<_>>>()?,
            );
        }
        rest = tail;
    }
    Ok(found)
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
        assert_eq!(row[0], FORMAT_VERSION_V1);
        for (ledger_id, expected) in ledgers {
            assert_eq!(decode_ledger(&row, ledger_id).unwrap(), Some(expected));
        }
        assert_eq!(decode_ledger(&row, 7).unwrap(), None);
    }

    #[test]
    fn a_damaged_row_is_an_error_not_a_panic() {
        let row = encode(&[(0, leaves(1, 2))]).unwrap();
        for len in 0..row.len() {
            assert!(decode_ledger(&row[..len], 0).is_err(), "length {len}");
        }
        assert!(decode_ledger(&[0xff; 9], 0).is_err());

        // Unsupported format version byte is rejected.
        let mut bad_version = row.clone();
        bad_version[0] = 0x02;
        assert!(decode_ledger(&bad_version, 0).is_err());

        // Trailing garbage after a matching ledger segment is still rejected.
        let mut trailing = row;
        trailing.push(0x00);
        assert!(decode_ledger(&trailing, 0).is_err());
    }

    #[test]
    fn rejects_empty_and_duplicate_ledger_segments() {
        assert!(encode(&[]).is_err());
        assert!(encode(&[(0, vec![])]).is_err());
        assert!(encode(&[(0, leaves(1, 1)), (0, leaves(2, 1))]).is_err());

        // Manually crafted row with a matching segment followed by an empty segment.
        let mut with_empty_tail = encode(&[(0, leaves(1, 1))]).unwrap();
        with_empty_tail.extend_from_slice(&1_u32.to_be_bytes());
        with_empty_tail.extend_from_slice(&0_u32.to_be_bytes());
        assert!(decode_ledger(&with_empty_tail, 0).is_err());

        // Manually crafted row with duplicate ledger_id after a matching segment.
        let seg = encode(&[(0, leaves(1, 1))]).unwrap();
        let mut with_dup = seg.clone();
        with_dup.extend_from_slice(&seg[1..]);
        assert!(decode_ledger(&with_dup, 0).is_err());
    }
}
