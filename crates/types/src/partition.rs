use serde::{Deserialize, Serialize};

use crate::partition_packing::PartitionPacking;
use crate::{DataLedger, H256, IrysAddress};

/// A H256 hash that uniquely identifies a partition
pub type PartitionHash = H256;

/// Temporary struct tracking partition assignments to miners - will be moved to database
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
}
