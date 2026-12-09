use alloy_primitives::B256;
use arbitrary::Arbitrary;
use irys_database::db::IrysDupCursorExt as _;
use irys_database::db_cache::CachedChunk;
use irys_database::{
    IrysDatabaseArgs as _, impl_compression_for_compact, irys_tables, open_or_create_db,
};
use irys_types::{Base64, DbSyncMode};
use reth_codecs::Compact;
use reth_db::Database as _;
use reth_db::DatabaseError;
use reth_db::cursor::DbCursorRO as _;
use reth_db::cursor::DbDupCursorRO as _;
use reth_db::mdbx::DatabaseArguments;
use reth_db::table::{Decode, Encode};
use reth_db::transaction::DbTx as _;
use reth_db::transaction::DbTxMut as _;
use reth_db_api::table::{Compress, Decompress};
use reth_primitives_traits::ValueWithSubKey;
use serde::{Deserialize, Serialize};

impl irys_database::tables::CompactRowCheck for CachedChunk2 {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        irys_database::tables::require_min_compact_row_len(
            buf,
            KEY_BYTES + CachedChunk::bitflag_encoded_bytes(),
        )
    }
}
impl_compression_for_compact!(CachedChunk2);

#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, Arbitrary,
)]
pub struct U128SubKey(pub u128);

impl Encode for U128SubKey {
    type Encoded = [u8; std::mem::size_of::<u128>()];

    fn encode(self) -> Self::Encoded {
        self.0.to_be_bytes()
    }
}

impl Decode for U128SubKey {
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        let bytes: [u8; std::mem::size_of::<u128>()] =
            value.try_into().map_err(|_| DatabaseError::Decode)?;
        Ok(Self(u128::from_be_bytes(bytes)))
    }
}

irys_tables! {
    DupSortTables;

    table CachedChunks2 {
        type Key = B256;
        type Value = CachedChunk2;
        type SubKey = U128SubKey;
    }
}

#[derive(Clone, Debug, Eq, Default, PartialEq, Serialize, Deserialize, Arbitrary)]
pub struct CachedChunk2 {
    pub key: u128,
    pub chunk: CachedChunk,
}

impl ValueWithSubKey for CachedChunk2 {
    type SubKey = U128SubKey;
    fn get_subkey(&self) -> Self::SubKey {
        U128SubKey(self.key)
    }
}

// NOTE: Removing reth_codec and manually encode subkey and compress second part of the value.
// If we have compression over whole value (Even SubKey) that would mess up fetching of values
// as the subkey ordering is byte ordering over the entire stored value.
// So the key 1.) has to be the first element that's encoded and 2.) cannot be compressed,
// and 3.) needs to be 'big endian' encoded (or a coding that works with the sorting)

const KEY_BYTES: usize = std::mem::size_of::<u128>();

impl Compact for CachedChunk2 {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        // for now put full bytes and later compress it.
        buf.put_slice(&self.key.to_be_bytes());
        self.chunk.to_compact(buf) + KEY_BYTES
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        let key = u128::from_be_bytes(buf[..KEY_BYTES].try_into().unwrap());
        let (value, out) = CachedChunk::from_compact(&buf[KEY_BYTES..], len - KEY_BYTES);
        (Self { key, chunk: value }, out)
    }
}

/// `DupSort` works by allowing multiple unique values to be associated with a key,
/// with each duplicate value being sorted *by the encoded bytes of the value*;
/// Under BE encoding, subkey 0 would come before subkey 255.
/// This is why it's important the subkey is the first element that is encoded when serializing the value, as it defines the sort order for that encoded value.
/// Completely identical values (subkey + data) **are** deduplicated, but partially identical (same subkey + different data) are **NOT**, see chunk3.
fn main() -> eyre::Result<()> {
    let tmpdir = irys_testing_utils::utils::TempDirBuilder::new()
        .keep()
        .build();

    let db = open_or_create_db(
        tmpdir,
        DupSortTables::ALL,
        DatabaseArguments::irys_default(DbSyncMode::SafeNoSync)?,
    )?;
    let write_tx = db.tx_mut()?;
    // write two chunks to the same key
    let chunk = CachedChunk2 {
        key: u128::MIN,
        chunk: CachedChunk {
            chunk: None,
            data_path: Base64::default(),
        },
    };
    let key = B256::random();
    // complete duplicates are deduplicated, it means we don't need to check before inserting data that might already exist
    write_tx.put::<CachedChunks2>(key, chunk.clone())?;
    write_tx.put::<CachedChunks2>(key, chunk.clone())?;

    let chunk2 = CachedChunk2 {
        key: u128::MAX,
        chunk: CachedChunk {
            chunk: None,
            data_path: Base64::default(),
        },
    };
    write_tx.put::<CachedChunks2>(key, chunk2.clone())?;

    // important to note that we can have multiple unique values under the same subkey
    let chunk3 = CachedChunk2 {
        key: u128::MAX,
        chunk: CachedChunk {
            chunk: None,
            data_path: Base64::from_utf8_str("hello, world!")?,
        },
    };
    write_tx.put::<CachedChunks2>(key, chunk3.clone())?;
    write_tx.commit()?;

    // create a read cursor and walk the table, starting from a `None` subkey (so the entire subkey range)
    let mut dup_read_cursor = db.tx()?.cursor_dup_read::<CachedChunks2>()?;
    let walk = dup_read_cursor
        .walk_dup(Some(key), None)?
        .collect::<Result<Vec<_>, DatabaseError>>()?;

    // we should get all subkey'd chunks
    // note how the "smaller" subkey (repeat_byte(1)) is before the larger subkeys (repeat_byte(2))
    assert_eq!(
        walk,
        vec![(key, chunk.clone()), (key, chunk2), (key, chunk3)]
    );

    // index to a specific subkey value
    let seek_exact = dup_read_cursor.seek_by_key_subkey(key, U128SubKey(chunk.key))?;

    assert_eq!(seek_exact, Some(chunk));

    // check the number of dupsort values associated with this key
    let n = dup_read_cursor.dup_count(key)?.unwrap();
    assert_eq!(n, 3);

    // delete the key, which also deletes all the associated duplicate values
    let w_tx = db.tx_mut()?;
    w_tx.delete::<CachedChunks2>(key, None)?;

    // or delete a specific duplicate value
    // w_tx.delete::<CachedChunks2>(key, Some(chunk.clone()))?;
    //

    w_tx.commit()?;

    // new cursor - MDBX has isolation, so a new tx is required to "see" the changes
    let mut dup_read_cursor = db.tx()?.cursor_dup_read::<CachedChunks2>()?;

    let r = dup_read_cursor.seek_exact(key).unwrap();
    assert_eq!(r, None);

    let n2 = dup_read_cursor.dup_count(key)?;
    assert_eq!(n2, None);

    let walk = dup_read_cursor
        .walk_dup(Some(key), None)?
        .collect::<Result<Vec<_>, DatabaseError>>()?;

    assert_eq!(walk.len(), 0);

    // Test: Delete all entries matching a specific subkey (simulates the ingress proof dedup fix)
    let w_tx = db.tx_mut()?;

    // Re-insert test data with duplicates under same subkey
    let target_subkey = 42_u128;
    let chunk_v1 = CachedChunk2 {
        key: target_subkey,
        chunk: CachedChunk {
            chunk: None,
            data_path: Base64::from_utf8_str("version1")?,
        },
    };
    let chunk_v2 = CachedChunk2 {
        key: target_subkey,
        chunk: CachedChunk {
            chunk: None,
            data_path: Base64::from_utf8_str("version2")?,
        },
    };
    let chunk_v3 = CachedChunk2 {
        key: target_subkey,
        chunk: CachedChunk {
            chunk: None,
            data_path: Base64::from_utf8_str("version3")?,
        },
    };

    w_tx.put::<CachedChunks2>(key, chunk_v1.clone())?;
    w_tx.put::<CachedChunks2>(key, chunk_v2.clone())?;
    w_tx.put::<CachedChunks2>(key, chunk_v3.clone())?;
    w_tx.commit()?;

    // Verify we have 3 entries with the same subkey
    let read_tx = db.tx()?;
    let mut cursor = read_tx.cursor_dup_read::<CachedChunks2>()?;
    let matching: Vec<_> = cursor
        .walk_dup(Some(key), None)?
        .collect::<Result<Vec<_>, DatabaseError>>()?
        .into_iter()
        .filter(|(_, chunk)| chunk.key == target_subkey)
        .collect();
    assert_eq!(matching.len(), 3);
    drop(read_tx);

    // Delete v1 and v3, leaving v2
    let w_tx = db.tx_mut()?;
    w_tx.delete::<CachedChunks2>(key, Some(chunk_v1))?;
    w_tx.delete::<CachedChunks2>(key, Some(chunk_v3))?;
    w_tx.commit()?;

    // Verify only v2 remains
    let read_tx = db.tx()?;
    let mut cursor = read_tx.cursor_dup_read::<CachedChunks2>()?;
    let remaining: Vec<_> = cursor
        .walk_dup(Some(key), None)?
        .collect::<Result<Vec<_>, DatabaseError>>()?
        .into_iter()
        .filter(|(_, chunk)| chunk.key == target_subkey)
        .collect();
    assert_eq!(remaining.len(), 1, "Only v2 should remain");
    assert_eq!(remaining[0].1, chunk_v2);

    Ok(())
}
