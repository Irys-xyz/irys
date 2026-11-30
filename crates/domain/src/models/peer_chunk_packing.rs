use crate::EpochSnapshot;
use irys_types::{
    IrysAddress, PackedChunk, partition::PartitionHash, partition_packing::PartitionPacking,
};
use thiserror::Error;

/// Unpack cost scales with the claimed iterations, so a receiver bounds its
/// work to configurations the chain assigned.
pub fn check_peer_chunk_packing(
    chunk: &PackedChunk,
    epoch_snapshot: &EpochSnapshot,
) -> Result<(), PeerChunkPackingError> {
    let Some(assignment) = epoch_snapshot
        .partition_assignments
        .get_assignment(chunk.partition_hash)
    else {
        return Err(PeerChunkPackingError::UnknownPartition {
            partition_hash: chunk.partition_hash,
        });
    };
    if chunk.packing_address != assignment.miner_address {
        return Err(PeerChunkPackingError::PackingAddressMismatch {
            expected: assignment.miner_address,
            got: chunk.packing_address,
        });
    }
    if chunk.packing != assignment.packing {
        return Err(PeerChunkPackingError::PackingMismatch {
            expected: assignment.packing,
            got: chunk.packing,
        });
    }
    Ok(())
}

/// The peer chunk's partition, packing address, or packing is not the
/// assignment in the receiver's epoch snapshot.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PeerChunkPackingError {
    /// `partition_hash` is not a data or capacity assignment.
    #[error("partition {partition_hash} has no assignment")]
    UnknownPartition { partition_hash: PartitionHash },
    /// `packing_address` is not the assignment's miner.
    #[error("packing address {got} does not match assignment miner {expected}")]
    PackingAddressMismatch {
        expected: IrysAddress,
        got: IrysAddress,
    },
    /// The chunk's packing is not the assignment's packing.
    #[error("chunk packing {got:?} does not match assignment packing {expected:?}")]
    PackingMismatch {
        expected: PartitionPacking,
        got: PartitionPacking,
    },
}

#[cfg(test)]
mod tests {
    use super::{PeerChunkPackingError, check_peer_chunk_packing};
    use crate::EpochSnapshot;
    use irys_types::{
        H256, IrysAddress, PackedChunk, partition::PartitionAssignment,
        partition_packing::PartitionPacking,
    };

    /// One assignment: miner A, `Sha256Matrix { iterations: 3 }`.
    fn assigned_snapshot() -> (EpochSnapshot, PackedChunk) {
        let miner_a = IrysAddress::repeat_byte(0xA1);
        let partition_hash = H256::repeat_byte(0x11);
        let packing = PartitionPacking::Sha256Matrix { iterations: 3 };
        let mut snapshot = EpochSnapshot::default();
        // Capacity, so a data-map-only lookup cannot pass. `get_assignment`
        // reads both maps.
        snapshot.partition_assignments.capacity_partitions.insert(
            partition_hash,
            PartitionAssignment {
                partition_hash,
                miner_address: miner_a,
                ledger_id: None,
                slot_index: None,
                packing,
            },
        );
        let chunk = PackedChunk {
            packing_address: miner_a,
            partition_hash,
            packing,
            ..PackedChunk::default()
        };
        (snapshot, chunk)
    }

    #[test]
    fn matching_chunk_passes() {
        let (snapshot, chunk) = assigned_snapshot();
        assert_eq!(check_peer_chunk_packing(&chunk, &snapshot), Ok(()));
    }

    #[test]
    fn unknown_partition_is_rejected() {
        let (snapshot, mut chunk) = assigned_snapshot();
        chunk.partition_hash = H256::repeat_byte(0x22);
        assert_eq!(
            check_peer_chunk_packing(&chunk, &snapshot),
            Err(PeerChunkPackingError::UnknownPartition {
                partition_hash: chunk.partition_hash,
            })
        );
    }

    #[test]
    fn wrong_packing_address_is_rejected() {
        let (snapshot, mut chunk) = assigned_snapshot();
        let expected = chunk.packing_address;
        chunk.packing_address = IrysAddress::repeat_byte(0xB2);
        assert_eq!(
            check_peer_chunk_packing(&chunk, &snapshot),
            Err(PeerChunkPackingError::PackingAddressMismatch {
                expected,
                got: chunk.packing_address,
            })
        );
    }

    #[test]
    fn wrong_iterations_is_rejected() {
        let (snapshot, mut chunk) = assigned_snapshot();
        let expected = chunk.packing;
        chunk.packing = PartitionPacking::Sha256Matrix { iterations: 4 };
        assert_eq!(
            check_peer_chunk_packing(&chunk, &snapshot),
            Err(PeerChunkPackingError::PackingMismatch {
                expected,
                got: chunk.packing,
            })
        );
    }
}
