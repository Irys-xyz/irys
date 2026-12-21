use std::fmt;

use irys_types::{H256, block::DataLedger};
use serde::{Deserialize, Serialize};

/// V2 wire type for [`irys_types::block::BlockIndexItem`].
///
/// `num_ledgers` is omitted — it is redundant with `ledgers.len()` and only
/// exists in the canonical type for compact binary encoding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockIndexItemV2 {
    pub block_hash: H256,
    #[serde(
        serialize_with = "serialize_ledgers_positional",
        deserialize_with = "deserialize_ledgers_compat"
    )]
    pub ledgers: Vec<LedgerIndexItem>,
}

/// Wire type for [`irys_types::block::LedgerIndexItem`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LedgerIndexItem {
    #[serde(with = "irys_types::string_u64")]
    pub total_chunks: u64,
    pub tx_root: H256,
    pub ledger: DataLedger,
}

impl From<irys_types::block::LedgerIndexItem> for LedgerIndexItem {
    fn from(src: irys_types::block::LedgerIndexItem) -> Self {
        Self {
            total_chunks: src.total_chunks,
            tx_root: src.tx_root,
            ledger: src.ledger,
        }
    }
}

impl From<LedgerIndexItem> for irys_types::block::LedgerIndexItem {
    fn from(src: LedgerIndexItem) -> Self {
        Self {
            total_chunks: src.total_chunks,
            tx_root: src.tx_root,
            ledger: src.ledger,
        }
    }
}

// --- Backward-compatible serialization / deserialization ------------------------
//
// TEMPORARY: remove once all nodes have been updated past the commit that added
// the `ledger` field to `LedgerIndexItem`.
//
// Old nodes use array position to determine the ledger type (`DataLedger::ALL[i]`).
// New nodes include an explicit `ledger` field but must still serialize entries in
// positional order so old nodes interpret them correctly.

/// Serialize `ledgers` sorted by `DataLedger` position so old nodes — which
/// derive the ledger type from array index — get the correct mapping.
pub(crate) fn serialize_ledgers_positional<S>(
    ledgers: &[LedgerIndexItem],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq as _;

    let mut sorted: Vec<&LedgerIndexItem> = ledgers.iter().collect();
    sorted.sort_by_key(|l| l.ledger as u32);

    let mut seq = serializer.serialize_seq(Some(sorted.len()))?;
    for item in sorted {
        seq.serialize_element(item)?;
    }
    seq.end()
}

/// Internal helper: same shape as [`LedgerIndexItem`] but with an optional
/// `ledger` field for backward compatibility with legacy payloads.
#[derive(Deserialize)]
struct LedgerIndexItemCompat {
    #[serde(with = "irys_types::string_u64")]
    total_chunks: u64,
    tx_root: H256,
    /// Absent in payloads from old nodes.
    ledger: Option<DataLedger>,
}

/// Deserialize a `Vec<LedgerIndexItem>`, inferring the `ledger` field from
/// array position when the sender omits it (pre-`ledger`-field nodes).
fn deserialize_ledgers_compat<'de, D>(deserializer: D) -> Result<Vec<LedgerIndexItem>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Vec<LedgerIndexItemCompat> = Vec::deserialize(deserializer)?;
    raw.into_iter()
        .enumerate()
        .map(|(idx, item)| {
            let ledger = match item.ledger {
                Some(l) => l,
                None => *DataLedger::ALL.get(idx).ok_or_else(|| {
                    serde::de::Error::custom(format!(
                        "legacy payload has {count} ledgers but DataLedger::ALL \
                         only has {max} entries (index {idx} out of range)",
                        count = idx + 1,
                        max = DataLedger::ALL.len(),
                    ))
                })?,
            };
            Ok(LedgerIndexItem {
                total_chunks: item.total_chunks,
                tx_root: item.tx_root,
                ledger,
            })
        })
        .collect()
}

// --- BlockIndexItemV2 conversions (derives num_ledgers from ledgers.len()) ---

impl From<irys_types::block::BlockIndexItem> for BlockIndexItemV2 {
    fn from(src: irys_types::block::BlockIndexItem) -> Self {
        Self {
            block_hash: src.block_hash,
            ledgers: src.ledgers.into_iter().map(Into::into).collect(),
        }
    }
}

/// Error returned when a [`BlockIndexItemV2`] cannot be converted to
/// the canonical [`irys_types::block::BlockIndexItem`].
#[derive(Debug, Clone)]
pub struct BlockIndexItemV2ConversionError {
    pub ledger_count: usize,
}

impl fmt::Display for BlockIndexItemV2ConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ledger count {} exceeds u8::MAX; protocol supports at most 255 ledgers",
            self.ledger_count
        )
    }
}

impl std::error::Error for BlockIndexItemV2ConversionError {}

impl TryFrom<BlockIndexItemV2> for irys_types::block::BlockIndexItem {
    type Error = BlockIndexItemV2ConversionError;

    fn try_from(src: BlockIndexItemV2) -> Result<Self, Self::Error> {
        let num_ledgers =
            u8::try_from(src.ledgers.len()).map_err(|_| BlockIndexItemV2ConversionError {
                ledger_count: src.ledgers.len(),
            })?;
        Ok(Self {
            block_hash: src.block_hash,
            num_ledgers,
            ledgers: src.ledgers.into_iter().map(Into::into).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Old nodes serialize LedgerIndexItem without the `ledger` field.
    /// Position in the array determines the ledger type.
    #[test]
    fn deserialize_legacy_block_index_item_without_ledger_field() {
        let json = r#"{
            "block_hash": "DdqGmK5uamYN5vmuZrzpQhKeehLdwtPLVJdhu5P2iJKC",
            "ledgers": [
                { "total_chunks": "100", "tx_root": "HHTEVaETWsabcpHK7zcS7xzqqGhWKKTcfLd93boP4HjN" },
                { "total_chunks": "200", "tx_root": "HMNXdshU7AspkuXpZHwMQqmc5RuhzP9SDkHo6yqyod45" }
            ]
        }"#;

        let item: BlockIndexItemV2 = serde_json::from_str(json).unwrap();
        assert_eq!(item.ledgers.len(), 2);
        assert_eq!(item.ledgers[0].ledger, DataLedger::Publish);
        assert_eq!(item.ledgers[0].total_chunks, 100);
        assert_eq!(item.ledgers[1].ledger, DataLedger::Submit);
        assert_eq!(item.ledgers[1].total_chunks, 200);
    }

    /// New nodes include the explicit `ledger` field — it must be respected.
    #[test]
    fn deserialize_explicit_ledger_field() {
        let json = r#"{
            "block_hash": "DdqGmK5uamYN5vmuZrzpQhKeehLdwtPLVJdhu5P2iJKC",
            "ledgers": [
                { "total_chunks": "100", "tx_root": "HHTEVaETWsabcpHK7zcS7xzqqGhWKKTcfLd93boP4HjN", "ledger": "Submit" },
                { "total_chunks": "200", "tx_root": "HMNXdshU7AspkuXpZHwMQqmc5RuhzP9SDkHo6yqyod45", "ledger": "Publish" }
            ]
        }"#;

        let item: BlockIndexItemV2 = serde_json::from_str(json).unwrap();
        assert_eq!(item.ledgers[0].ledger, DataLedger::Submit);
        assert_eq!(item.ledgers[1].ledger, DataLedger::Publish);
    }

    /// Serialization always includes the `ledger` field.
    #[test]
    fn serialize_includes_ledger_field() {
        let item = BlockIndexItemV2 {
            block_hash: H256::zero(),
            ledgers: vec![LedgerIndexItem {
                total_chunks: 42,
                tx_root: H256::zero(),
                ledger: DataLedger::Submit,
            }],
        };
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"ledger\":\"Submit\""));
    }

    /// Ledgers are serialized in `DataLedger` positional order regardless of
    /// the order they appear in the vec.
    #[test]
    fn serialize_sorts_ledgers_by_position() {
        let item = BlockIndexItemV2 {
            block_hash: H256::zero(),
            ledgers: vec![
                LedgerIndexItem {
                    total_chunks: 200,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Submit,
                },
                LedgerIndexItem {
                    total_chunks: 100,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Publish,
                },
            ],
        };

        let json = serde_json::to_string(&item).unwrap();
        let publish_pos = json.find("\"total_chunks\":\"100\"").unwrap();
        let submit_pos = json.find("\"total_chunks\":\"200\"").unwrap();
        assert!(
            publish_pos < submit_pos,
            "Publish entry must be serialized before Submit entry"
        );
    }

    /// V2 round-trip: serialize then deserialize preserves all fields.
    #[test]
    fn roundtrip_block_index_item_v2() {
        let original = BlockIndexItemV2 {
            block_hash: H256::zero(),
            ledgers: vec![
                LedgerIndexItem {
                    total_chunks: 100,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Publish,
                },
                LedgerIndexItem {
                    total_chunks: 200,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Submit,
                },
            ],
        };

        let json = serde_json::to_string(&original).unwrap();
        let deserialized: BlockIndexItemV2 = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }
}
