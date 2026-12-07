use irys_types::{DataTreeRoot, TxChunkOffset, serialization::Base64};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnpackedChunk {
    #[serde(rename = "dataRoot")]
    pub data_tree_root: DataTreeRoot,
    #[serde(with = "irys_types::string_u64")]
    pub data_size: u64,
    pub data_path: Base64,
    pub bytes: Base64,
    pub tx_offset: TxChunkOffset,
}

super::impl_mirror_from!(irys_types::UnpackedChunk => UnpackedChunk {
    data_tree_root, data_size, data_path, bytes, tx_offset,
});

impl From<std::sync::Arc<irys_types::UnpackedChunk>> for UnpackedChunk {
    fn from(arc: std::sync::Arc<irys_types::UnpackedChunk>) -> Self {
        std::sync::Arc::unwrap_or_clone(arc).into()
    }
}

/// "I hold this chunk and this proof."
/// A node sends this when it advertises a cached chunk.
/// It can rebroadcast after gossip or data sync, or read the cache metadata.
/// It is also the body of a chunk-fetch request.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChunkAnnouncement {
    #[serde(rename = "dataRoot")]
    pub data_tree_root: DataTreeRoot,
    #[serde(with = "irys_types::string_u64")]
    pub data_size: u64,
    pub tx_offset: TxChunkOffset,
    pub chunk_path_hash: irys_types::ChunkPathHash,
}

impl From<&irys_types::UnpackedChunk> for ChunkAnnouncement {
    fn from(chunk: &irys_types::UnpackedChunk) -> Self {
        Self {
            data_tree_root: chunk.data_tree_root,
            data_size: chunk.data_size,
            tx_offset: chunk.tx_offset,
            chunk_path_hash: chunk.chunk_path_hash(),
        }
    }
}

impl From<irys_types::v2::ChunkAnnouncement> for ChunkAnnouncement {
    fn from(announcement: irys_types::v2::ChunkAnnouncement) -> Self {
        Self {
            data_tree_root: announcement.data_tree_root,
            data_size: announcement.data_size,
            tx_offset: announcement.tx_offset,
            chunk_path_hash: announcement.chunk_path_hash,
        }
    }
}
