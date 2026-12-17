use actix_web::{HttpResponse, ResponseError as _, http::header::ContentType, web};

use crate::{ApiState, error::ApiError};

#[utoipa::path(
    get,
    path = "/v1/network/config",
    operation_id = "getNetworkConfig",
    summary = "Consensus configuration",
    description = "The canonical consensus configuration JSON.",
    responses(
        (status = 200, description = "Consensus configuration.", body = irys_types::ConsensusConfig),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn get_config(state: web::Data<ApiState>) -> HttpResponse {
    match &state.cache.network_config_body {
        Ok(body) => HttpResponse::Ok()
            .content_type(ContentType::json())
            .body(body.clone()),
        Err(error) => ApiError::Internal {
            err: format!("failed to cache network config: {error}"),
        }
        .error_response(),
    }
}
