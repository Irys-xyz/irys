use serde::{Serialize, de::DeserializeOwned};

use crate::error::ApiError;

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
