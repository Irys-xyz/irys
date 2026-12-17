use irys_types::{H256, string_u64};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::error::ApiError;
use crate::routes::storage::HttpChunkType;

pub(crate) const PAGE_CURSOR_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum OffsetRoute {
    LedgerTransactions,
    LedgerSlotTransactions,
    StorageLedgerIntervals,
    StoragePartitionIntervals,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "SCREAMING_SNAKE_CASE",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum PageCursor {
    Offset {
        version: u8,
        route: OffsetRoute,
        ledger_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partition_hash: Option<H256>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot_index: Option<u32>,
        #[serde(with = "string_u64")]
        range_start: u64,
        #[serde(with = "string_u64")]
        range_end: u64,
        #[serde(with = "string_u64")]
        next_offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chunk_type: Option<HttpChunkType>,
    },
    EpochAssignments {
        version: u8,
        #[serde(with = "string_u64")]
        epoch_height: u64,
        epoch_block_hash: H256,
        #[serde(with = "string_u64")]
        next_index: u64,
    },
}

impl PageCursor {
    pub(crate) fn require_current_version(self) -> Result<Self, ApiError> {
        let version = match self {
            Self::Offset { version, .. } | Self::EpochAssignments { version, .. } => version,
        };
        if version != PAGE_CURSOR_VERSION {
            return Err(ApiError::CursorInvalid {
                err: "cursor version is not supported".to_owned(),
            });
        }
        Ok(self)
    }
}

pub(crate) fn encode_cursor<T: Serialize>(cursor: &T) -> Result<String, ApiError> {
    let bytes = serde_json::to_vec(cursor).map_err(|error| ApiError::Internal {
        err: format!("failed to serialize cursor: {error}"),
    })?;
    Ok(base64_url::encode(&bytes))
}

pub(crate) fn decode_cursor<T: DeserializeOwned>(cursor: &str) -> Result<T, ApiError> {
    let bytes = base64_url::decode(cursor).map_err(|error| ApiError::CursorInvalid {
        err: format!("cursor is not base64url: {error}"),
    })?;
    serde_json::from_slice(&bytes).map_err(|error| ApiError::CursorInvalid {
        err: format!("cursor body is invalid: {error}"),
    })
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    struct TestCursor {
        version: u8,
        offset: u64,
    }

    #[test]
    fn cursor_is_unpadded_base64url_json() {
        let cursor = TestCursor {
            version: 1,
            offset: u64::MAX,
        };
        let encoded = encode_cursor(&cursor).expect("encode cursor");
        assert!(!encoded.contains('='));
        assert_eq!(
            decode_cursor::<TestCursor>(&encoded).expect("decode cursor"),
            cursor
        );
    }

    #[test]
    fn malformed_and_wrong_shape_cursors_are_invalid() {
        assert!(decode_cursor::<TestCursor>("not base64!").is_err());
        let wrong_shape = base64_url::encode(br#"{"version":1,"other":0}"#);
        assert!(decode_cursor::<TestCursor>(&wrong_shape).is_err());
    }
}
