use crate::{
    ApiState,
    error::{ApiError, MEMPOOL_FULL_RETRY_AFTER, NO_CANONICAL_CHAIN_RETRY_AFTER},
    extract::Json,
    routes::tx_ingress::{MEMPOOL_REPLY_TIMEOUT, ingest_via_mempool},
};
use actix_web::{HttpResponse, web};
use irys_actors::mempool_service::{MempoolServiceMessage, TxIngressError};
use irys_types::{
    CommitmentTransaction, CommitmentTransactionMetadata, CommitmentTransactionV1,
    CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2, CommitmentV1WithMetadata,
    CommitmentV2WithMetadata, H256, IrysAddress, IrysSignature, U256, UnixTimestamp,
    VersionDiscriminant as _, string_u64,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", tag = "type", deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub enum CommitmentTypeRequest {
    // Empty braces: serde ignores unknown members of a tagged unit variant.
    Stake {},
    Pledge {
        #[schema(value_type = irys_types::openapi::DecimalString)]
        #[serde(rename = "pledgeCountBeforeExecuting")]
        #[serde(with = "string_u64")]
        pledge_count_before_executing: u64,
    },
    Unpledge {
        #[schema(value_type = irys_types::openapi::DecimalString)]
        #[serde(rename = "pledgeCountBeforeExecuting")]
        #[serde(with = "string_u64")]
        pledge_count_before_executing: u64,
        #[serde(rename = "partitionHash")]
        partition_hash: H256,
    },
    Unstake {},
    UpdateRewardAddress {
        #[serde(rename = "newRewardAddress")]
        new_reward_address: IrysAddress,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub struct CommitmentTransactionRequest {
    version: u8,
    id: H256,
    anchor: H256,
    signer: IrysAddress,
    commitment_type: CommitmentTypeRequest,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    chain_id: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    fee: u64,
    value: U256,
    signature: IrysSignature,
}

impl From<CommitmentTypeV1> for CommitmentTypeRequest {
    fn from(value: CommitmentTypeV1) -> Self {
        match value {
            CommitmentTypeV1::Stake => Self::Stake {},
            CommitmentTypeV1::Pledge {
                pledge_count_before_executing,
            } => Self::Pledge {
                pledge_count_before_executing,
            },
            CommitmentTypeV1::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            } => Self::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            },
            CommitmentTypeV1::Unstake => Self::Unstake {},
        }
    }
}

impl From<CommitmentTypeV2> for CommitmentTypeRequest {
    fn from(value: CommitmentTypeV2) -> Self {
        match value {
            CommitmentTypeV2::Stake => Self::Stake {},
            CommitmentTypeV2::Pledge {
                pledge_count_before_executing,
            } => Self::Pledge {
                pledge_count_before_executing,
            },
            CommitmentTypeV2::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            } => Self::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            },
            CommitmentTypeV2::Unstake => Self::Unstake {},
            CommitmentTypeV2::UpdateRewardAddress { new_reward_address } => {
                Self::UpdateRewardAddress { new_reward_address }
            }
        }
    }
}

impl From<CommitmentTransaction> for CommitmentTransactionRequest {
    fn from(value: CommitmentTransaction) -> Self {
        match value {
            CommitmentTransaction::V1(wrapper) => Self {
                version: 1,
                id: wrapper.tx.id,
                anchor: wrapper.tx.anchor,
                signer: wrapper.tx.signer,
                commitment_type: wrapper.tx.commitment_type.into(),
                chain_id: wrapper.tx.chain_id,
                fee: wrapper.tx.fee,
                value: wrapper.tx.value,
                signature: wrapper.tx.signature,
            },
            CommitmentTransaction::V2(wrapper) => Self {
                version: 2,
                id: wrapper.tx.id,
                anchor: wrapper.tx.anchor,
                signer: wrapper.tx.signer,
                commitment_type: wrapper.tx.commitment_type.into(),
                chain_id: wrapper.tx.chain_id,
                fee: wrapper.tx.fee,
                value: wrapper.tx.value,
                signature: wrapper.tx.signature,
            },
        }
    }
}

impl TryFrom<CommitmentTransactionRequest> for CommitmentTransaction {
    type Error = ApiError;

    fn try_from(value: CommitmentTransactionRequest) -> Result<Self, Self::Error> {
        let common = (
            value.id,
            value.anchor,
            value.signer,
            value.chain_id,
            value.fee,
            value.value,
            value.signature,
        );
        match (value.version, value.commitment_type) {
            (1, CommitmentTypeRequest::Stake {}) => {
                Ok(Self::V1(commitment_v1(common, CommitmentTypeV1::Stake)))
            }
            (
                1,
                CommitmentTypeRequest::Pledge {
                    pledge_count_before_executing,
                },
            ) => Ok(Self::V1(commitment_v1(
                common,
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing,
                },
            ))),
            (
                1,
                CommitmentTypeRequest::Unpledge {
                    pledge_count_before_executing,
                    partition_hash,
                },
            ) => Ok(Self::V1(commitment_v1(
                common,
                CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing,
                    partition_hash,
                },
            ))),
            (1, CommitmentTypeRequest::Unstake {}) => {
                Ok(Self::V1(commitment_v1(common, CommitmentTypeV1::Unstake)))
            }
            (1, CommitmentTypeRequest::UpdateRewardAddress { .. }) => {
                Err(ApiError::InvalidCommitment {
                    err: "commitment type is not valid for version 1".to_owned(),
                })
            }
            (2, commitment_type) => Ok(Self::V2(commitment_v2(common, commitment_type))),
            (version, _) => Err(ApiError::InvalidTransactionVersion {
                version,
                minimum: 1,
            }),
        }
    }
}

type CommitmentFields = (H256, H256, IrysAddress, u64, u64, U256, IrysSignature);

fn commitment_v1(
    fields: CommitmentFields,
    commitment_type: CommitmentTypeV1,
) -> CommitmentV1WithMetadata {
    let (id, anchor, signer, chain_id, fee, value, signature) = fields;
    CommitmentV1WithMetadata {
        tx: CommitmentTransactionV1 {
            id,
            anchor,
            signer,
            commitment_type,
            chain_id,
            fee,
            value,
            signature,
        },
        metadata: CommitmentTransactionMetadata::new(),
    }
}

fn commitment_v2(
    fields: CommitmentFields,
    commitment_type: CommitmentTypeRequest,
) -> CommitmentV2WithMetadata {
    let commitment_type = match commitment_type {
        CommitmentTypeRequest::Stake {} => CommitmentTypeV2::Stake,
        CommitmentTypeRequest::Pledge {
            pledge_count_before_executing,
        } => CommitmentTypeV2::Pledge {
            pledge_count_before_executing,
        },
        CommitmentTypeRequest::Unpledge {
            pledge_count_before_executing,
            partition_hash,
        } => CommitmentTypeV2::Unpledge {
            pledge_count_before_executing,
            partition_hash,
        },
        CommitmentTypeRequest::Unstake {} => CommitmentTypeV2::Unstake,
        CommitmentTypeRequest::UpdateRewardAddress { new_reward_address } => {
            CommitmentTypeV2::UpdateRewardAddress { new_reward_address }
        }
    };
    let (id, anchor, signer, chain_id, fee, value, signature) = fields;
    CommitmentV2WithMetadata {
        tx: CommitmentTransactionV2 {
            id,
            anchor,
            signer,
            commitment_type,
            chain_id,
            fee,
            value,
            signature,
        },
        metadata: CommitmentTransactionMetadata::new(),
    }
}

#[utoipa::path(
    post,
    path = "/v1/commitment-txs",
    operation_id = "submitCommitmentTx",
    summary = "Submit a commitment",
    description = "Accept a commitment transaction.",
    responses(
        (status = 204, description = "The commitment was accepted."),
        (status = 400, description = "Problem (`MALFORMED_BODY`, `UNKNOWN_FIELD`, `INVALID_TRANSACTION_VERSION`, `INVALID_SIGNATURE`, `INVALID_ANCHOR`, `INVALID_COMMITMENT`, `INVALID_LEDGER`, `CHAIN_ID_MISMATCH`, `INVALID_FEE`, `REWARD_ADDRESS_UPDATE_NOT_ALLOWED`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 413, description = "Problem (`CONTENT_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try."))),
        (status = 402, description = "Problem (`INSUFFICIENT_BALANCE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn post_commitment_tx(
    state: web::Data<ApiState>,
    body: Json<CommitmentTransactionRequest>,
) -> Result<HttpResponse, ApiError> {
    let tx: CommitmentTransaction = body.into_inner().try_into()?;

    let now = UnixTimestamp::now().map_err(|error| ApiError::Internal {
        err: format!("system time error: {error}"),
    })?;

    let hardforks = &state.config.consensus.hardforks;
    if !hardforks.is_commitment_version_valid(tx.version(), now) {
        let minimum = hardforks
            .minimum_commitment_version_at(now)
            .ok_or_else(|| ApiError::Internal {
                err: "no minimum commitment version is configured".to_owned(),
            })?;
        return Err(ApiError::InvalidTransactionVersion {
            version: tx.version(),
            minimum,
        });
    }

    process_commitment_transaction(tx, state).await
}

async fn process_commitment_transaction(
    tx: CommitmentTransaction,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ApiError> {
    let inner_result = ingest_via_mempool(
        &state.tx_ingress_admission,
        &state.mempool_service,
        MEMPOOL_REPLY_TIMEOUT,
        |reply| MempoolServiceMessage::IngestCommitmentTxFromApi(tx, reply),
    )
    .await?;
    if let Err(err) = inner_result {
        tracing::warn!("API: {}", err);
        return match err {
            TxIngressError::InvalidSignature(address) => Err(ApiError::InvalidSignature {
                err: format!("{err} (address: {address})"),
            }),
            TxIngressError::Unfunded {
                tx_id,
                required,
                balance,
            } => Err(ApiError::InsufficientBalance {
                tx_id,
                required,
                balance,
            }),
            TxIngressError::Skipped => Ok(HttpResponse::NoContent().finish()),
            TxIngressError::Other(err) => {
                tracing::error!("API: {}", err);
                // we explicitly don't forward these to the user
                Err(ApiError::Internal {
                    err: "failed to ingest transaction".to_owned(),
                })
            }
            TxIngressError::InvalidAnchor(_) => Err(ApiError::InvalidAnchor {
                err: err.to_string(),
            }),
            TxIngressError::DatabaseError(ref db_err) => {
                tracing::error!("API: Database error: {}", db_err);

                Err(ApiError::Internal {
                    err: db_err.clone(),
                })
            }
            TxIngressError::ServiceUninitialized => {
                tracing::error!("API: {}", err);

                Err(ApiError::Internal {
                    err: err.to_string(),
                })
            }
            TxIngressError::CommitmentValidationError(_) => Err(ApiError::InvalidCommitment {
                err: err.to_string(),
            }),
            TxIngressError::InvalidLedger(_) => Err(ApiError::InvalidLedger {
                err: err.to_string(),
            }),
            // A commitment tx signed for another chain is rejected at ingress.
            TxIngressError::ChainIdMismatch { .. } => Err(ApiError::ChainIdMismatch {
                err: err.to_string(),
            }),
            // These variants are only produced by the data-tx ingress path, so they are
            // unreachable here, but the match must stay exhaustive over the shared
            // `TxIngressError`.
            TxIngressError::ZeroDataSize(_)
            | TxIngressError::PrefixSizeExceedsDataSize(_)
            | TxIngressError::DataSizeExceedsMax { .. } => Err(ApiError::Internal {
                err: err.to_string(),
            }),
            TxIngressError::BalanceFetchError { address, reason } => {
                tracing::error!("API: Balance fetch error for {}: {}", address, reason);

                Err(ApiError::Unavailable {
                    err: "unable to verify balance".to_owned(),
                    retry_after: NO_CANONICAL_CHAIN_RETRY_AFTER,
                })
            }
            TxIngressError::MempoolFull(reason) => {
                tracing::warn!("API: Mempool at capacity: {}", reason);

                Err(ApiError::Unavailable {
                    err: "mempool is at capacity".to_owned(),
                    retry_after: MEMPOOL_FULL_RETRY_AFTER,
                })
            }
            TxIngressError::FundMisalignment(reason) => {
                tracing::debug!("Tx has invalid funding params: {}", reason);
                Err(ApiError::InvalidFee { err: reason })
            }
            TxIngressError::InvalidVersion { version, minimum } => {
                // This path is reached when API check passes but mempool check fails,
                // which can happen if hardfork activation occurs between the two checks
                tracing::debug!(
                    "Version validation at mempool level (race during hardfork activation): version={}, minimum={}",
                    version,
                    minimum
                );
                Err(ApiError::InvalidTransactionVersion { version, minimum })
            }
            TxIngressError::UpdateRewardAddressNotAllowed => {
                Err(ApiError::RewardAddressUpdateNotAllowed {
                    err: err.to_string(),
                })
            }
        };
    }

    Ok(HttpResponse::NoContent().finish())
}

#[cfg(test)]
mod tests {
    use irys_types::{Signable as _, Signature};
    use proptest::prelude::*;

    use super::*;

    fn transaction(version: u8, kind: u8, value: u64) -> CommitmentTransaction {
        let signature = IrysSignature::new(Signature::test_signature());
        let id = H256::repeat_byte(value as u8);
        let anchor = H256::repeat_byte(value.wrapping_add(1) as u8);
        let signer = IrysAddress::repeat_byte(value.wrapping_add(2) as u8);
        if version == 1 {
            let commitment_type = match kind % 4 {
                0 => CommitmentTypeV1::Stake,
                1 => CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: value,
                },
                2 => CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing: value,
                    partition_hash: H256::repeat_byte(3),
                },
                _ => CommitmentTypeV1::Unstake,
            };
            CommitmentTransaction::V1(CommitmentV1WithMetadata {
                tx: CommitmentTransactionV1 {
                    id,
                    anchor,
                    signer,
                    commitment_type,
                    chain_id: value,
                    fee: value,
                    value: U256::from(value),
                    signature,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        } else {
            let commitment_type = match kind % 5 {
                0 => CommitmentTypeV2::Stake,
                1 => CommitmentTypeV2::Pledge {
                    pledge_count_before_executing: value,
                },
                2 => CommitmentTypeV2::Unpledge {
                    pledge_count_before_executing: value,
                    partition_hash: H256::repeat_byte(4),
                },
                3 => CommitmentTypeV2::Unstake,
                _ => CommitmentTypeV2::UpdateRewardAddress {
                    new_reward_address: IrysAddress::repeat_byte(5),
                },
            };
            CommitmentTransaction::V2(CommitmentV2WithMetadata {
                tx: CommitmentTransactionV2 {
                    id,
                    anchor,
                    signer,
                    commitment_type,
                    chain_id: value,
                    fee: value,
                    value: U256::from(value),
                    signature,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
    }

    proptest! {
        #[test]
        fn closed_commitment_transaction_round_trip_preserves_every_version(
            version in 1_u8..=2,
            kind: u8,
            value: u64,
        ) {
            let domain = transaction(version, kind, value);
            let json = serde_json::to_value(&domain).expect("serialize domain commitment");
            let request: CommitmentTransactionRequest =
                serde_json::from_value(json).expect("parse closed commitment");
            let round_trip = CommitmentTransaction::try_from(request).expect("convert commitment");

            prop_assert_eq!(&domain, &round_trip);
            prop_assert_eq!(domain.signature_hash(), round_trip.signature_hash());
        }
    }

    #[test]
    fn an_unknown_member_of_any_commitment_type_is_refused() {
        for kind in ["stake", "unstake"] {
            let known = serde_json::json!({ "type": kind });
            assert!(serde_json::from_value::<CommitmentTypeRequest>(known).is_ok());
            let unknown = serde_json::json!({ "type": kind, "future": 1 });
            assert!(serde_json::from_value::<CommitmentTypeRequest>(unknown).is_err());
        }
    }
}
