use serde::{Deserialize, Serialize};

#[cfg(any(test, feature = "test-utils"))]
use crate::DataLedger;
use crate::partition_packing::PartitionPacking;
use crate::{H256, IrysAddress};

/// A H256 hash that uniquely identifies a partition
pub type PartitionHash = H256;

/// One miner's assignment to one partition: the hash, the miner address, the
/// optional ledger slot, and the packing those bytes were created with.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone, Copy, Hash)]
pub struct PartitionAssignment {
    /// Hash of the partition
    pub partition_hash: PartitionHash,
    /// Address of the miner pledged to store it
    pub miner_address: IrysAddress,
    /// If assigned to a ledger, the ledger number
    pub ledger_id: Option<u32>,
    /// If assigned to a ledger, the index in the ledger
    pub slot_index: Option<usize>,
    /// Packing this assignment was created with. Fixed for the assignment's lifetime:
    /// the miner's packed bytes depend on it.
    pub packing: PartitionPacking,
}

/// The values entropy is a function of, apart from the chunk offset and the
/// chain id: partition hash, miner address and packing. Ledger and slot are
/// not part of it. Bytes packed for one identity are wrong for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntropyIdentity {
    pub partition_hash: PartitionHash,
    pub miner_address: IrysAddress,
    pub packing: PartitionPacking,
}

impl PartitionAssignment {
    /// The entropy identity this assignment's packed bytes belong to.
    pub fn entropy_identity(&self) -> EntropyIdentity {
        EntropyIdentity {
            partition_hash: self.partition_hash,
            miner_address: self.miner_address,
            packing: self.packing,
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl Default for PartitionAssignment {
    fn default() -> Self {
        Self {
            partition_hash: PartitionHash::zero(),
            miner_address: IrysAddress::ZERO,
            ledger_id: Some(DataLedger::Publish.into()),
            slot_index: Some(0),
            // Test placeholder, matching the other placeholder fields.
            packing: PartitionPacking::Sha256Matrix { iterations: 1 },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_assignment_json_round_trips_packing() {
        let assignment = PartitionAssignment {
            partition_hash: H256::repeat_byte(0x11),
            miner_address: IrysAddress::repeat_byte(0x22),
            ledger_id: None,
            slot_index: None,
            packing: PartitionPacking::Sha256Matrix {
                iterations: 66_000_000,
            },
        };
        let json = serde_json::to_string(&assignment).expect("serialize");
        let parsed: PartitionAssignment = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, assignment);
    }

    #[test]
    fn entropy_identity_is_hash_miner_and_packing() {
        let assignment = PartitionAssignment {
            partition_hash: H256::repeat_byte(0x11),
            miner_address: IrysAddress::repeat_byte(0x22),
            ledger_id: None,
            slot_index: None,
            packing: PartitionPacking::Sha256Matrix {
                iterations: 66_000_000,
            },
        };
        let identity = assignment.entropy_identity();
        assert_eq!(identity.partition_hash, assignment.partition_hash);
        assert_eq!(identity.miner_address, assignment.miner_address);
        assert_eq!(identity.packing, assignment.packing);

        let moved = PartitionAssignment {
            ledger_id: Some(1),
            slot_index: Some(4),
            ..assignment
        };
        assert_eq!(moved.entropy_identity(), identity);

        let repacked = PartitionAssignment {
            packing: PartitionPacking::Sha256Matrix { iterations: 1 },
            ..assignment
        };
        assert_ne!(repacked.entropy_identity(), identity);
    }
}
