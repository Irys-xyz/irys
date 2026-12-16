use crate::ConsensusConfig;
use serde::{Deserialize, Serialize};

/// Flat format tag shared by a packed chunk and a remote packing request.
/// Absent on the wire reads as [`PackingFormatTag::Sha256Matrix`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PackingFormatTag {
    #[default]
    Sha256Matrix,
}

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
    ///
    /// The count is `ConsensusConfig.entropy_packing_iterations`. Epoch replay
    /// stamps pre-Fission partitions with it, and a storage-module file with
    /// no recorded count is backfilled from it. Do not change that field on a
    /// live chain: packed bytes and historical PoA depend on it.
    pub fn legacy(config: &ConsensusConfig) -> Self {
        Self::Sha256Matrix {
            iterations: config.entropy_packing_iterations,
        }
    }

    /// Tag written beside the difficulty on a flat wire.
    pub fn format_tag(&self) -> PackingFormatTag {
        match self {
            Self::Sha256Matrix { .. } => PackingFormatTag::Sha256Matrix,
        }
    }

    /// Rebuilds packing from the flat wire tag and difficulty.
    /// `None` when `difficulty` is 0: a chunk with no iterations is not valid.
    pub fn from_flat(tag: PackingFormatTag, difficulty: u32) -> Option<Self> {
        if difficulty == 0 {
            return None;
        }
        match tag {
            PackingFormatTag::Sha256Matrix => Some(Self::Sha256Matrix {
                iterations: difficulty,
            }),
        }
    }

    /// Difficulty of this packing. The inverse of [`Self::from_flat`].
    pub fn iterations(&self) -> u32 {
        match self {
            Self::Sha256Matrix { iterations } => *iterations,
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
    fn iterations_is_the_flat_difficulty() {
        let packing = PartitionPacking::from_flat(PackingFormatTag::Sha256Matrix, 66_000_000)
            .expect("non-zero difficulty");
        assert_eq!(packing.iterations(), 66_000_000);
        assert_eq!(packing.format_tag(), PackingFormatTag::Sha256Matrix);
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
