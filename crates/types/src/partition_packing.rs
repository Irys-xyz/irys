use crate::ConsensusConfig;
use serde::{Deserialize, Serialize};

/// A partition's packing algorithm and its difficulty. Each format names its own
/// difficulty unit, so a value cannot be read in the wrong unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "camelCase")]
pub enum PartitionPacking {
    /// Today's algorithm: a sequential SHA-256 seed chain, then 2D (matrix) hash mixing.
    Sha256Matrix { iterations: u32 },
}

impl PartitionPacking {
    /// Packing for assignments created before Fission activation.
    pub fn legacy(config: &ConsensusConfig) -> Self {
        Self::Sha256Matrix {
            iterations: config.entropy_packing_iterations,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn partition_packing_json_is_internally_tagged() {
        let packing = PartitionPacking::Sha256Matrix {
            iterations: 66_000_000,
        };
        let value = serde_json::to_value(packing).expect("serialize");
        assert_eq!(
            value,
            json!({"format": "sha256Matrix", "iterations": 66000000})
        );
        let round_trip: PartitionPacking = serde_json::from_value(value).expect("round-trip");
        assert_eq!(round_trip, packing);
    }

    #[test]
    fn partition_packing_rejects_unknown_format() {
        let value = json!({"format": "vde", "layers": 264});
        assert!(serde_json::from_value::<PartitionPacking>(value).is_err());
    }

    #[test]
    fn legacy_uses_consensus_iterations() {
        let config = ConsensusConfig::testing();
        assert_eq!(
            PartitionPacking::legacy(&config),
            PartitionPacking::Sha256Matrix {
                iterations: ConsensusConfig::testing().entropy_packing_iterations,
            }
        );
    }
}
