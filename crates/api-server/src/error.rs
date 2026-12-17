use std::time::Duration;

use actix_web::{HttpResponse, ResponseError, body::BoxBody};
use irys_api_routes::problem::{
    InputError, InputLocation, InsufficientBalance, NodeCode, ProblemCode as _,
};
use irys_types::{AddressParseError, DataLedger, H256, IrysAddress, U256};
use serde::Serialize;

use crate::conventions::ProblemResponse;

pub const MEMPOOL_FULL_RETRY_AFTER: Duration = Duration::from_secs(5);
pub const ADMISSION_SATURATED_RETRY_AFTER: Duration = Duration::from_secs(1);
pub const CACHE_FULL_RETRY_AFTER: Duration = Duration::from_secs(10);
pub const MEMPOOL_REPLY_TIMEOUT_RETRY_AFTER: Duration = Duration::from_secs(5);
pub const NO_CANONICAL_CHAIN_RETRY_AFTER: Duration = Duration::from_secs(5);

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
    #[error("Invalid path parameter {name}: {err}")]
    InvalidPathParameter { name: &'static str, err: String },
    #[error("Invalid query parameter {name}: {err}")]
    InvalidQueryParameter { name: &'static str, err: String },
    #[error("Invalid transaction version: {version}, minimum required version: {minimum}")]
    InvalidTransactionVersion { version: u8, minimum: u8 },
    #[error("Invalid signature: {err}")]
    InvalidSignature { err: String },
    #[error("Transaction {tx_id} requires {required}, balance is {balance}")]
    InsufficientBalance {
        tx_id: H256,
        required: U256,
        balance: U256,
    },
    #[error("Invalid anchor: {err}")]
    InvalidAnchor { err: String },
    #[error("Invalid ledger: {err}")]
    InvalidLedger { err: String },
    #[error("Ledger is not active: {err}")]
    LedgerNotActive { err: String },
    #[error("Invalid commitment: {err}")]
    InvalidCommitment { err: String },
    #[error("Invalid fee: {err}")]
    InvalidFee { err: String },
    #[error("Reward address update is not allowed: {err}")]
    RewardAddressUpdateNotAllowed { err: String },
    #[error("Data size is zero: {err}")]
    ZeroDataSize { err: String },
    #[error("Prefix size exceeds data size: {err}")]
    PrefixSizeExceedsDataSize { err: String },
    #[error("Data size is too large: {err}")]
    DataSizeTooLarge { err: String, max_bytes: u64 },
    #[error("Chain ID does not match: {err}")]
    ChainIdMismatch { err: String },
    #[error("Invalid range: {err}")]
    RangeInvalid { err: String },
    #[error("Range is too large: {err}")]
    RangeTooLarge { err: String, limit: u64 },
    #[error("Too many items: {err}")]
    TooManyItems { err: String, limit: u64 },
    #[error("Invalid cursor: {err}")]
    CursorInvalid { err: String },
    #[error("Cursor expired: {err}")]
    CursorExpired { err: String },
    #[error("Transaction cannot be promoted: {err}")]
    TxNotPromotable { err: String },
    #[error("Service unavailable: {err}")]
    Unavailable { err: String, retry_after: Duration },
    #[error("Upstream failed: {err}")]
    UpstreamFailed { err: String },
    #[error("invalid proof")]
    InvalidProof,
    #[error("invalid chunk size")]
    InvalidChunkSize,
    #[error("invalid data size")]
    InvalidDataSize,
    #[error("invalid offset")]
    InvalidOffset,
    #[error("chunk bytes are too large")]
    OversizedBytes,
    #[error("data path is too large")]
    OversizedDataPath,
    #[error("offset exceeds data size")]
    OffsetExceedsSize,
}

impl ApiError {
    pub fn canonical_chain_error(error: impl std::fmt::Display) -> Self {
        Self::CanonicalChainError(error.to_string())
    }

    #[must_use]
    pub const fn code(&self) -> NodeCode {
        match self {
            Self::ErrNoId { .. }
            | Self::MinerNotFound { .. }
            | Self::LedgerNotFound { .. }
            | Self::BlockNotFound { .. } => NodeCode::NotFound,
            Self::Internal { .. } | Self::CanonicalChainError(_) => NodeCode::Internal,
            Self::NotImplemented { .. } => NodeCode::NotImplemented,
            Self::InvalidAddress(_)
            | Self::InvalidAddressFormat { .. }
            | Self::InvalidPathParameter { .. } => NodeCode::InvalidPathParameter,
            Self::InvalidQueryParameter { .. } => NodeCode::InvalidQueryParameter,
            Self::EmptyCanonicalChain
            | Self::BalanceUnavailable { .. }
            | Self::Unavailable { .. } => NodeCode::Unavailable,
            Self::InvalidTransactionVersion { .. } => NodeCode::InvalidTransactionVersion,
            Self::InvalidSignature { .. } => NodeCode::InvalidSignature,
            Self::InsufficientBalance { .. } => NodeCode::InsufficientBalance,
            Self::InvalidAnchor { .. } => NodeCode::InvalidAnchor,
            Self::InvalidLedger { .. } => NodeCode::InvalidLedger,
            Self::LedgerNotActive { .. } => NodeCode::LedgerNotActive,
            Self::InvalidCommitment { .. } => NodeCode::InvalidCommitment,
            Self::InvalidFee { .. } => NodeCode::InvalidFee,
            Self::RewardAddressUpdateNotAllowed { .. } => NodeCode::RewardAddressUpdateNotAllowed,
            Self::ZeroDataSize { .. } => NodeCode::ZeroDataSize,
            Self::PrefixSizeExceedsDataSize { .. } => NodeCode::PrefixSizeExceedsDataSize,
            Self::DataSizeTooLarge { .. } => NodeCode::DataSizeTooLarge,
            Self::ChainIdMismatch { .. } => NodeCode::ChainIdMismatch,
            Self::RangeInvalid { .. } => NodeCode::RangeInvalid,
            Self::RangeTooLarge { .. } => NodeCode::RangeTooLarge,
            Self::TooManyItems { .. } => NodeCode::TooManyItems,
            Self::CursorInvalid { .. } => NodeCode::CursorInvalid,
            Self::CursorExpired { .. } => NodeCode::CursorExpired,
            Self::TxNotPromotable { .. } => NodeCode::TxNotPromotable,
            Self::UpstreamFailed { .. } => NodeCode::UpstreamFailed,
            Self::InvalidProof => NodeCode::InvalidProof,
            Self::InvalidChunkSize => NodeCode::InvalidChunkSize,
            Self::InvalidDataSize => NodeCode::InvalidDataSize,
            Self::InvalidOffset => NodeCode::InvalidOffset,
            Self::OversizedBytes => NodeCode::OversizedBytes,
            Self::OversizedDataPath => NodeCode::OversizedDataPath,
            Self::OffsetExceedsSize => NodeCode::OffsetExceedsSize,
        }
    }

    /// A fixed sentence for the caller. It holds only limits that the node sets: the `err`
    /// texts can hold caller input or internal errors, so they go to the log and not here.
    fn detail(&self) -> Option<String> {
        let detail = match self {
            Self::InvalidTransactionVersion { minimum, .. } => {
                format!("This transaction version is not accepted. The minimum is {minimum}.")
            }
            Self::DataSizeTooLarge { max_bytes, .. } => {
                format!("The largest data size is {max_bytes} bytes.")
            }
            Self::RangeTooLarge { limit, .. } => format!("The limit for one request is {limit}."),
            Self::TooManyItems { limit, .. } => {
                format!("One request can hold or match at most {limit} items.")
            }
            Self::RangeInvalid { .. } => {
                "The range is inverted or outside the ledger bounds.".to_owned()
            }
            Self::InvalidFee { .. } => {
                "A fee is missing or below the current price. Get a new price and sign again."
                    .to_owned()
            }
            Self::TxNotPromotable { .. } => {
                "Only a transaction for the Publish ledger is promoted.".to_owned()
            }
            _ => return None,
        };
        Some(detail)
    }

    /// The input that failed, when the handler (not the extractor) refused it.
    fn input_error(&self) -> Option<InputError<&'static str>> {
        let (location, name, detail) = match self {
            Self::InvalidPathParameter { name, .. } => (
                InputLocation::Path,
                name,
                "A path parameter does not parse.",
            ),
            Self::InvalidQueryParameter { name, .. } => (
                InputLocation::Query,
                name,
                "A query parameter does not parse.",
            ),
            _ => return None,
        };
        Some(InputError::new(self.code(), location, detail).with_parameter(name))
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::EmptyCanonicalChain | Self::BalanceUnavailable { .. } => {
                Some(NO_CANONICAL_CHAIN_RETRY_AFTER)
            }
            Self::Unavailable { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> actix_web::http::StatusCode {
        actix_web::http::StatusCode::from_u16(self.code().status())
            .unwrap_or(actix_web::http::StatusCode::INTERNAL_SERVER_ERROR)
    }

    fn error_response(&self) -> HttpResponse<BoxBody> {
        let mut response = match self {
            Self::InsufficientBalance {
                required, balance, ..
            } => ProblemResponse::with_extension(&InsufficientBalance {
                required_amount: required.to_string(),
                balance: balance.to_string(),
            }),
            _ => ProblemResponse::new(self.code()),
        }
        .internal(self);
        if let Some(detail) = self.detail() {
            response = response.detail(detail);
        }
        if let Some(error) = self.input_error() {
            response = response.errors(vec![error]);
        }
        if let Some(retry_after) = self.retry_after() {
            response = response.retry_after(retry_after);
        }
        response.finish()
    }
}

pub struct ApiStatusResponse(pub String, pub actix_web::http::StatusCode);

impl From<(String, actix_web::http::StatusCode)> for ApiStatusResponse {
    fn from(value: (String, actix_web::http::StatusCode)) -> Self {
        Self(value.0, value.1)
    }
}

impl From<(&str, actix_web::http::StatusCode)> for ApiStatusResponse {
    fn from(value: (&str, actix_web::http::StatusCode)) -> Self {
        Self(value.0.to_owned(), value.1)
    }
}

impl From<ApiStatusResponse> for HttpResponse {
    fn from(value: ApiStatusResponse) -> Self {
        #[derive(Serialize)]
        struct Status {
            status: String,
        }

        Self::build(value.1).json(Status { status: value.0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_api_error_variant_has_a_code_and_status() {
        let invalid_address = AddressParseError::InvalidFormat("invalid".to_owned());
        let errors = [
            ApiError::ErrNoId {
                id: "x".into(),
                err: "y".into(),
            },
            ApiError::Internal { err: "x".into() },
            ApiError::NotImplemented {
                feature: "x".into(),
            },
            ApiError::MinerNotFound {
                miner_address: IrysAddress::default(),
            },
            ApiError::LedgerNotFound {
                miner_address: IrysAddress::default(),
                ledger_type: DataLedger::Publish,
            },
            ApiError::InvalidAddress(invalid_address),
            ApiError::CanonicalChainError("x".into()),
            ApiError::EmptyCanonicalChain,
            ApiError::BlockNotFound {
                block_hash: "x".into(),
            },
            ApiError::InvalidAddressFormat {
                address: "x".into(),
                error: "y".into(),
            },
            ApiError::BalanceUnavailable { reason: "x".into() },
            ApiError::InvalidPathParameter {
                name: "x",
                err: "y".into(),
            },
            ApiError::InvalidQueryParameter {
                name: "x",
                err: "y".into(),
            },
            ApiError::LedgerNotActive { err: "x".into() },
            ApiError::InvalidTransactionVersion {
                version: 0,
                minimum: 1,
            },
            ApiError::InvalidSignature { err: "x".into() },
            ApiError::InsufficientBalance {
                tx_id: H256::zero(),
                required: U256::from(2),
                balance: U256::from(1),
            },
            ApiError::InvalidAnchor { err: "x".into() },
            ApiError::InvalidLedger { err: "x".into() },
            ApiError::InvalidCommitment { err: "x".into() },
            ApiError::InvalidFee { err: "x".into() },
            ApiError::RewardAddressUpdateNotAllowed { err: "x".into() },
            ApiError::ZeroDataSize { err: "x".into() },
            ApiError::PrefixSizeExceedsDataSize { err: "x".into() },
            ApiError::DataSizeTooLarge {
                err: "x".into(),
                max_bytes: 1,
            },
            ApiError::ChainIdMismatch { err: "x".into() },
            ApiError::RangeInvalid { err: "x".into() },
            ApiError::RangeTooLarge {
                err: "x".into(),
                limit: 1,
            },
            ApiError::TooManyItems {
                err: "x".into(),
                limit: 1,
            },
            ApiError::CursorInvalid { err: "x".into() },
            ApiError::CursorExpired { err: "x".into() },
            ApiError::TxNotPromotable { err: "x".into() },
            ApiError::Unavailable {
                err: "x".into(),
                retry_after: Duration::from_secs(1),
            },
            ApiError::UpstreamFailed { err: "x".into() },
        ];
        for error in errors {
            assert_eq!(error.status_code().as_u16(), error.code().status());
        }
    }
}
