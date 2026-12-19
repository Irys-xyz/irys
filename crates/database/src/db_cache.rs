use crate::tables::{CompactRowCheck, require_min_compact_row_len};
use alloy_primitives::aliases::U232;
use bytes::Buf as _;
use irys_types::{
    Base64, ChunkKey, ChunkPathHash, Compact, DataCommitment, DataRoot, H256, IrysAddress,
    TxChunkOffset, UnixTimestamp, partition::PartitionHash,
};
use reth_db::DatabaseError;
use reth_db::table::{Compress, Decode, Decompress, Encode};
use serde::{Deserialize, Serialize};

// TODO: move all of these into types

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, Compact)]
/// partition hashes
/// TODO: use a custom Compact as the default for `Vec<T>` sucks (make a custom one using const generics so we can optimize for fixed-size types?)
pub struct PartitionHashes(pub Vec<PartitionHash>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, Compact)]
pub struct DataRootLRUEntry {
    /// The last block height this data_root was used
    pub last_height: u64,
}

// """constrained""" by PD: maximum addressable partitions: u200, with a u32 chunk offset
#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct GlobalChunkOffset(U232);

// 29 bytes, u232 -> 232 bits, 29 bytes
pub const GLOBAL_CHUNK_OFFSET_BYTES: usize = 29;

impl Encode for GlobalChunkOffset {
    type Encoded = [u8; GLOBAL_CHUNK_OFFSET_BYTES];

    fn encode(self) -> Self::Encoded {
        self.0.to_le_bytes()
    }
}
impl Decode for GlobalChunkOffset {
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        Ok(Self(
            U232::try_from_le_slice(value).ok_or(DatabaseError::Decode)?,
        ))
    }
}

impl Compact for GlobalChunkOffset {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        buf.put_slice(&self.0.to_le_bytes::<GLOBAL_CHUNK_OFFSET_BYTES>());
        GLOBAL_CHUNK_OFFSET_BYTES
    }

    fn from_compact(mut buf: &[u8], _len: usize) -> (Self, &[u8]) {
        let o = Self(U232::from_le_slice(&buf[..GLOBAL_CHUNK_OFFSET_BYTES]));
        buf.advance(GLOBAL_CHUNK_OFFSET_BYTES);
        (o, buf)
    }
}
impl CompactRowCheck for GlobalChunkOffset {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        require_min_compact_row_len(buf, GLOBAL_CHUNK_OFFSET_BYTES)
    }
}

#[cfg(test)]
mod global_chunk_offset_tests {
    use super::*;
    use bytes::BytesMut;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn global_chunk_offset_compact_roundtrip(bytes in proptest::array::uniform29(0_u8..)) {
            let original = GlobalChunkOffset(U232::from_le_bytes(bytes));
            let mut buf = BytesMut::with_capacity(29 + 2);
            let len = original.to_compact(&mut buf);
            buf.extend_from_slice(&[0xAA, 0xBB]);
            let (decoded, rest) = GlobalChunkOffset::from_compact(&buf[..], len);
            prop_assert_eq!(decoded, original);
            prop_assert_eq!(rest, &[0xAA, 0xBB]);
        }
    }
}

#[cfg(test)]
mod cached_chunk_tests {
    use super::*;

    /// The commitment and the chunk index come back from the row exactly:
    /// a lookup by chunk key depends on them.
    #[test]
    fn cached_chunk_row_keeps_its_commitment_and_index() {
        for chunk in [None, Some(Base64(vec![7_u8; 32]))] {
            let row = CachedChunk {
                chunk,
                data_path: Base64(vec![9_u8; 65]),
                data_commitment: DataCommitment(H256::from([3_u8; 32])),
                tx_offset: TxChunkOffset(0x0102_0304),
            };
            let encoded: Vec<u8> = row.clone().compress();
            assert_eq!(CachedChunk::decompress(&encoded).expect("decode row"), row);
        }
    }
}

#[derive(Clone, Debug, Eq, Default, PartialEq, Serialize, Deserialize, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CachedDataRoot {
    /// Total data size in bytes for this commitment.
    pub data_size: u64,

    /// Root of the data tree. The row key is the `data_commitment` of this
    /// root and `data_size`; the root is kept to build chunks for serving.
    pub data_root: DataRoot,

    /// Set of transaction IDs that currently reference this commitment.
    /// These transactions keep the cached data row alive.
    ///
    /// **Authoritative state, not a hint.**  Unlike `block_set` (below), this
    /// field is the load-bearing input to the prune loop's pending-tx guard
    /// (`cache_service::InnerCacheTask::prune_data_root_cache`): an entry
    /// with no `IrysDataTxMetadata` row is interpreted as a *currently
    /// pending* tx whose chunks must be preserved.  `tx_selector::
    /// get_publish_txs_and_proofs` similarly drives publish-candidate
    /// selection off this set and treats stale entries as a bug (see its
    /// `debug_assert!` on "stale CachedDataRoot references").
    ///
    /// Writer model:
    ///   - **`cache_data_root`** appends idempotently on every tx-ingress
    ///     path (mempool ingress, gossip ingress, on_block_confirmed).
    ///     Adds, never removes.
    ///   - **`cache_service::spawn_prune_txids_task`** is the sole removal
    ///     path, driven by two signals: mempool TTL eviction
    ///     (`prune_pending_txs` Phase 4) and reorg failed-reingress
    ///     (`handle_confirmed_data_tx_reorg`).  Both signals are
    ///     "this tx is no longer relevant".  Per-txid metadata recheck
    ///     inside the scrub task guards against the "tx re-confirmed during
    ///     the scrub window" race.
    ///
    /// Future-proofing: any consumer that promotes this field's semantics
    /// to fork-tolerant truth (e.g. cross-restart reconciliation) must
    /// reconcile against `IrysDataTxMetadata` + `MigratedBlockHashes` plus
    /// live mempool state — `txid_set` alone has no restart-survivable
    /// signal for "still in mempool".
    pub txid_set: Vec<H256>,

    /// Block hashes for blocks whose **Submit ledger** includes a transaction
    /// that references this commitment. Maintained by two writers:
    ///   - **Mempool `BlockConfirmed`** writes the confirming block hash on
    ///     each newly confirmed tip (pre-migration forward-fill).  This is
    ///     what lets chunks arriving *after* block confirmation find a
    ///     populated `block_set`.
    ///   - **`BlockMigrationService::persist_metadata`** scrubs orphaned
    ///     block hashes during reorgs and idempotently appends the
    ///     canonical hash for any tx whose CDR exists at migration time
    ///     (update-only — never fabricates).
    ///
    /// Treat as a hint, not consensus state.  A stale `BlockConfirmed`
    /// processed after a reorg can leave an orphan hash here; range / slot
    /// lookups belong to
    /// `irys_actors::tx_inclusion::find_canonical_ledger_range`, which
    /// derives canonical truth from `IrysDataTxMetadata` +
    /// `MigratedBlockHashes` instead of trusting this set.
    pub block_set: Vec<H256>,

    /// Optional expiry height (e.g. anchor_height + anchor_expiry_depth) used
    /// for pruning while unconfirmed.  If `None`, pruning falls back to the
    /// canonical inclusion heights of the txs in `txid_set`.
    #[serde(default)]
    pub expiry_height: Option<u64>,

    /// Unix timestamp in seconds when this commitment was first cached.
    /// Used for FIFO eviction strategies that use time or size.
    #[serde(default)]
    pub cached_at: UnixTimestamp,
}

impl Compress for CachedDataRoot {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let bytes = crate::compact_row::encode_cache(self).expect("cache row encode");
        buf.put_slice(&bytes);
    }
}

impl Decompress for CachedDataRoot {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        if let Err(reason) = <Self as CompactRowCheck>::check_compact_row(value) {
            tracing::error!(
                table_value_type = "CachedDataRoot",
                buffer_len = value.len(),
                %reason,
                "malformed table row"
            );
            return Err(DatabaseError::Decode);
        }
        crate::compact_row::decode_cache(value).map_err(|error| {
            tracing::error!(%error, "malformed cache row");
            DatabaseError::Decode
        })
    }
}

#[derive(Clone, Debug, Eq, Default, PartialEq, Serialize, Deserialize, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CachedChunk {
    /// Commitment of the upload this chunk belongs to. The row key is
    /// `chunk_key(data_commitment, tx_offset)`, which cannot be reversed, so
    /// a lookup by key reads the commitment and the chunk index here.
    pub data_commitment: DataCommitment,
    /// Index of the chunk in its upload.
    pub tx_offset: TxChunkOffset,
    // optional as the chunk's data can be in a partition
    pub chunk: Option<Base64>,
    // `Compact` reads this unsized field to the end of the row, so it stays last.
    pub data_path: Base64,
}

#[derive(Clone, Debug, Eq, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CachedChunkIndexEntry {
    pub index: TxChunkOffset, // subkey
    pub meta: CachedChunkIndexMetadata,
}

#[derive(Clone, Debug, Eq, Default, PartialEq, Serialize, Deserialize, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
/// Structure containing chunk cache index metadata, including the `chunk_key` for body lookups.
pub struct CachedChunkIndexMetadata {
    /// Key of the body in `CachedChunks`: `chunk_key(data_commitment, chunk index)`.
    pub chunk_key: ChunkKey,
    /// Hash of the proof bytes, retained so chunk announcements stay metadata-only.
    pub chunk_path_hash: ChunkPathHash,
    /// Last time this index entry was updated
    pub updated_at: UnixTimestamp,
}

/// Key for one persisted miner-specific ingress-leaf sequence.
///
/// A dupsort value begins with the big-endian transaction offset, preserving
/// exact `(data_commitment, address, tx_offset)` ordering while allowing an O(1)
/// count prefilter before the required gap-free verification walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CachedIngressChunkRootKey {
    pub data_commitment: DataCommitment,
    pub address: IrysAddress,
}

const CACHED_INGRESS_LEAF_KEY_BYTES: usize = 32 + 20;

impl Encode for CachedIngressChunkRootKey {
    type Encoded = [u8; CACHED_INGRESS_LEAF_KEY_BYTES];

    fn encode(self) -> Self::Encoded {
        let mut encoded = [0_u8; CACHED_INGRESS_LEAF_KEY_BYTES];
        encoded[..32].copy_from_slice(&self.data_commitment.0.0);
        encoded[32..].copy_from_slice(self.address.as_slice());
        encoded
    }
}

impl Decode for CachedIngressChunkRootKey {
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        if value.len() != CACHED_INGRESS_LEAF_KEY_BYTES {
            return Err(DatabaseError::Decode);
        }
        Ok(Self {
            data_commitment: DataCommitment(H256::from_slice(&value[..32])),
            address: IrysAddress::from_slice(&value[32..]),
        })
    }
}

/// Durable compact state sufficient to reconstruct one ingress Merkle leaf.
///
/// The byte boundary is deliberately not stored: it is derived from the
/// transaction offset, data size, and consensus chunk size. Only the
/// miner-specific data hash is unavailable after the cached body is reclaimed.
/// Availability of this record says nothing about whether the chunk body is
/// durably stored; reclamation is gated separately on storage-module state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CachedIngressChunkRoot {
    pub tx_offset: TxChunkOffset,
    pub signer_chunk_root: H256,
}

const CACHED_INGRESS_LEAF_OFFSET_BYTES: usize = std::mem::size_of::<TxChunkOffset>();
const CACHED_INGRESS_DATA_HASH_BYTES: usize = 32;

// The uncompressed big-endian tx offset must lead the dupsort value so MDBX
// subkey seeks and ordered walks follow transaction-relative chunk order.
impl Compact for CachedIngressChunkRoot {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        buf.put_slice(&self.tx_offset.to_be_bytes());
        buf.put_slice(&self.signer_chunk_root.0);
        CACHED_INGRESS_LEAF_OFFSET_BYTES + CACHED_INGRESS_DATA_HASH_BYTES
    }

    fn from_compact(buf: &[u8], _len: usize) -> (Self, &[u8]) {
        let offset_end = CACHED_INGRESS_LEAF_OFFSET_BYTES;
        let hash_end = offset_end + CACHED_INGRESS_DATA_HASH_BYTES;
        let tx_offset = TxChunkOffset::from_be_bytes(buf[..offset_end].try_into().unwrap());
        let signer_chunk_root = H256::from_slice(&buf[offset_end..hash_end]);
        (
            Self {
                tx_offset,
                signer_chunk_root,
            },
            &buf[hash_end..],
        )
    }
}

impl CompactRowCheck for CachedIngressChunkRoot {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        require_min_compact_row_len(
            buf,
            CACHED_INGRESS_LEAF_OFFSET_BYTES + CACHED_INGRESS_DATA_HASH_BYTES,
        )
    }
}

impl From<CachedChunkIndexEntry> for CachedChunkIndexMetadata {
    fn from(value: CachedChunkIndexEntry) -> Self {
        value.meta
    }
}

/// note: the total size + the subkey must be < 2022 bytes (half a 4k DB page size - see MDBX .`set_geometry`)
const _: () = assert!(std::mem::size_of::<CachedChunkIndexEntry>() <= 2022);

// used for the Compact impl
const KEY_BYTES: usize = std::mem::size_of::<TxChunkOffset>();

// NOTE: Removing reth_codec and manually encode subkey
// and compress second part of the value. If we have compression
// over whole value (Even SubKey) that would mess up fetching of values with seek_by_key_subkey
// as the subkey ordering is byte ordering over the entire stored value, so the key 1.) has to be the first element that's encoded and 2.) cannot be compressed
impl Compact for CachedChunkIndexEntry {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        // for now put full bytes and later compress it.
        // make sure your byte endianness is correct! for integers, it needs to be big endian so the ordering works correctly
        buf.put_slice(&self.index.to_be_bytes());
        let chunk_bytes = self.meta.to_compact(buf);
        chunk_bytes + KEY_BYTES
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        let index = TxChunkOffset::from_be_bytes(buf[..KEY_BYTES].try_into().unwrap());
        let (meta, out) =
            CachedChunkIndexMetadata::from_compact(&buf[KEY_BYTES..], len - KEY_BYTES);
        (Self { index, meta }, out)
    }
}

impl CompactRowCheck for CachedChunkIndexEntry {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        require_min_compact_row_len(
            buf,
            KEY_BYTES + CachedChunkIndexMetadata::bitflag_encoded_bytes(),
        )
    }
}

/// converts a size (in bytes) to the number of chunks, rounding up (size 0 -> illegal state, size 1 -> 1, size 262144 -> 1, 262145 -> 2 )
pub fn data_size_to_chunk_count(data_size: u64, chunk_size: u64) -> eyre::Result<u32> {
    if data_size == 0 {
        return Err(eyre::eyre!("tx data_size 0 is illegal"));
    }
    Ok(data_size.div_ceil(chunk_size).try_into()?)
}

#[cfg(test)]
mod tests {
    use super::data_size_to_chunk_count;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn chunk_count_covers_data_size(
            data_size in 1_u64..=10_000_000,
            chunk_size in 1_u64..=262_144,
        ) {
            let count = data_size_to_chunk_count(data_size, chunk_size).unwrap();
            let count_u64 = u64::from(count);
            prop_assert!(
                count_u64 * chunk_size >= data_size,
                "chunk_count * chunk_size must cover data_size: {} * {} < {}",
                count, chunk_size, data_size
            );
        }

        #[test]
        fn chunk_count_is_minimal(
            data_size in 1_u64..=10_000_000,
            chunk_size in 1_u64..=262_144,
        ) {
            let count = data_size_to_chunk_count(data_size, chunk_size).unwrap();
            if count > 1 {
                let fewer = u64::from(count - 1);
                prop_assert!(
                    fewer * chunk_size < data_size,
                    "(count-1) * chunk_size must be insufficient: {} * {} >= {}",
                    count - 1, chunk_size, data_size
                );
            }
        }

        #[test]
        fn zero_data_size_is_error(chunk_size in 1_u64..=262_144) {
            prop_assert!(data_size_to_chunk_count(0, chunk_size).is_err());
        }

        #[test]
        fn exact_multiples_yield_exact_quotient(
            chunk_size in 1_u64..=262_144,
            multiplier in 1_u32..=100,
        ) {
            let data_size = chunk_size.saturating_mul(u64::from(multiplier));
            if data_size > 0 {
                let count = data_size_to_chunk_count(data_size, chunk_size).unwrap();
                prop_assert_eq!(count, multiplier);
            }
        }

        #[test]
        fn chunk_count_overflow_is_error(extra in 1_u64..=1024) {
            // u32::MAX + extra chunks with chunk_size=1 exceeds u32
            let data_size = u64::from(u32::MAX) + extra;
            prop_assert!(data_size_to_chunk_count(data_size, 1).is_err());
        }
    }
}
