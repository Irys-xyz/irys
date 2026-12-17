use actix_web::{
    HttpRequest, HttpResponse,
    web::{self, Data, Payload},
};
use awc::Client;
use irys_api_routes::problem::{CommonCode, NodeCode};
use std::time::Duration;

use crate::{
    ApiState,
    conventions::{ProblemResponse, passthrough_response},
};

#[derive(Debug)]
pub enum ProxyError {
    RequestError(String),
    ParseError(String),
    MethodNotAllowed,
}

impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestError(e) => write!(f, "Request error: {e}"),
            Self::ParseError(e) => write!(f, "Parse error: {e}"),
            Self::MethodNotAllowed => write!(f, "Method not allowed"),
        }
    }
}

impl actix_web::ResponseError for ProxyError {
    fn error_response(&self) -> HttpResponse {
        match self {
            Self::RequestError(error) => ProblemResponse::new(NodeCode::UpstreamFailed)
                .internal(error)
                .finish(),
            Self::ParseError(error) => ProblemResponse::new(CommonCode::MalformedBody)
                .internal(error)
                .finish(),
            Self::MethodNotAllowed => ProblemResponse::new(CommonCode::MethodNotAllowed).finish(),
        }
    }
}

pub async fn proxy(
    req: HttpRequest,
    payload: Payload,
    client: Data<Client>,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ProxyError> {
    let target_uri = &state.reth_http_url;

    // Create a new client request
    let mut client_req = match *req.method() {
        actix_web::http::Method::GET => client.get(target_uri),
        actix_web::http::Method::POST => client.post(target_uri),
        actix_web::http::Method::PUT => client.put(target_uri),
        actix_web::http::Method::DELETE => client.delete(target_uri),
        actix_web::http::Method::HEAD => client.head(target_uri),
        actix_web::http::Method::OPTIONS => client.options(target_uri),
        actix_web::http::Method::PATCH => client.patch(target_uri),
        _ => return Err(ProxyError::MethodNotAllowed),
    }
    .no_decompress() // <- very important!
    .timeout(Duration::from_secs(30));

    // Forward relevant headers
    for (header_name, header_value) in req.headers() {
        // Skip hop-by-hop headers
        if !is_hop_by_hop_header(header_name.as_str()) {
            client_req = client_req.insert_header((header_name.clone(), header_value.clone()));
        }
    }

    // Send the request with the payload for methods that support it
    let response = match req.method() {
        &actix_web::http::Method::POST
        | &actix_web::http::Method::PUT
        | &actix_web::http::Method::PATCH => client_req
            .send_stream(payload)
            .await
            .map_err(|error| ProxyError::RequestError(error.to_string()))?,
        _ => client_req
            .send()
            .await
            .map_err(|error| ProxyError::RequestError(error.to_string()))?,
    };

    // Build response
    let mut client_response = HttpResponse::build(response.status());

    // Forward response headers
    for (header_name, header_value) in response.headers() {
        if !is_hop_by_hop_header(header_name.as_str()) {
            client_response.insert_header((header_name.clone(), header_value.clone()));
        }
    }

    // Stream the response body
    Ok(passthrough_response(client_response.streaming(response)))
}

const HOP_BY_HOP_HEADERS: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

fn is_hop_by_hop_header(header: &str) -> bool {
    HOP_BY_HOP_HEADERS.contains(&header.to_lowercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conventions::problem_layer;
    use actix_web::{App, middleware::from_fn, test as actix_test};
    use rstest::rstest;

    #[rstest]
    #[case("connection", true)]
    #[case("Connection", true)]
    #[case("CONNECTION", true)]
    #[case("keep-alive", true)]
    #[case("Keep-Alive", true)]
    #[case("proxy-authenticate", true)]
    #[case("transfer-encoding", true)]
    #[case("Transfer-Encoding", true)]
    #[case("upgrade", true)]
    #[case("proxy-authorization", true)]
    #[case("te", true)]
    #[case("trailers", true)]
    #[case("content-type", false)]
    #[case("authorization", false)]
    #[case("accept", false)]
    #[case("x-custom-header", false)]
    fn hop_by_hop_detection(#[case] header: &str, #[case] expected: bool) {
        assert_eq!(is_hop_by_hop_header(header), expected);
    }

    #[actix_web::test]
    async fn proxy_failure_is_a_bad_gateway_problem() {
        let app = actix_test::init_service(App::new().wrap(from_fn(problem_layer)).route(
            "/",
            web::get().to(|| async {
                Err::<HttpResponse, _>(ProxyError::RequestError("upstream closed".to_owned()))
            }),
        ))
        .await;
        let response =
            actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request())
                .await;
        assert_eq!(response.status(), actix_web::http::StatusCode::BAD_GATEWAY);
        let problem: serde_json::Value = actix_test::read_body_json(response).await;
        assert_eq!(problem["code"], "UPSTREAM_FAILED");
    }
}
