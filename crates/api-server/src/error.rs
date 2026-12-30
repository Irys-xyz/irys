use actix_web::{HttpResponse, ResponseError, body::BoxBody};
use irys_types::{DataLedger, IrysAddress};
use serde::Serialize;

use actix_web::http::StatusCode;

pub const CACHE_CHUNK_LIMIT_ERROR_CODE: &str = "cache_chunk_limit";
pub const PLACEMENT_SEARCH_STOPPED_ERROR_CODE: &str = "placement_search_stopped";
pub const SLOT_EXPIRED_ERROR_CODE: &str = "slot_expired";

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("No ID found: {id} - {err}")]
    ErrNoId { id: String, err: String },
    #[error("Internal error: {err}")]
    Internal { err: String },
    #[error("Not implemented: {feature}")]
    NotImplemented { feature: String },
    #[error("No {ledger_type} ledger assignments found for miner: {miner_address}")]
    LedgerNotFound {
        miner_address: IrysAddress,
        ledger_type: DataLedger,
    },
    #[error("Failed to retrieve canonical chain: {0}")]
    CanonicalChainError(String),
    #[error("Canonical chain is empty - no blocks found")]
    EmptyCanonicalChain,
    #[error("Block not found: {block_hash}")]
    BlockNotFound { block_hash: String },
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
    #[error("{message}")]
    Coded {
        message: String,
        code: &'static str,
        status: StatusCode,
    },
}

impl ApiError {
    /// Helper method for converting eyre errors to canonical chain errors
    pub fn canonical_chain_error(err: impl std::fmt::Display) -> Self {
        Self::CanonicalChainError(err.to_string())
    }

    pub const fn error_code(&self) -> Option<&'static str> {
        match self {
            Self::Coded { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::ErrNoId { .. } => StatusCode::NOT_FOUND,
            Self::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
            Self::NotImplemented { .. } => StatusCode::NOT_IMPLEMENTED,
            Self::LedgerNotFound { .. } => StatusCode::NOT_FOUND,
            Self::CanonicalChainError(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::EmptyCanonicalChain => StatusCode::SERVICE_UNAVAILABLE,
            Self::BlockNotFound { .. } => StatusCode::NOT_FOUND,
            Self::BalanceUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::InvalidBlockParameter { .. } => StatusCode::BAD_REQUEST,
            Self::InvalidTransactionVersion { .. } => StatusCode::BAD_REQUEST,
            Self::Custom(_) => StatusCode::BAD_REQUEST,
            Self::CustomWithStatus(_, sc) | Self::Coded { status: sc, .. } => *sc,
        }
    }

    fn error_response(&self) -> HttpResponse<BoxBody> {
        #[derive(Serialize)]
        struct ErrorResponse {
            error: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            code: Option<&'static str>,
        }

        let error_response = ErrorResponse {
            error: self.to_string(),
            code: self.error_code(),
        };

        let body = serde_json::to_string(&error_response).unwrap();
        let mut res = HttpResponse::new(self.status_code());
        if self.error_code() == Some(SLOT_EXPIRED_ERROR_CODE) {
            res.headers_mut().insert(
                actix_web::http::header::CACHE_CONTROL,
                actix_web::http::header::HeaderValue::from_static("no-cache"),
            );
        }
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
    #[case(ApiError::LedgerNotFound { miner_address: IrysAddress::from([0_u8; 20]), ledger_type: DataLedger::Publish }, StatusCode::NOT_FOUND)]
    #[case(ApiError::CanonicalChainError("x".into()), StatusCode::INTERNAL_SERVER_ERROR)]
    #[case(ApiError::EmptyCanonicalChain, StatusCode::SERVICE_UNAVAILABLE)]
    #[case(ApiError::BlockNotFound { block_hash: "x".into() }, StatusCode::NOT_FOUND)]
    #[case(ApiError::BalanceUnavailable { reason: "x".into() }, StatusCode::SERVICE_UNAVAILABLE)]
    #[case(ApiError::InvalidBlockParameter { parameter: "x".into() }, StatusCode::BAD_REQUEST)]
    #[case(ApiError::InvalidTransactionVersion { version: 0, minimum: 1 }, StatusCode::BAD_REQUEST)]
    #[case(ApiError::Custom("x".into()), StatusCode::BAD_REQUEST)]
    #[case(ApiError::CustomWithStatus("x".into(), StatusCode::CONFLICT), StatusCode::CONFLICT)]
    fn status_code_mapping(#[case] error: ApiError, #[case] expected: StatusCode) {
        assert_eq!(ResponseError::status_code(&error), expected);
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
