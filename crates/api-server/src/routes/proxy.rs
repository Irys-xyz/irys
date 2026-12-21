use actix_web::{
    HttpRequest, HttpResponse,
    error::PayloadError,
    http::{Method, StatusCode, header},
    web::{self, Bytes, Data, Payload},
};
use futures::{
    SinkExt as _, StreamExt as _,
    channel::mpsc,
    future::{self, Either},
};
use std::{pin::pin, time::Duration};

use crate::ApiState;

/// Time to send the request and receive the response head. The response body
/// then streams without a limit.
const PROXY_TIMEOUT: Duration = Duration::from_secs(30);
/// TCP connect timeout (the default of the awc client this proxy used before).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Request body chunks buffered between the incoming payload and the upstream request.
const BODY_CHANNEL_CAPACITY: usize = 8;

#[derive(Debug)]
pub enum ProxyError {
    RequestError(String),
    MethodNotAllowed,
}

impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestError(e) => write!(f, "Request error: {e}"),
            Self::MethodNotAllowed => write!(f, "Method not allowed"),
        }
    }
}

impl actix_web::ResponseError for ProxyError {
    fn error_response(&self) -> HttpResponse {
        match self {
            Self::RequestError(_) => HttpResponse::BadGateway().finish(),
            Self::MethodNotAllowed => HttpResponse::MethodNotAllowed().finish(),
        }
    }
}

/// The client for [`proxy`]. Register one per server as `Data<reqwest::Client>`.
pub fn proxy_client() -> reqwest::Client {
    reqwest::Client::builder()
        // Dedicated to the node's local Reth listener: never route through HTTP_PROXY.
        .no_proxy()
        // <- very important! Bodies pass through still encoded, and the client's
        // `Accept-Encoding` is forwarded. These hold even if a dependency turns on a
        // reqwest decompression feature.
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .expect("proxy reqwest client builds")
}

pub async fn proxy(
    req: HttpRequest,
    payload: Payload,
    client: Data<reqwest::Client>,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ProxyError> {
    let target_uri = &state.reth_http_url;

    let (method, has_body) = match *req.method() {
        Method::GET => (reqwest::Method::GET, false),
        Method::POST => (reqwest::Method::POST, true),
        Method::PUT => (reqwest::Method::PUT, true),
        Method::DELETE => (reqwest::Method::DELETE, false),
        Method::HEAD => (reqwest::Method::HEAD, false),
        Method::OPTIONS => (reqwest::Method::OPTIONS, false),
        Method::PATCH => (reqwest::Method::PATCH, true),
        _ => return Err(ProxyError::MethodNotAllowed),
    };

    // Forward relevant headers
    let mut headers = reqwest::header::HeaderMap::new();
    for (header_name, header_value) in req.headers() {
        // Skip hop-by-hop headers
        if is_hop_by_hop_header(header_name.as_str()) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(header_name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(header_value.as_bytes()),
        ) {
            // `insert`, not `append`: a repeated header keeps its last value.
            headers.insert(name, value);
        }
    }
    let client_req = client.request(method, target_uri).headers(headers);

    // Send the request with the payload for methods that support it
    let send = async {
        if !has_body {
            return client_req.send().await;
        }
        // The actix payload is not `Send`, so this task copies it into a channel
        // that the request body reads.
        let (tx, rx) = mpsc::channel(BODY_CHANNEL_CAPACITY);
        let send = pin!(client_req.body(reqwest::Body::wrap_stream(rx)).send());
        let copy = pin!(forward_payload(payload, tx));
        match future::select(send, copy).await {
            // Stop reading the payload once the response head is in.
            Either::Left((response, _)) => response,
            Either::Right(((), send)) => send.await,
        }
    };
    let response = tokio::time::timeout(PROXY_TIMEOUT, send)
        .await
        .map_err(|_| ProxyError::RequestError(format!("timed out after {PROXY_TIMEOUT:?}")))?
        .map_err(|e| ProxyError::RequestError(e.to_string()))?;

    // Build response
    let status = StatusCode::from_u16(response.status().as_u16())
        .map_err(|e| ProxyError::RequestError(e.to_string()))?;
    let mut client_response = HttpResponse::build(status);

    // Forward response headers
    for (header_name, header_value) in response.headers() {
        if is_hop_by_hop_header(header_name.as_str()) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(header_name.as_str().as_bytes()),
            header::HeaderValue::from_bytes(header_value.as_bytes()),
        ) {
            client_response.insert_header((name, value));
        }
    }

    // Stream the response body
    Ok(client_response.streaming(response.bytes_stream()))
}

/// Copies the incoming payload into `tx`. Stops after the first payload error
/// (which fails the upstream request) or when the request body is dropped.
async fn forward_payload(mut payload: Payload, mut tx: mpsc::Sender<Result<Bytes, PayloadError>>) {
    while let Some(chunk) = payload.next().await {
        let failed = chunk.is_err();
        if tx.send(chunk).await.is_err() || failed {
            return;
        }
    }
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
}
