use actix_web::{HttpResponse, ResponseError as _, http::header::ContentType, web};

use crate::{ApiState, error::ApiError};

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
