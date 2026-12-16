use irys_types::{
    ChunkDataPath, DataCommitment, DataRoot, H256, PartitionChunkOffset, RelativeChunkOffset,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Schema file for a RocksDB v1 index.
///
/// The layout stores placements, inline data proofs, chunk checksums in the
/// offset row, and `ChunkOffsetsByContentHash`. Any other `rocks/SCHEMA` text
/// is refused.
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

/// The `(data_root, prefix_hash)` a tx_path leaf folds from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TxLeafBinding {
    pub data_root: H256,
    pub prefix_hash: H256,
    /// Commitment of the tx's data: `data_root` and the tx's `data_size`
    /// under the consensus geometry. It keys the tx's [`DataRootInfos`] row.
    pub data_commitment: DataCommitment,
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
