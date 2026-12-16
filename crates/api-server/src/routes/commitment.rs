use crate::{ApiState, error::ApiError, routes::tx_ingress::ingest_transaction};
use actix_web::http::StatusCode;
use actix_web::{
    HttpResponse,
    web::{self, Json},
};
use irys_types::{CommitmentTransaction, UnixTimestamp, VersionDiscriminant as _};

pub async fn post_commitment_tx(
    state: web::Data<ApiState>,
    body: Json<CommitmentTransaction>,
) -> Result<HttpResponse, ApiError> {
    let tx = body.into_inner();

    let now = UnixTimestamp::now()
        .map_err(|_| ApiError::from(("System time error", StatusCode::INTERNAL_SERVER_ERROR)))?;

    let hardforks = &state.config.consensus.hardforks;
    if !hardforks.is_commitment_version_valid(tx.version(), now) {
        let minimum = hardforks
            .minimum_commitment_version_at(now)
            .ok_or_else(|| {
                ApiError::from((
                    "Internal configuration error",
                    StatusCode::INTERNAL_SERVER_ERROR,
                ))
            })?;
        return Err(ApiError::InvalidTransactionVersion {
            version: tx.version(),
            minimum,
        });
    }

    ingest_transaction(&state, tx.into()).await
}
