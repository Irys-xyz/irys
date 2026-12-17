//! Error codes specific to the node HTTP API.

use serde::{Deserialize, Serialize};

use super::{CommonCode, ProblemCode, ProblemExtension};

problem_codes! {
    pub enum NodeCode {
        common: [
            NotFound,
            NotImplemented,
            UpstreamFailed,
            Unavailable,
            UpstreamTimeout,
        ];
        InvalidSignature => (400, "INVALID_SIGNATURE", "Invalid signature"),
        InsufficientBalance => (402, "INSUFFICIENT_BALANCE", "Insufficient balance"),
        InvalidAnchor => (400, "INVALID_ANCHOR", "Invalid anchor"),
        InvalidLedger => (400, "INVALID_LEDGER", "Invalid ledger"),
        InvalidTransactionVersion => (400, "INVALID_TRANSACTION_VERSION", "Invalid transaction version"),
        InvalidCommitment => (400, "INVALID_COMMITMENT", "Invalid commitment"),
        InvalidFee => (400, "INVALID_FEE", "Invalid fee"),
        RewardAddressUpdateNotAllowed => (400, "REWARD_ADDRESS_UPDATE_NOT_ALLOWED", "Reward address update not allowed"),
        ZeroDataSize => (400, "ZERO_DATA_SIZE", "Data size is zero"),
        PrefixSizeExceedsDataSize => (400, "PREFIX_SIZE_EXCEEDS_DATA_SIZE", "Prefix size exceeds data size"),
        DataSizeTooLarge => (400, "DATA_SIZE_TOO_LARGE", "Data size too large"),
        ChainIdMismatch => (400, "CHAIN_ID_MISMATCH", "Chain id mismatch"),
        LedgerNotActive => (400, "LEDGER_NOT_ACTIVE", "Ledger is not active"),
        RangeInvalid => (400, "RANGE_INVALID", "Invalid range"),
        RangeTooLarge => (400, "RANGE_TOO_LARGE", "Range too large"),
        TooManyItems => (400, "TOO_MANY_ITEMS", "Too many items"),
        CursorInvalid => (400, "CURSOR_INVALID", "Invalid cursor"),
        CursorExpired => (400, "CURSOR_EXPIRED", "Cursor expired"),
        TxNotPromotable => (400, "TX_NOT_PROMOTABLE", "Transaction is not promotable"),
        InvalidProof => (400, "INVALID_PROOF", "Invalid proof"),
        InvalidDataSize => (400, "INVALID_DATA_SIZE", "Invalid data size"),
        InvalidOffset => (400, "INVALID_OFFSET", "Invalid offset"),
        InvalidChunkSize => (400, "INVALID_CHUNK_SIZE", "Invalid chunk size"),
        OversizedBytes => (400, "OVERSIZED_BYTES", "Chunk bytes are too large"),
        OversizedDataPath => (400, "OVERSIZED_DATA_PATH", "Data path is too large"),
        OffsetExceedsSize => (400, "OFFSET_EXCEEDS_SIZE", "Offset exceeds data size"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct InsufficientBalance {
    pub required_amount: String,
    pub balance: String,
}

impl ProblemExtension for InsufficientBalance {
    type Code = NodeCode;
    const CODE: NodeCode = NodeCode::InsufficientBalance;
    const MEMBERS: &'static [&'static str] = &["requiredAmount", "balance"];
}
