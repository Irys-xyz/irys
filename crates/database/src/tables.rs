use crate::db_cache::{GlobalChunkOffset, PartitionHashes};
use crate::metadata::MetadataKey;
use crate::submodule::tables::{
    DataRootInfo, DataRootInfoFlags, DataRootInfos, PendingBodyMigration, TxLeafBinding,
    TxLeafBindingFlags,
};
use crate::{
    db_cache::{
        CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
        CachedIngressChunkRootKey,
    },
    submodule::tables::{ChunkPathHashes, TxPathInterval},
};
use alloy_primitives::B512;
use irys_types::ingress::{CachedIngressProof, IngressProofV2};
use irys_types::{
    Base64, BlockHeight, DataLedger, IrysAddress, IrysPeerId, LedgerIndexItem, PeerListItemInner,
    RelativeChunkOffset, chunk::RelativeChunkOffsetFlags,
};
use irys_types::{
    ChunkKey, DataCommitment, DataRoot, H256, PartitionChunkOffset, TxChunkOffset, decode_address,
};
use irys_types::{
    CommitmentTransaction, CommitmentTransactionMetadata, CommitmentTransactionV1,
    CommitmentTransactionV2, DataTransactionHeader, DataTransactionHeaderV1,
    DataTransactionMetadata, IrysBlockHeader, IrysBlockHeaderV1, PoaData, VDFLimiterInfo,
    Versioned as _,
};
use reth_codecs::Compact;
use reth_db::{DatabaseError, TableSet, table::DupSort, tables};
use reth_db::{TableType, TableViewer};
use reth_db_api::table::{Compress, Decode, Decompress, Encode};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Adds wrapper structs for some primitive types so they can derive `Compact` and be used
/// directly as table values.
#[macro_export]
macro_rules! add_wrapper_struct {
	($(($name:tt, $wrapper:tt)),+) => {
        $(
            /// Wrapper struct enabling `Compact` derivation so it can be used directly as a table value.
            #[derive(Debug, Clone, Default, Serialize, Deserialize, Compact)]
            #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))] //#[add_arbitrary_tests(compact)]
            pub struct $wrapper(pub $name);

            impl From<$name> for $wrapper {
                fn from(value: $name) -> Self {
                    $wrapper(value)
                }
            }

            impl From<$wrapper> for $name {
                fn from(value: $wrapper) -> Self {
                    value.0
                }
            }

            impl std::ops::Deref for $wrapper {
                type Target = $name;

                fn deref(&self) -> &Self::Target {
                        &self.0
                }
            }

        )+
	};
}

/// Cheap structural check run by `Decompress::decompress` before `Compact::from_compact`.
///
/// `from_compact` panics on malformed input, and a panic stops the node. Implementations
/// reject the inputs that make `from_compact` panic at the top level of the encoding
/// (missing bytes, unknown version discriminant). They do not parse nested fields, so a
/// row that passes can still be malformed deeper in; a row that fails is always malformed.
/// The default accepts every buffer.
pub trait CompactRowCheck {
    /// Returns the reason the buffer cannot be a valid encoding of `Self`.
    fn check_compact_row(_buf: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

/// Fails when `buf` is shorter than `min_len`.
pub fn require_min_compact_row_len(buf: &[u8], min_len: usize) -> Result<(), String> {
    if buf.len() < min_len {
        return Err(format!(
            "row too short: expected at least {min_len} bytes, got {}",
            buf.len()
        ));
    }
    Ok(())
}

/// Checks the leading version byte against `supported`, then the minimum length for it.
/// `min_len_for_version` gives the length of the version byte plus the fixed header of
/// that version's inner encoding.
fn check_versioned_compact_row(
    buf: &[u8],
    supported: &[u8],
    min_len_for_version: impl Fn(u8) -> usize,
) -> Result<(), String> {
    let Some(&version) = buf.first() else {
        return Err("row is empty: missing version byte".to_string());
    };
    if !supported.contains(&version) {
        return Err(format!("unsupported version {version}"));
    }
    require_min_compact_row_len(buf, min_len_for_version(version))
}

/// Implements `CompactRowCheck` for derived-`Compact` types: the encoding starts with a
/// bit-flag header of `bitflag_encoded_bytes()` bytes that `from_compact` reads unconditionally.
macro_rules! impl_compact_row_check_for_flag_header {
    ($($name:ty),+) => {
        $(
            impl CompactRowCheck for $name {
                fn check_compact_row(buf: &[u8]) -> Result<(), String> {
                    require_min_compact_row_len(buf, <$name>::bitflag_encoded_bytes())
                }
            }
        )+
    };
}

/// Implements `CompactRowCheck` with an explicit minimum row length, for types whose flag
/// header is empty (`bitflag_encoded_bytes() == 0`) but whose `from_compact` still reads fixed
/// fields unconditionally. The length must never exceed a well-formed encoding of any value.
macro_rules! impl_compact_row_check_for_min_len {
    ($($name:ty => $min_len:expr),+ $(,)?) => {
        $(
            impl CompactRowCheck for $name {
                fn check_compact_row(buf: &[u8]) -> Result<(), String> {
                    require_min_compact_row_len(buf, $min_len)
                }
            }
        )+
    };
}

/// Implements `Compress`/`Decompress` through `Compact`. `decompress` first runs
/// `CompactRowCheck`, so each type must implement that trait.
#[macro_export]
macro_rules! impl_compression_for_compact {
	($($name:tt),+) => {
			$(
					impl Compress for $name {
							type Compressed = Vec<u8>;

							fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
									let _ = Compact::to_compact(&self, buf);
							}
					}

					impl Decompress for $name {
							fn decompress(value: &[u8]) -> Result<$name, DatabaseError> {
									if let Err(reason) =
											<$name as $crate::tables::CompactRowCheck>::check_compact_row(value)
									{
											tracing::error!(
													table_value_type = stringify!($name),
													buffer_len = value.len(),
													%reason,
													"malformed table row"
											);
											return Err(DatabaseError::Decode);
									}
									let (obj, _) = Compact::from_compact(value, value.len());
									Ok(obj)
							}
					}
			)+
	};
}

add_wrapper_struct!((IrysBlockHeader, CompactIrysBlockHeader));
add_wrapper_struct!((DataTransactionHeader, CompactTxHeader));
add_wrapper_struct!((CommitmentTransaction, CompactCommitment));
add_wrapper_struct!((PeerListItemInner, CompactPeerListItem));
add_wrapper_struct!((Base64, CompactBase64));
add_wrapper_struct!((LedgerIndexItem, CompactLedgerIndexItem));
add_wrapper_struct!((CommitmentTransactionMetadata, CompactCommitmentTxMetadata));
add_wrapper_struct!((DataTransactionMetadata, CompactDataTxMetadata));
add_wrapper_struct!((CachedIngressProof, CompactCachedIngressProof));

impl_compression_for_compact!(
    CompactIrysBlockHeader,
    CompactTxHeader,
    CompactCommitment,
    CompactPeerListItem,
    CachedDataRoot,
    CachedChunkIndexEntry,
    CachedChunk,
    CachedIngressChunkRoot,
    ChunkPathHashes,
    TxPathInterval,
    PartitionHashes,
    DataRootInfos,
    TxLeafBinding,
    PendingBodyMigration,
    GlobalChunkOffset,
    CompactBase64,
    CompactCachedIngressProof,
    CompactLedgerIndexItem,
    CompactCommitmentTxMetadata,
    CompactDataTxMetadata
);

/// Shortest well-formed compact row of either block-header version.
///
/// `from_compact` reads the version byte, the flag header, and then the fixed
/// fields of a zero header before any list element. `U256` always occupies 32
/// bytes. The signature always occupies 65. A shorter buffer panics. Both
/// versions use this length: version 2 stores the same body.
fn block_header_min_compact_len() -> usize {
    const HASH: usize = 32;
    const SIGNATURE: usize = 65;
    const ADDRESS: usize = 20;
    const WORD: usize = 32;
    // An empty list is a single zero varint.
    const EMPTY_LIST: usize = 1;
    1 + IrysBlockHeaderV1::bitflag_encoded_bytes()
        + HASH
        + SIGNATURE
        + WORD
        + WORD
        + HASH * 5
        + WORD
        + PoaData::bitflag_encoded_bytes()
        + HASH
        + ADDRESS
        + WORD
        + ADDRESS
        + EMPTY_LIST * 2
        + HASH
        + VDFLimiterInfo::bitflag_encoded_bytes()
        + HASH * 4
        + EMPTY_LIST * 2
        + WORD * 2
        + WORD
}

impl CompactRowCheck for CompactIrysBlockHeader {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        check_versioned_compact_row(buf, &[IrysBlockHeaderV1::VERSION, 2], |_| {
            block_header_min_compact_len()
        })
    }
}

impl CompactRowCheck for CompactTxHeader {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        check_versioned_compact_row(buf, &[DataTransactionHeaderV1::VERSION], |_| {
            1 + DataTransactionHeaderV1::bitflag_encoded_bytes()
        })
    }
}

impl CompactRowCheck for CompactCommitment {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        check_versioned_compact_row(
            buf,
            &[
                CommitmentTransactionV1::VERSION,
                CommitmentTransactionV2::VERSION,
            ],
            |version| {
                1 + if version == CommitmentTransactionV1::VERSION {
                    CommitmentTransactionV1::bitflag_encoded_bytes()
                } else {
                    CommitmentTransactionV2::bitflag_encoded_bytes()
                }
            },
        )
    }
}

/// Byte offset of `IngressProof`'s variant byte: after the 24-byte dupsort subkey
/// (`CachedIngressProof` has no flag header).
const CACHED_INGRESS_PROOF_VARIANT_OFFSET: usize = 24;
/// The derived `Compact` for `IngressProof` stores the variant's declaration index
/// (not its `repr(u8)` discriminant) in its first byte. `V2` is declared first.
const INGRESS_PROOF_V2_COMPACT_VARIANT: u8 = 0;

impl CompactRowCheck for CompactCachedIngressProof {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        let proof_start = Self::bitflag_encoded_bytes() + CACHED_INGRESS_PROOF_VARIANT_OFFSET;
        let Some(&variant) = buf.get(proof_start) else {
            return Err(format!(
                "row too short: no ingress proof variant byte at offset {proof_start}, got {} bytes",
                buf.len()
            ));
        };
        if variant != INGRESS_PROOF_V2_COMPACT_VARIANT {
            return Err(format!("unsupported ingress proof variant {variant}"));
        }
        require_min_compact_row_len(
            buf,
            proof_start + 1 + IngressProofV2::bitflag_encoded_bytes(),
        )
    }
}

impl_compact_row_check_for_flag_header!(CachedDataRoot, ChunkPathHashes, PendingBodyMigration);

/// Longest varint `usize` the walk accepts. `decode_varuint` reads up to 33 bytes, but its
/// shift overflows (and panics in debug builds) from the 11th byte on, and no valid length
/// needs more than `usize::BITS` bits.
const MAX_COMPACT_VARUINT_LEN: usize = (usize::BITS as usize).div_ceil(7);

/// Non-panicking twin of the Reth `Vec` codec's `decode_varuint`. Returns the value and the
/// bytes after it.
fn read_compact_varuint(buf: &[u8]) -> Result<(usize, &[u8]), String> {
    let mut value = 0_usize;
    for (index, &byte) in buf.iter().take(MAX_COMPACT_VARUINT_LEN).enumerate() {
        value |= usize::from(byte & 0x7F) << (index * 7);
        if byte < 0x80 {
            return Ok((value, &buf[index + 1..]));
        }
    }
    Err("truncated or over-long varint".to_string())
}

/// Walks a compact-encoded `Vec<T>` (`count`, then per element `len` and `len` bytes) and
/// runs `check_element` on each element slice, exactly as `Vec::from_compact` slices them.
/// Fails on every input that makes `Vec::from_compact` panic or over-allocate: a truncated
/// varint, an element longer than the rest of the row, or a count above the remaining
/// bytes (each element needs at least its length prefix). Trailing bytes are tolerated.
fn check_compact_vec_row(
    buf: &[u8],
    check_element: impl Fn(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let (count, mut rest) =
        read_compact_varuint(buf).map_err(|reason| format!("count: {reason}"))?;
    if count > rest.len() {
        return Err(format!(
            "element count {count} exceeds the {} remaining bytes",
            rest.len()
        ));
    }
    for index in 0..count {
        let (len, after_len) = read_compact_varuint(rest)
            .map_err(|reason| format!("element {index} length: {reason}"))?;
        if len > after_len.len() {
            return Err(format!(
                "element {index} length {len} exceeds the {} remaining bytes",
                after_len.len()
            ));
        }
        let (element, after_element) = after_len.split_at(len);
        check_element(element).map_err(|reason| format!("element {index}: {reason}"))?;
        rest = after_element;
    }
    Ok(())
}

// `Base64` is a raw byte string, so every buffer (including an empty one) is a valid row.
impl CompactRowCheck for CompactBase64 {}

// The wrapper derive emits no flag header of its own, so each minimum is the wrapped type's
// flag header plus the fields `from_compact` reads unconditionally.
/// `DataLedger` is encoded as a varint, which is at least 1 byte.
const DATA_LEDGER_MIN_ENCODED_LEN: usize = 1;
impl_compact_row_check_for_min_len!(
    // flag header, `tx_root`, and the `DataLedger` variant (varint, at least 1 byte)
    CompactLedgerIndexItem => LedgerIndexItem::bitflag_encoded_bytes() + size_of::<H256>() + DATA_LEDGER_MIN_ENCODED_LEN,
    CompactCommitmentTxMetadata => CommitmentTransactionMetadata::bitflag_encoded_bytes(),
    CompactDataTxMetadata => DataTransactionMetadata::bitflag_encoded_bytes(),
    // `end` (its own flag header) and `tx_path_hash`
    TxPathInterval => PartitionChunkOffset::bitflag_encoded_bytes() + size_of::<H256>(),
    // flag header, `data_commitment` and `tx_offset` (fixed 4 bytes, read unconditionally)
    CachedChunk => CachedChunk::bitflag_encoded_bytes() + size_of::<DataCommitment>() + size_of::<TxChunkOffset>(),
);

// The wrapper derive emits no flag header, so the row is the bare `Vec` encoding.
impl CompactRowCheck for PartitionHashes {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        // `[u8; 32]::from_compact` returns zeroes for a zero length and reads 32 bytes otherwise.
        check_compact_vec_row(buf, |element| {
            if element.is_empty() {
                return Ok(());
            }
            require_min_compact_row_len(element, size_of::<H256>())
        })
    }
}

impl CompactRowCheck for DataRootInfos {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        check_compact_vec_row(buf, DataRootInfo::check_compact_row)
    }
}

/// Layout: flag header, `ledger_id`, two 32-byte hashes, `data_size`, `prefix_size`,
/// `metadata_format`. Each integer length lives in the flag header. A length above the
/// integer width makes `from_compact` subtract through zero.
impl CompactRowCheck for TxLeafBinding {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        const LEDGER_ID_MAX_LEN: usize = size_of::<u32>();
        const DATA_SIZE_MAX_LEN: usize = size_of::<u64>();
        const PREFIX_SIZE_MAX_LEN: usize = size_of::<u64>();
        const METADATA_FORMAT_MAX_LEN: usize = size_of::<u8>();
        require_min_compact_row_len(buf, Self::bitflag_encoded_bytes())?;
        let (flags, rest) = TxLeafBindingFlags::from(buf);
        let ledger_id_len = usize::from(flags.ledger_id_len());
        if ledger_id_len > LEDGER_ID_MAX_LEN {
            return Err(format!(
                "ledger_id length {ledger_id_len} exceeds {LEDGER_ID_MAX_LEN}"
            ));
        }
        let data_size_len = usize::from(flags.data_size_len());
        if data_size_len > DATA_SIZE_MAX_LEN {
            return Err(format!(
                "data_size length {data_size_len} exceeds {DATA_SIZE_MAX_LEN}"
            ));
        }
        let prefix_size_len = usize::from(flags.prefix_size_len());
        if prefix_size_len > PREFIX_SIZE_MAX_LEN {
            return Err(format!(
                "prefix_size length {prefix_size_len} exceeds {PREFIX_SIZE_MAX_LEN}"
            ));
        }
        let metadata_format_len = usize::from(flags.metadata_format_len());
        if metadata_format_len > METADATA_FORMAT_MAX_LEN {
            return Err(format!(
                "metadata_format length {metadata_format_len} exceeds {METADATA_FORMAT_MAX_LEN}"
            ));
        }
        require_min_compact_row_len(
            rest,
            ledger_id_len
                + 2 * size_of::<H256>()
                + data_size_len
                + prefix_size_len
                + metadata_format_len,
        )
    }
}

/// Layout: flag header (holds the `data_size` byte length), the nested `start_offset` (its
/// own flag header holding the `i32` byte length, then those bytes), then `data_size`, then
/// the 32-byte `data_root`.
impl CompactRowCheck for DataRootInfo {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        const OFFSET_MAX_LEN: usize = size_of::<i32>();
        const DATA_SIZE_MAX_LEN: usize = size_of::<u64>();
        require_min_compact_row_len(buf, Self::bitflag_encoded_bytes())?;
        let (flags, rest) = DataRootInfoFlags::from(buf);
        let data_size_len = usize::from(flags.data_size_len());
        if data_size_len > DATA_SIZE_MAX_LEN {
            return Err(format!(
                "data_size length {data_size_len} exceeds {DATA_SIZE_MAX_LEN}"
            ));
        }
        require_min_compact_row_len(rest, RelativeChunkOffset::bitflag_encoded_bytes())?;
        let (offset_flags, rest) = RelativeChunkOffsetFlags::from(rest);
        let offset_len = usize::from(offset_flags.placeholder_len());
        if offset_len > OFFSET_MAX_LEN {
            return Err(format!(
                "start_offset length {offset_len} exceeds {OFFSET_MAX_LEN}"
            ));
        }
        require_min_compact_row_len(rest, offset_len + data_size_len + size_of::<DataRoot>())
    }
}

/// `PeerListItemInner::from_compact` decodes a row that ends right after the 4-byte
/// score/response-time prefix with default fields, but reads the Reth peer id (a `B512`) after
/// the gossip, API and Reth peering addresses unconditionally, so a longer row must still hold one.
impl CompactRowCheck for CompactPeerListItem {
    fn check_compact_row(buf: &[u8]) -> Result<(), String> {
        const PREFIX_LEN: usize = 4;
        require_min_compact_row_len(buf, PREFIX_LEN)?;
        if buf.len() == PREFIX_LEN {
            return Ok(());
        }
        let mut rest = &buf[PREFIX_LEN..];
        for _ in 0..3 {
            let (_, consumed) = decode_address(rest);
            rest = &rest[consumed..];
        }
        require_min_compact_row_len(rest, B512::len_bytes())
            .map_err(|reason| format!("peer id after addresses: {reason}"))
    }
}

use paste::paste;
use reth_db::table::TableInfo;
use reth_primitives_traits::ValueWithSubKey;

impl ValueWithSubKey for CompactLedgerIndexItem {
    type SubKey = DataLedger;

    fn get_subkey(&self) -> Self::SubKey {
        self.0.ledger
    }
}

impl ValueWithSubKey for CachedChunkIndexEntry {
    type SubKey = u32;

    fn get_subkey(&self) -> Self::SubKey {
        self.index.0
    }
}

impl ValueWithSubKey for CachedIngressChunkRoot {
    type SubKey = u32;

    fn get_subkey(&self) -> Self::SubKey {
        self.tx_offset.0
    }
}

/// Range-aware dupsort key for one signer's cached ingress proofs.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IngressProofSubKey {
    pub address: IrysAddress,
    pub chunk_start: u32,
}

impl Encode for IngressProofSubKey {
    type Encoded = [u8; 24];

    fn encode(self) -> Self::Encoded {
        let mut encoded = [0_u8; 24];
        encoded[..20].copy_from_slice(self.address.as_slice());
        encoded[20..].copy_from_slice(&self.chunk_start.to_be_bytes());
        encoded
    }
}

impl Decode for IngressProofSubKey {
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        let encoded: [u8; 24] = value.try_into().map_err(|_| DatabaseError::Decode)?;
        Ok(Self {
            address: IrysAddress::from_slice(&encoded[..20]),
            chunk_start: u32::from_be_bytes(
                encoded[20..]
                    .try_into()
                    .map_err(|_| DatabaseError::Decode)?,
            ),
        })
    }
}

impl ValueWithSubKey for CompactCachedIngressProof {
    type SubKey = IngressProofSubKey;

    fn get_subkey(&self) -> Self::SubKey {
        IngressProofSubKey {
            address: self.0.address,
            chunk_start: self.0.proof.chunk_start,
        }
    }
}

mod consensus_tables_inner {
    use super::*;

    tables! {
    ConsensusTables;

    /// Stores block headers keyed by their hash (canonical chain).
    table IrysBlockHeaders {
        type Key = H256;
        type Value = CompactIrysBlockHeader;
    }

    // Block index table: BlockHeight -> DataLedger -> LedgerIndexItem
    // Stores ledger metadata for each block, keyed by height with ledger type as subkey.
    // This indexing scheme is optimized for pruning ledgers by height which is
    // a function of expiring term ledgers.
    table IrysBlockIndexItems {
        type Key = BlockHeight;
        type Value = CompactLedgerIndexItem;
        type SubKey = DataLedger;
    }

    // Indexes migrated block hashes by height
    table MigratedBlockHashes {
        type Key = BlockHeight;
        type Value = H256;
    }

    /// Stores PoA chunks
    table IrysPoAChunks {
        type Key = H256;
        type Value = CompactBase64;
    }

    /// Stores confirmed transaction headers
    table IrysDataTxHeaders {
        type Key = H256;
        type Value = CompactTxHeader;
    }

    /// Stores commitment transactions
    table IrysCommitments {
        type Key = H256;
        type Value = CompactCommitment;
    }

    /// Stores metadata for commitment transactions
    /// Tracks inclusion height
    table IrysCommitmentTxMetadata {
        type Key = H256;
        type Value = CompactCommitmentTxMetadata;
    }

    /// Stores metadata for data transactions
    /// Tracks inclusion height and promotion height
    table IrysDataTxMetadata {
        type Key = H256;
        type Value = CompactDataTxMetadata;
    }

    /// Tracks the peer list of known peers as well as their reputation score.
    /// While the node maintains connections to a subset of these peers - the
    /// ones with high reputation - the PeerListItems contain all the peers
    /// that the node is aware of and is periodically updated via peer discovery
    table PeerListItems {
        type Key = IrysPeerId;
        type Value = CompactPeerListItem;
    }

    /// Table to store various metadata, such as the current db schema version
    /// (consensus environment).
    table Metadata {
        type Key = MetadataKey;
        type Value = Vec<u8>;
    }

    /// Append-only log of internal block-stream events, keyed by a monotonic `seq`.
    /// The value is the canonical wire JSON of the event payload (see
    /// `irys_types::block_stream`). Node-local: stripped from snapshots.
    table IrysBlockStreamEvents {
        type Key = u64;
        type Value = Vec<u8>;
    }
    }
}

mod cache_tables_inner {
    use super::*;

    tables! {
    CacheTables;

    /// Indexes the data currently in the cache. The key is the `data_commitment`.
    table CachedDataRoots {
        type Key = DataCommitment;
        type Value = CachedDataRoot;
    }

    /// Index mapping a `data_commitment` to a set of ordered-by-index index entries, which contain the ChunkKey ('chunk id')
    table CachedChunksIndex {
        type Key = DataCommitment;
        type Value = CachedChunkIndexEntry;
        type SubKey = u32;
    }

    /// Maps a ChunkKey (`chunk_key(data_commitment, chunk index)`) to the cached chunk body
    table CachedChunks {
        type Key = ChunkKey;
        type Value = CachedChunk;
    }

    /// Stores one signer-bound chunk root per transaction-relative chunk offset.
    /// Cached-body reclamation is gated on storage-module durability, not on this row.
    table CachedIngressChunkRoots {
        type Key = CachedIngressChunkRootKey;
        type Value = CachedIngressChunkRoot;
        type SubKey = u32;
    }

    /// Indexes ingress proofs by transaction ID, address, and range start.
    table IngressProofs {
        type Key = H256;
        type Value = CompactCachedIngressProof;
        type SubKey = IngressProofSubKey;
    }

    /// Schema-version metadata for the cache environment
    /// (independent of the consensus `Metadata` table).
    table CacheMetadata {
        type Key = MetadataKey;
        type Value = Vec<u8>;
    }
    }
}

pub use consensus_tables_inner::{
    ConsensusTables, IrysBlockHeaders, IrysBlockIndexItems, IrysBlockStreamEvents,
    IrysCommitmentTxMetadata, IrysCommitments, IrysDataTxHeaders, IrysDataTxMetadata,
    IrysPoAChunks, Metadata, MigratedBlockHashes, PeerListItems,
};

pub use cache_tables_inner::{
    CacheMetadata, CacheTables, CachedChunks, CachedChunksIndex, CachedDataRoots,
    CachedIngressChunkRoots, IngressProofs,
};

// Marker-trait impls — wire each table to its environment.
use crate::scoped_tx::{Cache, CacheTable, Consensus, ConsensusTable, IrysScope};

impl IrysScope for Consensus {
    type Tables = ConsensusTables;
    const ALL_TABLES: &'static [Self::Tables] = ConsensusTables::ALL;
}

impl IrysScope for Cache {
    type Tables = CacheTables;
    const ALL_TABLES: &'static [Self::Tables] = CacheTables::ALL;
}

macro_rules! impl_consensus_tables {
    ($($name:ident),* $(,)?) => {
        $(impl ConsensusTable for $name {})*
    };
}

macro_rules! impl_cache_tables {
    ($($name:ident),* $(,)?) => {
        $(impl CacheTable for $name {})*
    };
}

impl_consensus_tables!(
    IrysBlockHeaders,
    IrysBlockIndexItems,
    MigratedBlockHashes,
    IrysPoAChunks,
    IrysDataTxHeaders,
    IrysCommitments,
    IrysCommitmentTxMetadata,
    IrysDataTxMetadata,
    PeerListItems,
    Metadata,
    IrysBlockStreamEvents,
);

impl_cache_tables!(
    CachedDataRoots,
    CachedChunksIndex,
    CachedChunks,
    CachedIngressChunkRoots,
    IngressProofs,
    CacheMetadata,
);

#[cfg(test)]
mod tables_names {
    use super::*;
    use reth_db::table::Table as _;

    #[test]
    fn table_names_match_struct_idents() {
        assert_eq!(IrysBlockHeaders::NAME, "IrysBlockHeaders");
        assert_eq!(Metadata::NAME, "Metadata");
        assert_eq!(CachedChunks::NAME, "CachedChunks");
        assert_eq!(CacheMetadata::NAME, "CacheMetadata");
    }
}

#[cfg(test)]
mod marker_trait_sanity {
    use super::*;
    use crate::scoped_tx::{CacheTable, ConsensusTable};
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    // Consensus tables
    assert_impl_all!(IrysBlockHeaders: ConsensusTable);
    assert_not_impl_any!(IrysBlockHeaders: CacheTable);
    assert_impl_all!(Metadata: ConsensusTable);
    assert_not_impl_any!(Metadata: CacheTable);
    assert_impl_all!(IrysBlockStreamEvents: ConsensusTable);
    assert_not_impl_any!(IrysBlockStreamEvents: CacheTable);

    // Cache tables
    assert_impl_all!(CachedChunks: CacheTable);
    assert_not_impl_any!(CachedChunks: ConsensusTable);
    assert_impl_all!(CachedIngressChunkRoots: CacheTable);
    assert_not_impl_any!(CachedIngressChunkRoots: ConsensusTable);
    assert_impl_all!(IngressProofs: CacheTable);
    assert_not_impl_any!(IngressProofs: ConsensusTable);
    assert_impl_all!(CacheMetadata: CacheTable);
    assert_not_impl_any!(CacheMetadata: ConsensusTable);
}

#[cfg(test)]
mod compact_row_check_tests {
    use super::*;
    use crate::db_cache::GlobalChunkOffset;
    use rstest::rstest;

    /// One table value type, reduced to what the checks need.
    struct RowCase {
        /// Valid encoding of `T::default()`.
        valid: Vec<u8>,
        decompress_fails: fn(&[u8]) -> bool,
        /// Shortest buffer the check accepts (independent of the check's own constants).
        min_len: usize,
        /// Offset of the version/variant byte, for versioned types.
        version_offset: Option<usize>,
    }

    fn row_case<T>(value: T, min_len: usize, version_offset: Option<usize>) -> RowCase
    where
        T: Compress<Compressed = Vec<u8>> + Decompress,
    {
        RowCase {
            valid: value.compress(),
            decompress_fails: |buf| T::decompress(buf).is_err(),
            min_len,
            version_offset,
        }
    }

    #[rstest]
    #[case::block_header(row_case(
        CompactIrysBlockHeader::default(),
        block_header_min_compact_len(),
        Some(0)
    ))]
    #[case::data_tx_header(row_case(CompactTxHeader::default(), 4, Some(0)))]
    #[case::commitment_v2(row_case(CompactCommitment::default(), 3, Some(0)))]
    #[case::cached_ingress_proof(row_case(CompactCachedIngressProof::default(), 27, Some(24)))]
    #[case::global_chunk_offset(row_case(GlobalChunkOffset::default(), 29, None))]
    #[case::cached_ingress_chunk_root(row_case(CachedIngressChunkRoot { tx_offset: 7.into(), signer_chunk_root: H256::repeat_byte(1) }, 36, None))]
    #[case::cached_chunk_index_entry(row_case(CachedChunkIndexEntry::default(), 5, None))]
    #[case::cached_data_root(row_case(CachedDataRoot::default(), 2, None))]
    #[case::cached_chunk(row_case(CachedChunk::default(), 37, None))]
    #[case::chunk_path_hashes(row_case(ChunkPathHashes::default(), 1, None))]
    #[case::pending_body_migration(row_case(PendingBodyMigration::default(), 2, None))]
    #[case::peer_list_item(row_case(CompactPeerListItem::default(), 4, None))]
    #[case::base64(row_case(CompactBase64::default(), 0, None))]
    #[case::ledger_index_item(row_case(CompactLedgerIndexItem::default(), 34, None))]
    #[case::commitment_metadata(row_case(CompactCommitmentTxMetadata::default(), 1, None))]
    #[case::data_metadata(row_case(CompactDataTxMetadata::default(), 1, None))]
    #[case::tx_path_interval(row_case(TxPathInterval::default(), 33, None))]
    #[case::tx_leaf_binding(row_case(TxLeafBinding::default(), 66, None))]
    #[case::data_root_infos(row_case(DataRootInfos::default(), 1, None))]
    #[case::partition_hashes(row_case(PartitionHashes::default(), 1, None))]
    #[case::h256(row_case(H256::repeat_byte(1), 32, None))]
    fn malformed_rows_are_decode_errors(#[case] case: RowCase) {
        assert!(
            case.valid.len() >= case.min_len,
            "valid encoding is shorter than the minimum"
        );
        assert!(
            !(case.decompress_fails)(&case.valid),
            "valid row must decode"
        );
        if case.min_len > 0 {
            assert!(
                (case.decompress_fails)(&[]),
                "empty buffer must be rejected"
            );
            for len in case.min_len.saturating_sub(2)..case.min_len {
                assert!(
                    (case.decompress_fails)(&case.valid[..len]),
                    "{len}-byte truncated buffer must be rejected"
                );
            }
        }
        if let Some(offset) = case.version_offset {
            let mut unknown = case.valid.clone();
            unknown[offset] = 0xFF;
            assert!(
                (case.decompress_fails)(&unknown),
                "unknown version must be rejected"
            );
        }
    }

    /// Re-encoding a decoded valid row reproduces the stored bytes.
    fn assert_round_trip<T>(value: T)
    where
        T: Compress<Compressed = Vec<u8>> + Decompress,
    {
        let encoded = value.compress();
        let decoded = T::decompress(&encoded).expect("valid row decodes");
        assert_eq!(decoded.compress(), encoded);
    }

    #[test]
    fn valid_rows_decode_to_the_same_encoding() {
        assert_round_trip(CompactIrysBlockHeader::default());
        assert_round_trip(CompactTxHeader::default());
        assert_round_trip(CompactCommitment::default());
        assert_round_trip(CompactCachedIngressProof::default());
        assert_round_trip(GlobalChunkOffset::default());
        assert_round_trip(CachedIngressChunkRoot {
            tx_offset: 7.into(),
            signer_chunk_root: H256::repeat_byte(1),
        });
        assert_round_trip(CachedChunkIndexEntry::default());
        assert_round_trip(CachedDataRoot::default());
        assert_round_trip(CachedChunk::default());
        assert_round_trip(ChunkPathHashes::default());
        assert_round_trip(PendingBodyMigration::default());
        assert_round_trip(CompactPeerListItem::default());
        assert_round_trip(CompactBase64::default());
        assert_round_trip(CompactLedgerIndexItem::default());
        assert_round_trip(CompactCommitmentTxMetadata::default());
        assert_round_trip(CompactDataTxMetadata::default());
        assert_round_trip(TxPathInterval::default());
        assert_round_trip(TxLeafBinding::default());
        assert_round_trip(DataRootInfos::default());
        assert_round_trip(PartitionHashes::default());
        assert_round_trip(H256::repeat_byte(1));
    }

    /// Rows holding the minimum amount of data (all fields at their smallest encoding) decode.
    #[test]
    fn minimal_rows_decode() {
        let base64 = CompactBase64(Base64(vec![7, 8, 9]));
        assert_eq!(
            CompactBase64::decompress(&base64.compress()).unwrap().0.0,
            vec![7, 8, 9]
        );
        assert!(CompactBase64::decompress(&[]).unwrap().0.0.is_empty());
        let ledger_row = CompactLedgerIndexItem::default().compress();
        assert_eq!(
            ledger_row.len(),
            LedgerIndexItem::bitflag_encoded_bytes() + size_of::<H256>() + 1
        );
    }

    fn data_root_info(start_offset: i32, data_size: u64) -> crate::submodule::tables::DataRootInfo {
        crate::submodule::tables::DataRootInfo {
            start_offset: RelativeChunkOffset(start_offset),
            data_size,
            data_root: DataRoot(H256::repeat_byte(4)),
        }
    }

    /// Rows that would panic `Vec::from_compact` must be decode errors, not panics.
    fn assert_vec_row_rejections<T>(one_element_row: Vec<u8>)
    where
        T: Compress<Compressed = Vec<u8>> + Decompress,
    {
        let rejected = |row: &[u8]| T::decompress(row).is_err();
        // count 1, no element
        assert!(rejected(&[1]));
        // count above the remaining bytes
        assert!(rejected(&[5, 0]));
        // element length above the remaining bytes
        assert!(rejected(&[1, 9, 0, 0]));
        // length varints cut after a continuation byte
        assert!(rejected(&[0x80]));
        assert!(rejected(&[1, 0x80]));
        // varint longer than any usize
        assert!(rejected(&[0xFF; 40]));
        // u32::MAX count returns without allocating
        assert!(rejected(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]));
        // every strict prefix of a valid row is a decode error or a clean decode
        for cut in 0..one_element_row.len() {
            let _ = T::decompress(&one_element_row[..cut]);
        }
    }

    #[test]
    fn partition_hashes_malformed_rows_are_decode_errors() {
        let one = PartitionHashes(vec![H256::repeat_byte(1)]).compress();
        assert_vec_row_rejections::<PartitionHashes>(one.clone());
        // element shorter than an H256 but not empty
        assert!(PartitionHashes::decompress(&[1, 5, 1, 1, 1, 1, 1]).is_err());
        // element cut inside the hash
        assert!(PartitionHashes::decompress(&one[..one.len() - 1]).is_err());
    }

    /// A flag length above the integer width panics inside `from_compact`.
    /// The row check must turn that into a decode error.
    #[test]
    fn tx_leaf_binding_overwide_flag_is_a_decode_error() {
        use crate::submodule::tables::TxLeafBindingFlags;

        let mut overwide_ledger = TxLeafBindingFlags::default();
        overwide_ledger.set_ledger_id_len(7);
        let mut row = overwide_ledger.into_bytes().to_vec();
        // Seven ledger bytes plus two hashes is 71. A shorter payload fails the
        // length check and hides a missing width check.
        row.extend_from_slice(&[0_u8; 80]);
        let error =
            TxLeafBinding::check_compact_row(&row).expect_err("ledger_id length 7 is above u32");
        assert!(error.contains("ledger_id length 7 exceeds 4"), "{error}");
        assert!(TxLeafBinding::decompress(&row).is_err());

        let mut overwide_size = TxLeafBindingFlags::default();
        overwide_size.set_data_size_len(9);
        let mut row = overwide_size.into_bytes().to_vec();
        row.extend_from_slice(&[0_u8; 80]);
        let error =
            TxLeafBinding::check_compact_row(&row).expect_err("data_size length 9 is above u64");
        assert!(error.contains("data_size length 9 exceeds 8"), "{error}");
        assert!(TxLeafBinding::decompress(&row).is_err());

        let mut overwide_prefix = TxLeafBindingFlags::default();
        overwide_prefix.set_prefix_size_len(9);
        let mut row = overwide_prefix.into_bytes().to_vec();
        row.extend_from_slice(&[0_u8; 80]);
        let error =
            TxLeafBinding::check_compact_row(&row).expect_err("prefix_size length 9 is above u64");
        assert!(error.contains("prefix_size length 9 exceeds 8"), "{error}");
        assert!(TxLeafBinding::decompress(&row).is_err());

        // `metadata_format` length is one flag bit. A stored row cannot carry a length above 1.

        // Length 4 fits a u32, but these bytes are taken from the hash region.
        let mut wide_ledger = TxLeafBindingFlags::default();
        wide_ledger.set_ledger_id_len(4);
        let mut short = wide_ledger.into_bytes().to_vec();
        short.extend_from_slice(&[0_u8; 64]);
        assert!(
            TxLeafBinding::decompress(&short).is_err(),
            "a u32 length still needs its own bytes plus both hashes"
        );
    }

    /// A version 2 row shorter than the fixed fields is a decode error.
    /// The flag header alone used to pass the length check and panic in the signature read.
    #[test]
    fn version_two_header_shorter_than_the_fixed_fields_is_a_decode_error() {
        let row =
            CompactIrysBlockHeader(IrysBlockHeader::V2(IrysBlockHeaderV1::default())).compress();
        let min_len = block_header_min_compact_len();
        assert_eq!(row.len(), min_len, "the minimum is a well-formed header");
        assert!(CompactIrysBlockHeader::decompress(&row).is_ok());

        let flag_min = 1 + IrysBlockHeaderV1::bitflag_encoded_bytes();
        assert!(flag_min < min_len);
        assert!(
            CompactIrysBlockHeader::decompress(&row[..flag_min]).is_err(),
            "the flag header is not a header"
        );
        assert!(
            CompactIrysBlockHeader::decompress(&row[..min_len - 1]).is_err(),
            "one byte under the fixed fields is a decode error"
        );
    }

    #[test]
    fn data_root_infos_malformed_rows_are_decode_errors() {
        let one = DataRootInfos(vec![data_root_info(70_000, u64::MAX)]).compress();
        assert_vec_row_rejections::<DataRootInfos>(one.clone());
        // element cut inside the fields, with a consistent outer length
        assert!(DataRootInfos::decompress(&[1, 1, 8]).is_err());
        assert!(DataRootInfos::decompress(&[1, 2, 8, 3]).is_err());
        // data_size length above 8 bytes
        assert!(DataRootInfos::decompress(&[1, 3, 9, 0, 0]).is_err());
        // start_offset length above 4 bytes
        assert!(DataRootInfos::decompress(&[1, 7, 0, 5, 0, 0, 0, 0, 0]).is_err());
        assert!(DataRootInfos::decompress(&one[..one.len() - 1]).is_err());
        // element cut inside `data_root`, with a consistent outer length
        let element = &one[2..];
        let mut cut_root = vec![1, u8::try_from(element.len() - 1).unwrap()];
        cut_root.extend_from_slice(&element[..element.len() - 1]);
        assert!(DataRootInfos::decompress(&cut_root).is_err());
    }

    #[test]
    fn vec_rows_round_trip() {
        let hashes = [
            PartitionHashes(vec![]),
            PartitionHashes(vec![H256::repeat_byte(1)]),
            PartitionHashes(vec![
                H256::repeat_byte(1),
                H256::zero(),
                H256::repeat_byte(9),
            ]),
        ];
        for value in hashes {
            let decoded = PartitionHashes::decompress(&value.clone().compress()).unwrap();
            assert_eq!(decoded, value);
        }
        let infos = [
            DataRootInfos(vec![]),
            DataRootInfos(vec![data_root_info(0, 0)]),
            DataRootInfos(vec![
                data_root_info(-1, 300),
                data_root_info(70_000, u64::MAX),
                data_root_info(i32::MIN, 1),
            ]),
        ];
        for value in infos {
            let decoded = DataRootInfos::decompress(&value.clone().compress()).unwrap();
            assert_eq!(decoded, value);
        }
    }

    #[test]
    fn peer_list_item_rows_between_prefix_and_peer_id_are_rejected() {
        let valid = CompactPeerListItem::default().compress();
        // Prefix-only rows decode to defaults; any other cut before the peer id panics.
        assert!(CompactPeerListItem::decompress(&valid[..4]).is_ok());
        for len in 5..(valid.len() - 8 - 1 - 4) {
            assert!(
                CompactPeerListItem::decompress(&valid[..len]).is_err(),
                "cut at {len}"
            );
        }
    }

    #[test]
    fn commitment_v1_row_round_trips() {
        let value = CommitmentTransaction::V1(irys_types::CommitmentV1WithMetadata {
            tx: CommitmentTransactionV1::default(),
            metadata: CommitmentTransactionMetadata::new(),
        });
        let row = CompactCommitment(value).compress();
        assert_eq!(row[0], CommitmentTransactionV1::VERSION);
        let decoded = CompactCommitment::decompress(&row).expect("V1 row decodes");
        assert!(matches!(decoded.0, CommitmentTransaction::V1(_)));
        assert_eq!(decoded.compress(), row);
    }

    #[test]
    fn commitment_v1_truncated_row_is_rejected() {
        let v1 = CommitmentTransactionV1::VERSION;
        assert!(CompactCommitment::decompress(&[v1]).is_err());
        assert!(CompactCommitment::decompress(&[v1, 0]).is_err());
    }

    #[test]
    fn ingress_proof_variant_constant_matches_the_derived_encoding() {
        // Distinct non-zero address bytes: a shifted offset would read an address byte.
        let address = IrysAddress::from([
            1_u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
        ]);
        let mut proof = irys_types::IngressProof::default();
        proof.chunk_start = 0x0102_0304;
        let encoded = CompactCachedIngressProof(CachedIngressProof { address, proof }).compress();
        assert_eq!(encoded[..20], address.0.0);
        assert_eq!(
            encoded[20..CACHED_INGRESS_PROOF_VARIANT_OFFSET],
            0x0102_0304_u32.to_be_bytes()
        );
        assert_eq!(
            encoded[CACHED_INGRESS_PROOF_VARIANT_OFFSET],
            INGRESS_PROOF_V2_COMPACT_VARIANT
        );
    }
}

#[cfg(test)]
mod compact_golden_vectors {
    use super::*;
    use alloy_primitives::hex;
    use irys_types::{
        BoundedFee, CommitmentTypeV1, CommitmentTypeV2, CommitmentV1WithMetadata,
        CommitmentV2WithMetadata, DataTransactionHeaderV1WithMetadata, IrysBlockHeaderV1,
        IrysSignature, Signature, U256, UnixTimestampMs,
    };

    fn assert_compact_golden<T>(value: &T, expected_hex: &str)
    where
        T: Compact + Compress<Compressed = Vec<u8>> + Decompress + Clone + fmt::Debug,
    {
        let mut buf = Vec::new();
        let written = value.to_compact(&mut buf);
        assert_eq!(written, buf.len());
        assert_eq!(hex::encode(&buf), expected_hex);

        let (decoded, remaining) = T::from_compact(&buf, buf.len());
        assert!(remaining.is_empty());
        let mut re_encoded = Vec::new();
        decoded.to_compact(&mut re_encoded);
        assert_eq!(re_encoded, buf);
        assert_eq!(format!("{decoded:?}"), format!("{value:?}"));

        // Also verify Compress / Decompress wrapper consistency
        let compressed = value.clone().compress();
        assert_eq!(compressed, buf);
        let decompressed = T::decompress(&compressed).expect("golden vector must decompress");
        assert_eq!(decompressed.clone().compress(), buf);
        assert_eq!(format!("{decompressed:?}"), format!("{value:?}"));
    }

    /// Pin exact `reth_codecs::Compact` byte layouts for core consensus MDBX table value types.
    /// Any upstream `reth_codecs` encoding or bitflag layout drift will fail these vectors.
    #[test]
    fn pinned_compact_golden_block_header() {
        let sig = IrysSignature::new(Signature::test_signature());
        let header_v1 = IrysBlockHeaderV1 {
            block_hash: H256::repeat_byte(0x01),
            signature: sig,
            height: 42,
            diff: U256::from(1000_u64),
            cumulative_diff: U256::from(5000_u64),
            solution_hash: H256::repeat_byte(0x02),
            last_diff_timestamp: UnixTimestampMs::from(1_700_000_000_000_u128),
            previous_solution_hash: H256::repeat_byte(0x03),
            last_epoch_hash: H256::repeat_byte(0x04),
            chunk_hash: H256::repeat_byte(0x05),
            previous_block_hash: H256::repeat_byte(0x06),
            previous_cumulative_diff: U256::from(4000_u64),
            reward_address: IrysAddress::from([0x11_u8; 20]),
            reward_amount: U256::from(100_000_u64),
            miner_address: IrysAddress::from([0x22_u8; 20]),
            timestamp: UnixTimestampMs::from(1_700_000_001_000_u128),
            evm_block_hash: alloy_primitives::B256::repeat_byte(0x07),
            treasury: U256::from(999_999_u64),
            ..Default::default()
        };
        let block_header = CompactIrysBlockHeader(IrysBlockHeader::V1(header_v1));
        assert_compact_golden(
            &block_header,
            "01018206040d08010101010101010101010101010101010101010101010101010101010101010165850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e725002a00000000000000000000000000000000000000000000000000000000000003e800000000000000000000000000000000000000000000000000000000000013880202020202020202020202020202020202020202020202020202020202020202018bcfe5680003030303030303030303030303030303030303030303030303030303030303030404040404040404040404040404040404040404040404040404040404040404050505050505050505050505050505050505050505050505050505050505050506060606060606060606060606060606060606060606060606060606060606060000000000000000000000000000000000000000000000000000000000000fa0000000000000000000000000000000000000000000000000000000000000000000111111111111111111111111111111111111111100000000000000000000000000000000000000000000000000000000000186a02222222222222222222222222222222222222222018bcfe56be80000070707070707070707070707070707070707070707070707070707070707070700000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f423f",
        );
    }

    #[test]
    fn pinned_compact_golden_data_tx_header() {
        let sig = IrysSignature::new(Signature::test_signature());
        let tx_v1 = DataTransactionHeaderV1 {
            id: H256::repeat_byte(0x10),
            anchor: H256::repeat_byte(0x11),
            signer: IrysAddress::from([0x12_u8; 20]),
            data_root: DataRoot(H256::repeat_byte(0x13)),
            data_size: 262_144,
            prefix_size: 64,
            term_fee: BoundedFee::from(12_345_u64),
            ledger_id: 1,
            chain_id: 1270,
            signature: sig,
            ..Default::default()
        };
        let tx_header = CompactTxHeader(DataTransactionHeader::V1(
            DataTransactionHeaderV1WithMetadata {
                tx: tx_v1,
                metadata: DataTransactionMetadata::default(),
            },
        ));
        assert_compact_golden(
            &tx_header,
            "011311001010101010101010101010101010101010101010101010101010101010101010111111111111111111111111111111111111111111111111111111111111111112121212121212121212121212121212121212121313131313131313131313131313131313131313131313131313131313131313040000402000000000000000000000000000000000000000000000000000000000000030390104f665850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e72500",
        );
    }

    #[test]
    fn pinned_compact_golden_commitment_v1() {
        let sig = IrysSignature::new(Signature::test_signature());
        let commitment_v1 =
            CompactCommitment(CommitmentTransaction::V1(CommitmentV1WithMetadata {
                tx: CommitmentTransactionV1 {
                    id: H256::repeat_byte(0x20),
                    anchor: H256::repeat_byte(0x21),
                    signer: IrysAddress::from([0x22_u8; 20]),
                    commitment_type: CommitmentTypeV1::Stake,
                    chain_id: 1270,
                    fee: 500,
                    value: U256::from(20_000_u64),
                    signature: sig,
                },
                metadata: CommitmentTransactionMetadata::default(),
            }));
        assert_compact_golden(
            &commitment_v1,
            "0122202020202020202020202020202020202020202020202020202020202020202020212121212121212121212121212121212121212121212121212121212121212122222222222222222222222222222222222222220104f601f40000000000000000000000000000000000000000000000000000000000004e2065850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e72500",
        );
    }

    #[test]
    fn pinned_compact_golden_commitment_v2() {
        let sig = IrysSignature::new(Signature::test_signature());
        let commitment_v2 =
            CompactCommitment(CommitmentTransaction::V2(CommitmentV2WithMetadata {
                tx: CommitmentTransactionV2 {
                    id: H256::repeat_byte(0x30),
                    anchor: H256::repeat_byte(0x31),
                    signer: IrysAddress::from([0x32_u8; 20]),
                    commitment_type: CommitmentTypeV2::Pledge {
                        pledge_count_before_executing: 3,
                    },
                    chain_id: 1270,
                    fee: 750,
                    value: U256::from(950_u64),
                    signature: sig,
                },
                metadata: CommitmentTransactionMetadata::default(),
            }));
        assert_compact_golden(
            &commitment_v2,
            "02222030303030303030303030303030303030303030303030303030303030303030303131313131313131313131313131313131313131313131313131313131313131323232323232323232323232323232323232323202030000000000000004f602ee00000000000000000000000000000000000000000000000000000000000003b665850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e72500",
        );
    }

    #[test]
    fn pinned_compact_golden_ledger_index_item() {
        let ledger_item = CompactLedgerIndexItem(LedgerIndexItem {
            total_chunks: 1_024,
            tx_root: H256::repeat_byte(0x40),
            ledger: DataLedger::Publish,
        });
        assert_compact_golden(
            &ledger_item,
            "020400404040404040404040404040404040404040404040404040404040404040404000",
        );
    }

    /// `DataLedger::OneYear` has enum index 2 vs protocol ID 10, pinning
    /// `reth_codecs`'s declaration-order discriminant encoding.
    #[test]
    fn pinned_compact_golden_ledger_index_item_one_year() {
        let ledger_item = CompactLedgerIndexItem(LedgerIndexItem {
            total_chunks: 2_048,
            tx_root: H256::repeat_byte(0x41),
            ledger: DataLedger::OneYear,
        });
        assert_compact_golden(
            &ledger_item,
            "020800414141414141414141414141414141414141414141414141414141414141414102",
        );
    }

    #[test]
    fn pinned_compact_golden_data_tx_header_publish_with_perm_fee() {
        let sig = IrysSignature::new(Signature::test_signature());
        let tx_v1 = DataTransactionHeaderV1 {
            id: H256::repeat_byte(0x15),
            anchor: H256::repeat_byte(0x16),
            signer: IrysAddress::from([0x17_u8; 20]),
            data_root: DataRoot(H256::repeat_byte(0x18)),
            data_size: 524_288,
            prefix_size: 128,
            term_fee: BoundedFee::from(12_345_u64),
            perm_fee: Some(BoundedFee::from(54_321_u64)),
            ledger_id: 0,
            chain_id: 1270,
            signature: sig,
            ..Default::default()
        };
        let tx_header = CompactTxHeader(DataTransactionHeader::V1(
            DataTransactionHeaderV1WithMetadata {
                tx: tx_v1,
                metadata: DataTransactionMetadata::default(),
            },
        ));
        assert_compact_golden(
            &tx_header,
            "0113100115151515151515151515151515151515151515151515151515151515151515151616161616161616161616161616161616161616161616161616161616161616171717171717171717171717171717171717171718181818181818181818181818181818181818181818181818181818181818180800008020000000000000000000000000000000000000000000000000000000000000303904f665850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e725002120000000000000000000000000000000000000000000000000000000000000d431",
        );
    }

    #[test]
    fn pinned_compact_golden_block_header_populated() {
        use irys_types::{
            Base64, DataTransactionLedger, H256List, PoaData, SystemTransactionLedger,
            VDFLimiterInfo,
        };

        let sig = IrysSignature::new(Signature::test_signature());
        let header_v1 = IrysBlockHeaderV1 {
            block_hash: H256::repeat_byte(0x01),
            signature: sig,
            height: 42,
            diff: U256::from(1000_u64),
            cumulative_diff: U256::from(5000_u64),
            solution_hash: H256::repeat_byte(0x02),
            last_diff_timestamp: UnixTimestampMs::from(1_700_000_000_000_u128),
            previous_solution_hash: H256::repeat_byte(0x03),
            last_epoch_hash: H256::repeat_byte(0x04),
            chunk_hash: H256::repeat_byte(0x05),
            previous_block_hash: H256::repeat_byte(0x06),
            previous_cumulative_diff: U256::from(4000_u64),
            reward_address: IrysAddress::from([0x11_u8; 20]),
            reward_amount: U256::from(100_000_u64),
            miner_address: IrysAddress::from([0x22_u8; 20]),
            timestamp: UnixTimestampMs::from(1_700_000_001_000_u128),
            evm_block_hash: alloy_primitives::B256::repeat_byte(0x07),
            treasury: U256::from(999_999_u64),
            poa: PoaData {
                partition_chunk_offset: 3,
                partition_hash: H256::repeat_byte(0x08),
                chunk: None,
                ledger_id: Some(1),
                tx_path: Some(Base64(vec![0xaa; 8])),
                data_path: Some(Base64(vec![0xbb; 8])),
            },
            vdf_limiter_info: VDFLimiterInfo {
                output: H256::repeat_byte(0x09),
                global_step_number: 100,
                seed: H256::repeat_byte(0x0a),
                next_seed: H256::repeat_byte(0x0b),
                prev_output: H256::repeat_byte(0x0c),
                last_step_checkpoints: H256List(vec![H256::repeat_byte(0x0d)]),
                steps: H256List(vec![H256::repeat_byte(0x0e), H256::repeat_byte(0x0f)]),
                vdf_difficulty: Some(50_000),
                next_vdf_difficulty: Some(50_000),
            },
            data_ledgers: vec![DataTransactionLedger {
                ledger_id: 1,
                tx_root: H256::repeat_byte(0x50),
                tx_ids: H256List(vec![H256::repeat_byte(0x51)]),
                total_chunks: 12,
                expires: None,
                proofs: None,
                required_proof_count: None,
            }],
            system_ledgers: vec![SystemTransactionLedger {
                ledger_id: 0,
                tx_ids: H256List(vec![H256::repeat_byte(0x60)]),
            }],
            ..Default::default()
        };
        let block_header = CompactIrysBlockHeader(IrysBlockHeader::V1(header_v1));
        assert_compact_golden(
            &block_header,
            "01018206040d08010101010101010101010101010101010101010101010101010101010101010165850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e725002a00000000000000000000000000000000000000000000000000000000000003e800000000000000000000000000000000000000000000000000000000000013880202020202020202020202020202020202020202020202020202020202020202018bcfe5680003030303030303030303030303030303030303030303030303030303030303030404040404040404040404040404040404040404040404040404040404040404050505050505050505050505050505050505050505050505050505050505050506060606060606060606060606060606060606060606060606060606060606060000000000000000000000000000000000000000000000000000000000000fa071030808080808080808080808080808080808080808080808080808080808080808010108aaaaaaaaaaaaaaaa08bbbbbbbbbbbbbbbb111111111111111111111111111111111111111100000000000000000000000000000000000000000000000000000000000186a02222222222222222222222222222222222222222018bcfe56be80123000120606060606060606060606060606060606060606060606060606060606060606001460900015050505050505050505050505050505050505050505050505050505050505050012051515151515151515151515151515151515151515151515151515151515151510c0707070707070707070707070707070707070707070707070707070707070707310909090909090909090909090909090909090909090909090909090909090909640a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c01200d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d02200e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e200f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f02c35002c3500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f423f",
        );
    }

    #[test]
    fn pinned_compact_golden_commitment_tx_metadata() {
        let commitment_meta =
            CompactCommitmentTxMetadata(CommitmentTransactionMetadata::with_included_height(123));
        assert_compact_golden(&commitment_meta, "01017b");
    }

    #[test]
    fn pinned_compact_golden_data_tx_metadata() {
        let data_meta = CompactDataTxMetadata(DataTransactionMetadata {
            included_height: Some(100),
            promoted_height: Some(105),
        });
        assert_compact_golden(&data_meta, "0301640169");
    }
}
