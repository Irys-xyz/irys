use std::num::NonZeroU8;

use crate::IrysAddress;
use crate::config::GpuPackingBatchSize;
use crate::partition_packing::PackingFormatTag;
use serde::{Deserialize, Serialize};

use crate::{H256, PartitionChunkRange};

fn is_sha256_matrix(tag: &PackingFormatTag) -> bool {
    matches!(tag, PackingFormatTag::Sha256Matrix)
}

/// Chunks one remote `/pack` request may cover. The next span is a new request.
pub const REMOTE_PACK_WINDOW_CHUNKS: u32 = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemotePackingRequest {
    pub mining_address: IrysAddress,
    pub partition_hash: H256,
    pub chunk_range: PartitionChunkRange,
    pub chain_id: u64,
    pub chunk_size: u64,
    pub entropy_packing_iterations: u32,
    /// Left out when `sha256Matrix`. An old worker rejects unknown fields, and
    /// the iteration count already travels in `entropy_packing_iterations`.
    #[serde(default, skip_serializing_if = "is_sha256_matrix")]
    pub packing_format: PackingFormatTag,
}

#[cfg(test)]
mod tests {
    use super::RemotePackingRequest;
    use crate::partition_packing::PackingFormatTag;
    use crate::{
        H256, IrysAddress, PartitionChunkOffset, PartitionChunkRange, ii, partition_chunk_offset_ii,
    };
    use serde_json::json;

    fn sha256_matrix_request() -> RemotePackingRequest {
        RemotePackingRequest {
            mining_address: IrysAddress::ZERO,
            partition_hash: H256::zero(),
            chunk_range: PartitionChunkRange(partition_chunk_offset_ii!(0, 1)),
            chain_id: 1,
            chunk_size: 32,
            entropy_packing_iterations: 3,
            packing_format: PackingFormatTag::Sha256Matrix,
        }
    }

    /// A `sha256Matrix` request stays the old JSON. An old worker has
    /// `deny_unknown_fields` and would reject a new key. An absent key is
    /// `sha256Matrix`. An unknown tag is not a request.
    #[test]
    fn remote_request_omits_sha256_matrix_format() {
        let request = sha256_matrix_request();
        let value = serde_json::to_value(&request).expect("serialize");
        assert!(
            value.get("packing_format").is_none(),
            "sha256Matrix must omit packing_format, got {value}"
        );

        let mut without = value.clone();
        without
            .as_object_mut()
            .expect("object")
            .remove("packing_format");
        let parsed: RemotePackingRequest =
            serde_json::from_value(without).expect("JSON without packing_format");
        assert_eq!(parsed.packing_format, PackingFormatTag::Sha256Matrix);
        assert_eq!(parsed, request);

        let mut unknown = value;
        unknown
            .as_object_mut()
            .expect("object")
            .insert("packing_format".to_owned(), json!("vde"));
        assert!(serde_json::from_value::<RemotePackingRequest>(unknown).is_err());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackingWorkerConfig {
    pub bind_port: u16,
    pub bind_addr: String,

    /// Number of CPU threads to use for data packing operations
    pub cpu_packing_concurrency: u16,

    /// Chunks per GPU packing batch: a number, or `"auto"` to size batches from the GPU.
    pub gpu_packing_batch_size: GpuPackingBatchSize,

    /// Max pending requests
    pub max_pending: NonZeroU8,
}
