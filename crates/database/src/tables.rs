use crate::db_cache::{
    CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
    CachedIngressChunkRootKey,
};
use crate::metadata::MetadataKey;
use alloy_primitives::B512;
use irys_types::ingress::{CachedIngressProof, IngressProofV2};
use irys_types::{
    Base64, BlockHeight, DataLedger, IrysAddress, IrysPeerId, LedgerIndexItem, PeerListItemInner,
};
use irys_types::{
    ChunkKey, CommitmentTransactionMetadata, DataCommitment, DataTransactionMetadata, H256,
    decode_address,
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

pub use crate::row_value::{CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};

add_wrapper_struct!((PeerListItemInner, CompactPeerListItem));
add_wrapper_struct!((Base64, CompactBase64));
add_wrapper_struct!((CommitmentTransactionMetadata, CompactCommitmentTxMetadata));
add_wrapper_struct!((DataTransactionMetadata, CompactDataTxMetadata));
add_wrapper_struct!((CachedIngressProof, CompactCachedIngressProof));

/// Fixed on-disk byte length of [`CompactLedgerIndexItem`]:
/// `[4B ledger_id BE] || [8B total_chunks BE] || [32B tx_root]`.
pub const LEDGER_INDEX_ITEM_ENCODED_LEN: usize = 4 + 8 + 32;

/// Fixed-prefix wrapper for [`LedgerIndexItem`] stored in `IrysBlockIndexItems`.
///
/// MDBX `DupSort` compares the leading bytes of each value against the `DataLedger`
/// subkey (`4B ledger_id BE`). Placing `ledger_id` first in big-endian makes
/// `seek_by_key_subkey(height, ledger)` O(1), orders ledgers canonically by
/// protocol ID, and avoids `#[derive(Compact)]`'s enum-declaration-index fragility.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CompactLedgerIndexItem(pub LedgerIndexItem);

impl From<LedgerIndexItem> for CompactLedgerIndexItem {
    fn from(value: LedgerIndexItem) -> Self {
        Self(value)
    }
}

impl From<CompactLedgerIndexItem> for LedgerIndexItem {
    fn from(value: CompactLedgerIndexItem) -> Self {
        value.0
    }
}

impl std::ops::Deref for CompactLedgerIndexItem {
    type Target = LedgerIndexItem;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Compress for CompactLedgerIndexItem {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        buf.put_slice(&self.0.ledger.encode());
        buf.put_slice(&self.0.total_chunks.to_be_bytes());
        buf.put_slice(self.0.tx_root.as_bytes());
    }
}

impl Decompress for CompactLedgerIndexItem {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        if value.len() != LEDGER_INDEX_ITEM_ENCODED_LEN {
            tracing::error!(
                table_value_type = "CompactLedgerIndexItem",
                buffer_len = value.len(),
                expected = LEDGER_INDEX_ITEM_ENCODED_LEN,
                "malformed table row"
            );
            return Err(DatabaseError::Decode);
        }
        let ledger = DataLedger::decode(&value[0..4])?;
        let total_chunks =
            u64::from_be_bytes(value[4..12].try_into().map_err(|_| DatabaseError::Decode)?);
        let tx_root = H256::from_slice(&value[12..44]);
        Ok(Self(LedgerIndexItem {
            total_chunks,
            tx_root,
            ledger,
        }))
    }
}

impl_compression_for_compact!(CompactPeerListItem, CachedIngressChunkRoot, CompactBase64);

/// Selector byte plus the flag bytes the header codec reads before any field.
#[cfg(test)]
fn block_header_min_compact_len() -> usize {
    1 + irys_types::IrysBlockHeaderV1::bitflag_encoded_bytes()
}

/// Byte offset of `IngressProof`'s version byte: after the 24-byte dupsort subkey
/// (`CachedIngressProof` has no flag header).
const CACHED_INGRESS_PROOF_VARIANT_OFFSET: usize = 24;
/// `IngressProof`'s manual `Compact` impl writes `self.version()` (`2` for `V2`).
const INGRESS_PROOF_V2_COMPACT_VARIANT: u8 = 2;

impl Compress for CompactCachedIngressProof {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let _ = Compact::to_compact(self, buf);
    }
}

impl Decompress for CompactCachedIngressProof {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let decode = || -> Result<Self, &'static str> {
            let (prefix, rest) = value
                .split_at_checked(CACHED_INGRESS_PROOF_VARIANT_OFFSET)
                .ok_or("truncated ingress proof prefix")?;
            let address = IrysAddress::from_slice(&prefix[..20]);
            let prefix_chunk_start =
                u32::from_be_bytes(prefix[20..24].try_into().map_err(|_| "prefix width")?);
            let (&variant, body) = rest
                .split_first()
                .ok_or("missing ingress proof variant byte")?;
            if variant != INGRESS_PROOF_V2_COMPACT_VARIANT {
                return Err("unsupported ingress proof variant");
            }
            let proof = IngressProofV2::decode_compact_checked(body)?;
            if prefix_chunk_start != proof.chunk_start {
                return Err("ingress proof prefix chunk_start disagrees with body");
            }
            Ok(Self(CachedIngressProof {
                address,
                proof: irys_types::IngressProof::V2(proof),
            }))
        };
        decode().map_err(|reason| {
            tracing::error!(
                table_value_type = "CompactCachedIngressProof",
                buffer_len = value.len(),
                %reason,
                "malformed table row"
            );
            DatabaseError::Decode
        })
    }
}

impl Compress for CompactCommitmentTxMetadata {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let _ = Compact::to_compact(self, buf);
    }
}

impl Decompress for CompactCommitmentTxMetadata {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let decode = || -> crate::compact_row::error::RowResult<Self> {
            let mut r = crate::compact_row::io::Reader::new(value);
            let mut flags = r.flags(1)?;
            let has_included = flags.take(1) != 0;
            flags.expect_clear()?;
            let included_height = r.opt_u64(has_included, true)?;
            r.finish()?;
            Ok(Self(CommitmentTransactionMetadata { included_height }))
        };
        decode().map_err(|reason| {
            tracing::error!(
                table_value_type = "CompactCommitmentTxMetadata",
                buffer_len = value.len(),
                %reason,
                "malformed table row"
            );
            DatabaseError::Decode
        })
    }
}

impl Compress for CompactDataTxMetadata {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let _ = Compact::to_compact(self, buf);
    }
}

impl Decompress for CompactDataTxMetadata {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let decode = || -> crate::compact_row::error::RowResult<Self> {
            let mut r = crate::compact_row::io::Reader::new(value);
            let mut flags = r.flags(1)?;
            let has_included = flags.take(1) != 0;
            let has_promoted = flags.take(1) != 0;
            flags.expect_clear()?;
            let included_height = r.opt_u64(has_included, true)?;
            let promoted_height = r.opt_u64(has_promoted, true)?;
            r.finish()?;
            Ok(Self(DataTransactionMetadata {
                included_height,
                promoted_height,
            }))
        };
        decode().map_err(|reason| {
            tracing::error!(
                table_value_type = "CompactDataTxMetadata",
                buffer_len = value.len(),
                %reason,
                "malformed table row"
            );
            DatabaseError::Decode
        })
    }
}

// `Base64` is a raw byte string, so every buffer (including an empty one) is a valid row.
impl CompactRowCheck for CompactBase64 {}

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

    /// Hashed `tx_root` leaves of each migrated block, for transaction receipts.
    /// Keyed by block hash, so a row stays correct when its block is orphaned.
    /// Derived data: blocks that were not migrated by this node can have no row.
    table IrysTxRootLeaves {
        type Key = H256;
        type Value = Vec<u8>;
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
    IrysPoAChunks, IrysTxRootLeaves, Metadata, MigratedBlockHashes, PeerListItems,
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
    IrysTxRootLeaves,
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
        assert_eq!(IrysTxRootLeaves::NAME, "IrysTxRootLeaves");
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
    assert_impl_all!(IrysTxRootLeaves: ConsensusTable);
    assert_not_impl_any!(IrysTxRootLeaves: CacheTable);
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
    use irys_types::{
        CommitmentTransaction, CommitmentTransactionV1, IrysBlockHeader, IrysBlockHeaderV1,
        Versioned as _,
    };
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
    #[case::cached_ingress_chunk_root(row_case(CachedIngressChunkRoot { tx_offset: 7.into(), signer_chunk_root: H256::repeat_byte(1) }, 36, None))]
    #[case::cached_chunk_index_entry(row_case(CachedChunkIndexEntry::default(), 5, None))]
    #[case::cached_data_root(row_case(CachedDataRoot::default(), 2, Some(0)))]
    #[case::cached_chunk(row_case(CachedChunk::default(), 37, None))]
    #[case::peer_list_item(row_case(CompactPeerListItem::default(), 4, None))]
    #[case::base64(row_case(CompactBase64::default(), 0, None))]
    #[case::ledger_index_item(row_case(
        CompactLedgerIndexItem::default(),
        LEDGER_INDEX_ITEM_ENCODED_LEN,
        Some(3)
    ))]
    #[case::commitment_metadata(row_case(CompactCommitmentTxMetadata::default(), 1, None))]
    #[case::data_metadata(row_case(CompactDataTxMetadata::default(), 1, None))]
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
        assert_round_trip(CachedIngressChunkRoot {
            tx_offset: 7.into(),
            signer_chunk_root: H256::repeat_byte(1),
        });
        assert_round_trip(CachedChunkIndexEntry::default());
        assert_round_trip(CachedDataRoot::default());
        assert_round_trip(CachedChunk::default());
        assert_round_trip(CompactPeerListItem::default());
        assert_round_trip(CompactBase64::default());
        assert_round_trip(CompactLedgerIndexItem::default());
        assert_round_trip(CompactCommitmentTxMetadata::default());
        assert_round_trip(CompactCommitmentTxMetadata(CommitmentTransactionMetadata {
            included_height: Some(42),
        }));
        assert_round_trip(CompactDataTxMetadata::default());
        assert_round_trip(CompactDataTxMetadata(DataTransactionMetadata {
            included_height: Some(10),
            promoted_height: Some(25),
        }));
        assert_round_trip(CachedChunk {
            data_commitment: DataCommitment(H256::repeat_byte(3)),
            tx_offset: 9.into(),
            chunk: Some(Base64(vec![1, 2, 3, 4])),
            data_path: Base64(vec![5, 6, 7]),
        });
        assert_round_trip(H256::repeat_byte(1));
    }

    #[test]
    fn f7_f8_d2_panic_free_decoders_and_prefix_validation() {
        use reth_db::table::Decode as _;

        // F7: CommitmentTransactionMetadata / DataTransactionMetadata with [0x01] (present bit, missing varint).
        assert!(matches!(
            CompactCommitmentTxMetadata::decompress(&[0x01]),
            Err(DatabaseError::Decode)
        ));
        assert!(matches!(
            CompactDataTxMetadata::decompress(&[0x01]),
            Err(DatabaseError::Decode)
        ));
        assert!(matches!(
            CompactDataTxMetadata::decompress(&[0x02]),
            Err(DatabaseError::Decode)
        ));
        assert!(matches!(
            CompactDataTxMetadata::decompress(&[0x03]),
            Err(DatabaseError::Decode)
        ));
        // Trailing byte rejected.
        let mut meta_extra = CompactCommitmentTxMetadata::default().compress();
        meta_extra.push(0);
        assert!(matches!(
            CompactCommitmentTxMetadata::decompress(&meta_extra),
            Err(DatabaseError::Decode)
        ));

        // F7: CachedChunk default 37-byte encoding with byte 0 changed to 1 (missing optional body varint).
        let mut bad_chunk = CachedChunk::default().compress();
        assert_eq!(bad_chunk.len(), 37);
        bad_chunk[0] = 1;
        assert!(matches!(
            CachedChunk::decompress(&bad_chunk),
            Err(DatabaseError::Decode)
        ));
        // Oversized optional body length varint is rejected without panicking.
        bad_chunk.extend_from_slice(&[0x80, 0x80, 0x01]);
        assert!(matches!(
            CachedChunk::decompress(&bad_chunk),
            Err(DatabaseError::Decode)
        ));
        // Every prefix truncation of a populated CachedChunk is panic-free.
        let populated_chunk = CachedChunk {
            data_commitment: DataCommitment(H256::repeat_byte(0xAA)),
            tx_offset: 3.into(),
            chunk: Some(Base64(vec![10, 20, 30, 40])),
            data_path: Base64(vec![50, 60]),
        }
        .compress();
        for len in 0..populated_chunk.len() {
            let _ = CachedChunk::decompress(&populated_chunk[..len]);
        }

        // F7: CachedChunksIndex 5 zero bytes and every truncation / trailing byte.
        assert!(matches!(
            CachedChunkIndexEntry::decompress(&[0_u8; 5]),
            Err(DatabaseError::Decode)
        ));
        let valid_idx = CachedChunkIndexEntry::default().compress();
        for len in 0..valid_idx.len() {
            assert!(
                matches!(
                    CachedChunkIndexEntry::decompress(&valid_idx[..len]),
                    Err(DatabaseError::Decode)
                ),
                "truncation to {len} must fail"
            );
        }
        let mut idx_extra = valid_idx;
        idx_extra.push(0);
        assert!(matches!(
            CachedChunkIndexEntry::decompress(&idx_extra),
            Err(DatabaseError::Decode)
        ));

        // F7: IngressProofs 28-byte prefix (and all truncations) + standalone IngressProofV2.
        let valid_proof = CompactCachedIngressProof::default().compress();
        assert_eq!(valid_proof.len(), 220);
        assert!(matches!(
            CompactCachedIngressProof::decompress(&valid_proof[..28]),
            Err(DatabaseError::Decode)
        ));
        for len in 0..valid_proof.len() {
            assert!(
                matches!(
                    CompactCachedIngressProof::decompress(&valid_proof[..len]),
                    Err(DatabaseError::Decode)
                ),
                "ingress proof truncation to {len} must fail"
            );
        }
        let mut proof_extra = valid_proof.clone();
        proof_extra.push(0);
        assert!(matches!(
            CompactCachedIngressProof::decompress(&proof_extra),
            Err(DatabaseError::Decode)
        ));
        let valid_v2 = IngressProofV2::default().compress();
        assert!(matches!(
            IngressProofV2::decompress(&valid_v2[..3]),
            Err(DatabaseError::Decode)
        ));

        // F8: Mismatched prefix chunk_start (byte 23 changed 0 -> 1) vs body chunk_start (0).
        let mut mismatched = valid_proof;
        assert_eq!(mismatched[23], 0);
        mismatched[23] = 1;
        assert!(matches!(
            CompactCachedIngressProof::decompress(&mismatched),
            Err(DatabaseError::Decode)
        ));

        // F7: PeerListItems 19-byte key returns Decode error instead of panicking.
        assert!(matches!(
            IrysPeerId::decode(&[0_u8; 19]),
            Err(DatabaseError::Decode)
        ));
        assert!(matches!(
            IrysPeerId::decode(&[0_u8; 21]),
            Err(DatabaseError::Decode)
        ));

        // D2: H256 and CachedIngressChunkRoot reject trailing bytes.
        assert!(matches!(
            H256::decompress(&[0_u8; 33]),
            Err(DatabaseError::Decode)
        ));
        assert!(matches!(
            CachedIngressChunkRoot::decompress(&[0_u8; 37]),
            Err(DatabaseError::Decode)
        ));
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
        assert_eq!(ledger_row.len(), LEDGER_INDEX_ITEM_ENCODED_LEN);
    }

    /// A version 2 row shorter than the fixed fields is a decode error.
    /// The flag header alone used to pass the length check and panic in the signature read.
    #[test]
    fn version_two_header_shorter_than_the_fixed_fields_is_a_decode_error() {
        let header = IrysBlockHeader::V2(IrysBlockHeaderV1::default());
        let row = CompactIrysBlockHeader::for_key(header, H256::zero())
            .expect("default hash is the zero key")
            .compress();
        assert_eq!(row[0], 0x82);
        assert!(CompactIrysBlockHeader::decompress(&row).is_ok());

        let flag_min = 1 + IrysBlockHeaderV1::bitflag_encoded_bytes();
        assert!(flag_min < row.len());
        assert!(
            CompactIrysBlockHeader::decompress(&row[..flag_min]).is_err(),
            "the flag header is not a header"
        );
        assert!(
            CompactIrysBlockHeader::decompress(&row[..row.len() - 1]).is_err(),
            "one byte under a well-formed header is a decode error"
        );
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
        let row = CompactCommitment::for_key(value, H256::zero())
            .expect("default id is the zero key")
            .compress();
        assert_eq!(row[0], CommitmentTransactionV1::VERSION | 0x80);
        let decoded = CompactCommitment::decompress(&row)
            .expect("V1 row decodes")
            .into_value(H256::zero())
            .expect("bind");
        assert!(matches!(decoded, CommitmentTransaction::V1(_)));
        assert_eq!(
            CompactCommitment::for_key(decoded, H256::zero())
                .expect("key")
                .compress(),
            row
        );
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
        BoundedFee, CommitmentTransaction, CommitmentTransactionV1, CommitmentTransactionV2,
        CommitmentTypeV1, CommitmentTypeV2, CommitmentV1WithMetadata, CommitmentV2WithMetadata,
        DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
        IrysBlockHeader, IrysBlockHeaderV1, IrysSignature, Signature, U256, UnixTimestampMs,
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

    fn assert_row_golden<T>(value: &T, expected_hex: &str)
    where
        T: Compress<Compressed = Vec<u8>> + Decompress + Clone + fmt::Debug,
    {
        let compressed = value.clone().compress();
        assert_eq!(hex::encode(&compressed), expected_hex);
        let decompressed = T::decompress(&compressed).expect("golden vector must decompress");
        assert_eq!(decompressed.clone().compress(), compressed);
        assert_eq!(format!("{decompressed:?}"), format!("{value:?}"));
    }

    fn assert_keyed_row_golden<T, V>(
        canonical: &V,
        key: H256,
        for_key: fn(V, H256) -> Result<T, DatabaseError>,
        into_value: fn(T, H256) -> Result<V, DatabaseError>,
        expected_hex: &str,
    ) where
        T: Compress<Compressed = Vec<u8>> + Decompress,
        V: Clone + fmt::Debug,
    {
        let row = for_key(canonical.clone(), key).expect("key must match canonical value");
        let compressed = row.compress();
        assert_eq!(hex::encode(&compressed), expected_hex);

        let decompressed = T::decompress(&compressed).expect("golden vector must decompress");
        let decoded = into_value(decompressed, key).expect("decompressed row must bind key");
        assert_eq!(format!("{decoded:?}"), format!("{canonical:?}"));

        let re_encoded = for_key(decoded, key)
            .expect("decoded value must re-bind key")
            .compress();
        assert_eq!(re_encoded, compressed);
    }

    /// Pin exact MDBX table value byte layouts for core consensus types.
    /// Any encoding or bitflag layout drift will fail these vectors.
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
        let key = header_v1.block_hash;
        let block_header = IrysBlockHeader::V1(header_v1);
        assert_keyed_row_golden(
            &block_header,
            key,
            CompactIrysBlockHeader::for_key,
            CompactIrysBlockHeader::into_value,
            "8121084618cc0065850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e725002a03e813880202020202020202020202020202020202020202020202020202020202020202018bcfe5680003030303030303030303030303030303030303030303030303030303030303030404040404040404040404040404040404040404040404040404040404040404050505050505050505050505050505050505050505050505050505050505050506060606060606060606060606060606060606060606060606060606060606060fa000000000000000000000000000000000000000000000000000000000000000000011111111111111111111111111111111111111110186a02222222222222222222222222222222222222222018bcfe56be800000707070707070707070707070707070707070707070707070707070707070707000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f423f",
        );
    }

    #[test]
    fn pinned_compact_golden_data_tx_header() {
        let sig = IrysSignature::new(Signature::test_signature());
        let tx_v1 = DataTransactionHeaderV1 {
            id: H256::repeat_byte(0x10),
            anchor: H256::repeat_byte(0x11),
            signer: IrysAddress::from([0x12_u8; 20]),
            data_root: irys_types::DataRoot(H256::repeat_byte(0x13)),
            data_size: 262_144,
            prefix_size: 64,
            term_fee: BoundedFee::from(12_345_u64),
            ledger_id: 1,
            chain_id: 1270,
            signature: sig,
            ..Default::default()
        };
        let key = tx_v1.id;
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: tx_v1,
            metadata: DataTransactionMetadata::default(),
        });
        assert_keyed_row_golden(
            &tx_header,
            key,
            CompactTxHeader::for_key,
            CompactTxHeader::into_value,
            "81131100111111111111111111111111111111111111111111111111111111111111111112121212121212121212121212121212121212121313131313131313131313131313131313131313131313131313131313131313040000400230390104f665850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e72500",
        );
    }

    #[test]
    fn pinned_compact_golden_commitment_v1() {
        let sig = IrysSignature::new(Signature::test_signature());
        let commitment_v1 = CommitmentTransaction::V1(CommitmentV1WithMetadata {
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
        });
        let key = commitment_v1.id();
        assert_keyed_row_golden(
            &commitment_v1,
            key,
            CompactCommitment::for_key,
            CompactCommitment::into_value,
            "812202212121212121212121212121212121212121212121212121212121212121212122222222222222222222222222222222222222220104f601f44e2065850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e72500",
        );
    }

    #[test]
    fn pinned_compact_golden_commitment_v2() {
        let sig = IrysSignature::new(Signature::test_signature());
        let commitment_v2 = CommitmentTransaction::V2(CommitmentV2WithMetadata {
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
        });
        let key = commitment_v2.id();
        assert_keyed_row_golden(
            &commitment_v2,
            key,
            CompactCommitment::for_key,
            CompactCommitment::into_value,
            "8222023131313131313131313131313131313131313131313131313131313131313131323232323232323232323232323232323232323202030000000000000004f602ee03b665850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e72500",
        );
    }

    #[test]
    fn pinned_compact_golden_ledger_index_item() {
        let ledger_item = CompactLedgerIndexItem(LedgerIndexItem {
            total_chunks: 1_024,
            tx_root: H256::repeat_byte(0x40),
            ledger: DataLedger::Publish,
        });
        assert_row_golden(
            &ledger_item,
            "0000000000000000000004004040404040404040404040404040404040404040404040404040404040404040",
        );
    }

    /// `DataLedger::OneYear` encodes its protocol ID (`10 = 0x0000000a`) as the
    /// 4-byte BE DupSort prefix, independent of enum declaration order.
    #[test]
    fn pinned_compact_golden_ledger_index_item_one_year() {
        let ledger_item = CompactLedgerIndexItem(LedgerIndexItem {
            total_chunks: 2_048,
            tx_root: H256::repeat_byte(0x41),
            ledger: DataLedger::OneYear,
        });
        assert_row_golden(
            &ledger_item,
            "0000000a00000000000008004141414141414141414141414141414141414141414141414141414141414141",
        );
    }

    #[test]
    fn pinned_compact_golden_data_tx_header_publish_with_perm_fee() {
        let sig = IrysSignature::new(Signature::test_signature());
        let tx_v1 = DataTransactionHeaderV1 {
            id: H256::repeat_byte(0x15),
            anchor: H256::repeat_byte(0x16),
            signer: IrysAddress::from([0x17_u8; 20]),
            data_root: irys_types::DataRoot(H256::repeat_byte(0x18)),
            data_size: 524_288,
            prefix_size: 128,
            term_fee: BoundedFee::from(12_345_u64),
            perm_fee: Some(BoundedFee::from(54_321_u64)),
            ledger_id: 0,
            chain_id: 1270,
            signature: sig,
            ..Default::default()
        };
        let key = tx_v1.id;
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: tx_v1,
            metadata: DataTransactionMetadata::default(),
        });
        assert_keyed_row_golden(
            &tx_header,
            key,
            CompactTxHeader::for_key,
            CompactTxHeader::into_value,
            "811310011616161616161616161616161616161616161616161616161616161616161616171717171717171717171717171717171717171718181818181818181818181818181818181818181818181818181818181818180800008002303904f665850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e7250002d431",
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
        let key = header_v1.block_hash;
        let block_header = IrysBlockHeader::V1(header_v1);
        assert_keyed_row_golden(
            &block_header,
            key,
            CompactIrysBlockHeader::for_key,
            CompactIrysBlockHeader::into_value,
            "8121084618cc0065850590ca7fbeb19d0ba1b2494bad8c5282a5c28429706e78f5452857fc0c84d1b6c5e0ee942b497d8733f262050e1385b6f6bb189bb0958d1698eb9c10e725002a03e813880202020202020202020202020202020202020202020202020202020202020202018bcfe5680003030303030303030303030303030303030303030303030303030303030303030404040404040404040404040404040404040404040404040404040404040404050505050505050505050505050505050505050505050505050505050505050506060606060606060606060606060606060606060606060606060606060606060fa071030808080808080808080808080808080808080808080808080808080808080808010108aaaaaaaaaaaaaaaa08bbbbbbbbbbbbbbbb11111111111111111111111111111111111111110186a02222222222222222222222222222222222222222018bcfe56be8012200016060606060606060606060606060606060606060606060606060606060606060014509000150505050505050505050505050505050505050505050505050505050505050500151515151515151515151515151515151515151515151515151515151515151510c0707070707070707070707070707070707070707070707070707070707070707310909090909090909090909090909090909090909090909090909090909090909640a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c010d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d020e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f02c35002c35000000f423f",
        );
    }

    #[test]
    fn pinned_compact_golden_commitment_tx_metadata() {
        let commitment_meta = CompactCommitmentTxMetadata(CommitmentTransactionMetadata {
            included_height: Some(123),
        });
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
