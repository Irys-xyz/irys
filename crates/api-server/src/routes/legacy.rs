use actix_web::{HttpResponse, body::MessageBody, dev::ServiceResponse, middleware::Next, web};
use irys_api_routes::{LegacyRoute, Method};
use irys_types::{DataTransactionHeader, UnpackedChunk, option_u64_stringify};
use serde::Serialize;

use crate::{
    ApiState,
    error::ApiError,
    extract::Json,
    registration::register,
    routes::{block, block_index, index, ledger, peer_list, post_chunk, price, tx},
};

async fn add_deprecation_header(
    request: actix_web::dev::ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let mut response = next.call(request).await?;
    // This scope also answers each path that no route matches.
    if response.request().match_pattern().is_none() {
        return Ok(response);
    }
    response.headers_mut().insert(
        actix_web::http::header::HeaderName::from_static("deprecation"),
        actix_web::http::header::HeaderValue::from_static("true"),
    );
    Ok(response)
}

async fn post_tx(
    state: web::Data<ApiState>,
    body: Json<DataTransactionHeader>,
) -> Result<HttpResponse, ApiError> {
    tx::post_tx_inner(state, body.into_inner(), tx::PostTxResponse::Legacy).await
}

async fn post_chunk(
    state: web::Data<ApiState>,
    body: Json<UnpackedChunk>,
) -> Result<HttpResponse, ApiError> {
    post_chunk::post_chunk_inner(
        state,
        body.into_inner(),
        post_chunk::PostChunkResponse::Legacy,
    )
    .await
}

async fn get_tx_promotion_status(
    state: web::Data<ApiState>,
    path: crate::extract::Path<tx::TxPath>,
) -> Result<crate::extract::Json<LegacyPromotionStatus>, ApiError> {
    tx::get_tx_promotion_status_inner(state, path)
        .await
        .map(|promotion_height| crate::extract::Json(LegacyPromotionStatus { promotion_height }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyPromotionStatus {
    #[serde(with = "option_u64_stringify")]
    promotion_height: Option<u64>,
}

pub fn routes() -> impl actix_web::dev::HttpServiceFactory {
    web::scope("")
        .service(
            register(LegacyRoute::Block)
                .on(Method::Get, block::get_block_without_poa)
                .finish(),
        )
        .service(
            register(LegacyRoute::BlockFull)
                .on(Method::Get, block::get_block_with_poa)
                .finish(),
        )
        .service(
            register(LegacyRoute::BlockIndex)
                .on(Method::Get, block_index::legacy_block_index_route)
                .finish(),
        )
        .service(
            register(LegacyRoute::Tx)
                .on(Method::Post, post_tx)
                .app_data(
                    crate::extract::JsonBodyConfig::default().limit(crate::TRANSACTION_BODY_LIMIT),
                )
                .finish(),
        )
        .service(
            register(LegacyRoute::TxById)
                .on(Method::Get, tx::get_transaction_api)
                .finish(),
        )
        .service(
            register(LegacyRoute::TxStatus)
                .on(Method::Get, tx::get_tx_status)
                .finish(),
        )
        .service(
            register(LegacyRoute::TxPromotionStatus)
                .on(Method::Get, get_tx_promotion_status)
                .finish(),
        )
        .service(
            register(LegacyRoute::TxLocalDataStartOffset)
                .on(Method::Get, tx::get_tx_local_start_offset)
                .finish(),
        )
        .service(
            register(LegacyRoute::Chunk)
                .on(Method::Post, post_chunk)
                .app_data(crate::extract::JsonBodyConfig::default().limit(crate::CHUNK_BODY_LIMIT))
                .finish(),
        )
        .service(
            register(LegacyRoute::Price)
                .on(Method::Get, price::get_legacy_price)
                .finish(),
        )
        .service(
            register(LegacyRoute::LedgerOffsetTx)
                .on(Method::Get, ledger::get_legacy_tx_by_ledger_offset)
                .finish(),
        )
        .service(
            register(LegacyRoute::PeerList)
                .on(Method::Get, peer_list::peer_list_route)
                .finish(),
        )
        .service(
            register(LegacyRoute::Ready)
                .on(Method::Get, index::legacy_ready_route)
                .finish(),
        )
        .wrap(actix_web::middleware::from_fn(add_deprecation_header))
}
