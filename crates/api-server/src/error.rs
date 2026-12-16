use actix_web::{HttpResponse, ResponseError, body::BoxBody};
use irys_types::{AddressParseError, DataLedger, IrysAddress};
use serde::Serialize;

use awc::http::StatusCode;

/// The only text a `500` response sends.
const INTERNAL_ERROR_TEXT: &str = "Internal server error";

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("No ID found: {id} - {err}")]
    ErrNoId { id: String, err: String },
    #[error("Internal error: {err}")]
    Internal { err: String },
    #[error("Not implemented: {feature}")]
    NotImplemented { feature: String },
    #[error("Miner not found: {miner_address}")]
    MinerNotFound { miner_address: IrysAddress },
    #[error("No {ledger_type} ledger assignments found for miner: {miner_address}")]
    LedgerNotFound {
        miner_address: IrysAddress,
        ledger_type: DataLedger,
    },
    #[error("Invalid address: {0}")]
    InvalidAddress(#[from] AddressParseError),
    #[error("Failed to retrieve canonical chain: {0}")]
    CanonicalChainError(String),
    #[error("Canonical chain is empty - no blocks found")]
    EmptyCanonicalChain,
    #[error("Block not found: {block_hash}")]
    BlockNotFound { block_hash: String },
    #[error("Invalid address format '{address}': {error}")]
    InvalidAddressFormat { address: String, error: String },
    #[error("Balance unavailable: {reason}")]
    BalanceUnavailable { reason: String },
    #[error("Invalid block parameter: {parameter}")]
    InvalidBlockParameter { parameter: String },
    #[error("Invalid transaction version: {version}, minimum required version: {minimum}")]
    InvalidTransactionVersion { version: u8, minimum: u8 },
    #[error("{0}")]
    Custom(String),
    #[error("{0}")]
    CustomWithStatus(String, StatusCode),
}

impl ApiError {
    /// Helper method for converting eyre errors to canonical chain errors
    pub fn canonical_chain_error(err: impl std::fmt::Display) -> Self {
        Self::CanonicalChainError(err.to_string())
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::ErrNoId { .. } => StatusCode::NOT_FOUND,
            Self::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
            Self::NotImplemented { .. } => StatusCode::NOT_IMPLEMENTED,
            Self::MinerNotFound { .. } => StatusCode::NOT_FOUND,
            Self::LedgerNotFound { .. } => StatusCode::NOT_FOUND,
            Self::InvalidAddress(_) => StatusCode::BAD_REQUEST,
            Self::CanonicalChainError(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::EmptyCanonicalChain => StatusCode::SERVICE_UNAVAILABLE,
            Self::BlockNotFound { .. } => StatusCode::NOT_FOUND,
            Self::InvalidAddressFormat { .. } => StatusCode::BAD_REQUEST,
            Self::BalanceUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::InvalidBlockParameter { .. } => StatusCode::BAD_REQUEST,
            Self::InvalidTransactionVersion { .. } => StatusCode::BAD_REQUEST,
            Self::Custom(_) => StatusCode::BAD_REQUEST,
            Self::CustomWithStatus(_, sc) => *sc,
        }
    }

    fn error_response(&self) -> HttpResponse<BoxBody> {
        #[derive(Serialize)]
        struct ErrorResponse {
            error: String,
        }

        let status = self.status_code();
        // The text of an internal failure can carry database or file details. It
        // goes to the log, not to the caller.
        let error = if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %self, "API request failed");
            INTERNAL_ERROR_TEXT.to_owned()
        } else {
            self.to_string()
        };

        let body = serde_json::to_string(&ErrorResponse { error }).unwrap();
        let res = HttpResponse::new(status);
        res.set_body(BoxBody::new(body))
    }
}

impl From<(&str, StatusCode)> for ApiError {
    fn from(value: (&str, StatusCode)) -> Self {
        Self::CustomWithStatus(value.0.to_string(), value.1)
    }
}

impl From<(String, StatusCode)> for ApiError {
    fn from(value: (String, StatusCode)) -> Self {
        Self::CustomWithStatus(value.0, value.1)
    }
}

// TODO: move this somewhere smarter

pub struct ApiStatusResponse(pub String, pub StatusCode);

impl From<(String, StatusCode)> for ApiStatusResponse {
    fn from(value: (String, StatusCode)) -> Self {
        Self(value.0, value.1)
    }
}

impl From<(&str, StatusCode)> for ApiStatusResponse {
    fn from(value: (&str, StatusCode)) -> Self {
        Self(value.0.to_string(), value.1)
    }
}

impl From<ApiStatusResponse> for HttpResponse {
    fn from(val: ApiStatusResponse) -> Self {
        #[derive(Serialize)]
        struct Status {
            // informative status message
            // we use JSON so we can extend it etc later
            status: String,
        }

        let response = Status { status: val.0 };

        let body = serde_json::to_string(&response).unwrap();
        let res = Self::new(val.1);
        res.set_body(BoxBody::new(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case(ApiError::ErrNoId { id: "x".into(), err: "y".into() }, StatusCode::NOT_FOUND)]
    #[case(ApiError::Internal { err: "x".into() }, StatusCode::INTERNAL_SERVER_ERROR)]
    #[case(ApiError::NotImplemented { feature: "x".into() }, StatusCode::NOT_IMPLEMENTED)]
    #[case(ApiError::MinerNotFound { miner_address: IrysAddress::from([0_u8; 20]) }, StatusCode::NOT_FOUND)]
    #[case(ApiError::LedgerNotFound { miner_address: IrysAddress::from([0_u8; 20]), ledger_type: DataLedger::Publish }, StatusCode::NOT_FOUND)]
    #[case(ApiError::CanonicalChainError("x".into()), StatusCode::INTERNAL_SERVER_ERROR)]
    #[case(ApiError::EmptyCanonicalChain, StatusCode::SERVICE_UNAVAILABLE)]
    #[case(ApiError::BlockNotFound { block_hash: "x".into() }, StatusCode::NOT_FOUND)]
    #[case(ApiError::InvalidAddressFormat { address: "x".into(), error: "y".into() }, StatusCode::BAD_REQUEST)]
    #[case(ApiError::BalanceUnavailable { reason: "x".into() }, StatusCode::SERVICE_UNAVAILABLE)]
    #[case(ApiError::InvalidBlockParameter { parameter: "x".into() }, StatusCode::BAD_REQUEST)]
    #[case(ApiError::InvalidTransactionVersion { version: 0, minimum: 1 }, StatusCode::BAD_REQUEST)]
    #[case(ApiError::InvalidAddress(AddressParseError::InvalidFormat("bad".into())), StatusCode::BAD_REQUEST)]
    #[case(ApiError::Custom("x".into()), StatusCode::BAD_REQUEST)]
    #[case(ApiError::CustomWithStatus("x".into(), StatusCode::CONFLICT), StatusCode::CONFLICT)]
    fn status_code_mapping(#[case] error: ApiError, #[case] expected: StatusCode) {
        assert_eq!(ResponseError::status_code(&error), expected);
    }

    #[rstest]
    #[case(ApiError::Internal { err: "/data/db: MDBX_CORRUPTED".into() })]
    #[case(ApiError::CanonicalChainError("/data/db: MDBX_CORRUPTED".into()))]
    #[case(ApiError::CustomWithStatus("/data/db: MDBX_CORRUPTED".into(), StatusCode::INTERNAL_SERVER_ERROR))]
    #[actix_web::test]
    async fn internal_error_text_is_not_sent(#[case] error: ApiError) {
        let response = error.error_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap();
        assert_eq!(body, r#"{"error":"Internal server error"}"#);
    }

    #[actix_web::test]
    async fn client_error_text_is_sent() {
        let response = ApiError::Custom("size is zero".into()).error_response();
        let body = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap();
        assert_eq!(body, r#"{"error":"size is zero"}"#);
    }

    #[test]
    fn from_str_status_tuple() {
        let error = ApiError::from(("msg", StatusCode::CONFLICT));
        match error {
            ApiError::CustomWithStatus(msg, sc) => {
                assert_eq!(msg, "msg");
                assert_eq!(sc, StatusCode::CONFLICT);
            }
            other => panic!("Expected CustomWithStatus, got {other:?}"),
        }
    }
}
