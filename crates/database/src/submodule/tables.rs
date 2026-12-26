use irys_types::{
    ChunkDataPath, DataCommitment, DataRoot, H256, PartitionChunkOffset, RelativeChunkOffset,
};
use reth_codecs::Compact;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Schema file for a RocksDB v1 index.
///
/// The layout stores placements, inline data proofs, chunk checksums in the
/// offset row, and chunk-type intervals in `ChunkIntervals`. The legacy
/// `PendingBodyMigrations` and `ChunkOffsetsByContentHash` families are retired
/// (omitted on fresh stores and dropped on writable upgrade). Any other
/// `rocks/SCHEMA` text is refused.
///
/// The metadata row held the same text while placements were keyed by the
/// data root. The row is now [`SUBMODULE_SCHEMA_ROCKS_ROW`]. The file text
/// does not change: operator tooling reads it to tell a RocksDB v1 directory.
pub const SUBMODULE_SCHEMA_ROCKS_V1: &str = "irys-submodule-index rocksdb 1\n";

/// Metadata schema row of a RocksDB v1 index that keys placements by the
/// `data_commitment`.
///
/// Open stamps it over a [`SUBMODULE_SCHEMA_ROCKS_V1`] row when the index has
/// no data rows, and refuses that row when it has data rows. An older binary
/// refuses this row as an unrecognised layout.
// RocksDB is the only submodule engine this build opens, so the row is
// always part of the library. There is no `rocksdb` crate feature.
pub(crate) const SUBMODULE_SCHEMA_ROCKS_ROW: &str =
    "irys-submodule-index rocksdb 1 data-commitment-keys\n";

/// Error for an index whose data rows are keyed by the data root.
///
/// Those rows cannot be re-keyed by the `data_commitment` in place: the
/// index does not store the geometry, and the stored proofs are for the old
/// data tree. Entropy and packing state are kept; only data must be reset.
pub(crate) fn data_root_keyed_index(path: &std::path::Path) -> String {
    format!(
        "submodule index {} holds data rows keyed by the data root. This build keys data by the data commitment and cannot convert them. The network must reset: reset this storage module",
        path.display()
    )
}

/// RocksDB column family for a RocksDB v1 offset record.
///
/// The value is the versioned proof and checksum.
pub const CHUNK_META_BY_OFFSET_CF: &str = "ChunkMetaByOffset";

/// One message for every `rocks/` marker this build does not read.
///
/// The text names RocksDB v1 and the recovery (move the directory aside and
/// reset the storage module). It does not name any other layout.
pub fn unrecognised_rocks_layout(marker: &str) -> String {
    // Ansible (Irys-xyz/ansible) greps the irys binary for the sentence after
    // the layout marker. Keep that sentence in this one string literal.
    //   shared/canary_update.yml
    //   shared/submodule_index_rocksdb.yml
    //   shared/tasks/flip_and_restart.yml
    //   shared/tasks/submodule_index_reverify_if_moved.sh
    // tests/submodule_index_rocksdb_test.py checks the same sentence.
    format!(
        "unrecognised RocksDB index layout {marker:?}; this build reads RocksDB v1 only. If this directory came from a pre-release build, move it aside and convert from MDBX or reset the storage module"
    )
}

/// Decoded [`CHUNK_META_BY_OFFSET_CF`] value on RocksDB v1.
///
/// `crc` is `None` when the row does not carry a checksum. That is unknown,
/// not a stored zero. `proof` is `None` on an entropy checksum row. A data
/// chunk has both. Callers that ask "is a data chunk stored here" read
/// `proof`, not the key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OffsetMeta {
    pub crc: Option<u32>,
    pub proof: Option<ChunkDataPath>,
}

/// One packed-chunk index write. `proof` of `None` is an entropy checksum.
///
/// Both fields `None` deletes the row. A proof with no covering interval is
/// not stored, and its checksum is not stored either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedOffsetRow {
    pub offset: PartitionChunkOffset,
    pub crc: Option<u32>,
    pub proof: Option<ChunkDataPath>,
}

/// One tx placement as a reader sees it.
///
/// `start` and `end` are the clipped interval stored for this submodule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub data_root: DataRoot,
    /// Key of the placement's data: `data_root` and `data_size` under
    /// the consensus geometry.
    pub data_commitment: DataCommitment,
    pub tx_start_offset: RelativeChunkOffset,
    pub data_size: u64,
    pub ledger: Option<u32>,
    pub start: PartitionChunkOffset,
    pub end: PartitionChunkOffset,
    pub block_height: Option<u64>,
    pub tx_index: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
/// compound value, containing the data path and tx path hashes
/// `data_path_hash` is `sha256(proof)`. It is not chunk identity.
pub struct ChunkPathHashes {
    pub data_path_hash: Option<H256>,
    pub tx_path_hash: Option<H256>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
/// relative start offsets and data_size for each instance of a data_root in the submodule
pub struct DataRootInfos(pub Vec<DataRootInfo>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DataRootInfo {
    pub start_offset: RelativeChunkOffset,
    pub data_size: u64, // The data_size from the data transaction that paid to store the data_commitment at this start_offset
    /// Root of the data tree. The row key is the commitment of this root and
    /// `data_size`; the root is kept to build chunks for serving.
    pub data_root: DataRoot,
}

/// Inputs for the `tx_root` transaction entry. RocksDB uses the binding in the
/// registration batch and persists the placement, not the path or binding.
/// Mining rebuilds the proof from the consensus database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, Compact)]
pub struct TxLeafBinding {
    /// ID of the ledger that includes the transaction.
    pub ledger_id: u32,
    /// ID of the transaction that owns the data.
    pub tx_id: H256,
    /// Root of the transaction data tree.
    pub data_root: H256,
    /// Raw transaction size.
    pub data_size: u64,
    /// Size of the transaction prefix bytes.
    pub prefix_size: u64,
    /// Format of the transaction metadata.
    pub metadata_format: u8,
}

impl TxLeafBinding {
    /// Build a binding from a trusted header and its inclusion ledger.
    pub fn from_header(ledger_id: u32, header: &irys_types::DataTransactionHeader) -> Self {
        Self {
            ledger_id,
            tx_id: header.id,
            data_root: header.data_root.0,
            data_size: header.data_size,
            prefix_size: header.prefix_size,
            metadata_format: header.metadata_format,
        }
    }

    /// Build the tx-entry hash that is associated with the stored path.
    pub fn tx_entry_hash(&self, geometry: &irys_types::data_tree::Geometry) -> H256 {
        let commitment = self.data_commitment(geometry);
        irys_types::DataTransactionLedger::tx_entry_hash_fields(
            self.ledger_id,
            self.tx_id,
            commitment,
            self.data_size,
            self.prefix_size,
            self.metadata_format,
        )
    }

    /// Build the complete typed tx-root entry under one geometry.
    pub fn tx_root_entry(
        &self,
        geometry: &irys_types::data_tree::Geometry,
    ) -> irys_types::data_tree::TxRootEntry {
        let commitment = self.data_commitment(geometry);
        irys_types::data_tree::TxRootEntry {
            ledger_id: self.ledger_id,
            tx_id: self.tx_id.0,
            data_commitment: commitment.into(),
            data_size: self.data_size,
            prefix_size: self.prefix_size,
            metadata_format: self.metadata_format,
            chunk_size: geometry.chunk_size(),
        }
    }

    /// Derive the data commitment under the active consensus geometry.
    pub fn data_commitment(&self, geometry: &irys_types::data_tree::Geometry) -> DataCommitment {
        irys_types::data_tree::data_commitment(geometry, DataRoot(self.data_root), self.data_size)
    }

    /// Check the storage key and the `tx_root` wire-path shape for this binding.
    ///
    /// This check does not walk the path to a root. The path does not contain
    /// trusted directions. PoA validation gets the directions and the root from the
    /// block data.
    pub fn check_stored_path(
        &self,
        geometry: &irys_types::data_tree::Geometry,
        path_hash: H256,
        tx_path: &[u8],
    ) -> eyre::Result<()> {
        const TX_ROOT_STEP: usize = 32 + size_of::<u64>();
        eyre::ensure!(
            tx_path.len().is_multiple_of(TX_ROOT_STEP)
                && tx_path.len() <= irys_types::max_tx_path_len(),
            "stored tx_path length is not 40 bytes times 0 to 32 tx_root steps"
        );
        eyre::ensure!(
            crate::tx_path_derive::tx_path_hash(self.tx_entry_hash(geometry), tx_path) == path_hash,
            "stored tx_path key does not match its binding and bytes"
        );
        Ok(())
    }
}

impl PartialOrd for DataRootInfo {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Orders DataRootInfo by start_offset in ascending order, then by data_size,
/// then by data_root.
/// Includes every field so the order agrees with the derived `Eq`.
impl Ord for DataRootInfo {
    fn cmp(&self, other: &Self) -> Ordering {
        self.start_offset
            .cmp(&other.start_offset)
            .then(self.data_size.cmp(&other.data_size))
            .then(self.data_root.cmp(&other.data_root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tx_leaf_binding_compact_round_trip() {
        let binding = TxLeafBinding {
            ledger_id: 1,
            tx_id: H256::repeat_byte(2),
            data_root: H256::repeat_byte(3),
            data_size: 4,
            prefix_size: 6,
            metadata_format: 7,
        };
        let mut bytes = Vec::new();
        let len = binding.to_compact(&mut bytes);
        assert_eq!(len, bytes.len());
        let (decoded, rest) = TxLeafBinding::from_compact(&bytes, len);
        assert_eq!(decoded, binding);
        assert!(rest.is_empty());

        let geometry = &irys_types::data_tree::Geometry::TESTING;
        let tree =
            irys_types::data_tree::TxRootTree::<irys_types::data_tree::TxRootDomain>::from_entries(
                &[decoded.tx_root_entry(geometry)],
            )
            .expect("positive data size");
        let proof = tree.proof(0).expect("one-leaf proof");
        let path_hash =
            crate::tx_path_derive::tx_path_hash(decoded.tx_entry_hash(geometry), &proof);
        decoded
            .check_stored_path(geometry, path_hash, &proof)
            .expect("decoded binding matches its path");
        assert_eq!(4 + 32 + 32 + 8 + 8 + 1, 85);
    }

    /// Ansible greps the irys binary for this sentence. The formatted error
    /// must contain it as one contiguous literal.
    #[test]
    fn unrecognised_rocks_layout_keeps_the_ansible_sentence() {
        let message = unrecognised_rocks_layout("");
        assert_eq!(
            message,
            "unrecognised RocksDB index layout \"\"; this build reads RocksDB v1 only. If this directory came from a pre-release build, move it aside and convert from MDBX or reset the storage module"
        );
        assert!(
            unrecognised_rocks_layout("irys-submodule-index rocksdb 9\n")
                .contains("; this build reads RocksDB v1 only. If this directory came from a pre-release build, move it aside and convert from MDBX or reset the storage module"),
            "the sentence must follow the layout marker"
        );
    }

    #[test]
    fn data_root_info_order_breaks_start_offset_ties_by_data_size() {
        let info = |start_offset: i32, data_size: u64| DataRootInfo {
            start_offset: RelativeChunkOffset(start_offset),
            data_size,
            data_root: DataRoot::default(),
        };
        let mut infos = vec![info(5, 9), info(5, 3), info(2, 7), info(5, 9)];
        infos.sort_unstable();
        infos.dedup();
        assert_eq!(infos, vec![info(2, 7), info(5, 3), info(5, 9)]);
        assert_ne!(info(5, 3).cmp(&info(5, 9)), Ordering::Equal);
    }
}
