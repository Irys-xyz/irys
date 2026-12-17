use std::{collections::HashSet, sync::Arc, time::Duration};

use actix_web::error::PayloadError;
use actix_web::http::header::{CONNECTION, CONTENT_LENGTH, HOST, HeaderMap, HeaderName, TRAILER};
use actix_web::{HttpRequest, HttpResponse, web};
use awc::{
    Client,
    error::{ConnectError, SendRequestError},
};
use futures_util::{Stream, StreamExt as _};
use irys_api_routes::problem::{CommonCode, NodeCode};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    ApiState,
    conventions::{ProblemResponse, passthrough_response},
};

const REQUEST_BODY_LIMIT: usize = 5 * 1024 * 1024;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_BODY_TIMEOUT: Duration = Duration::from_secs(10);
const PERMIT_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum ProxyError {
    RequestError(String),
    ParseError(String),
    ContentTooLarge,
    Timeout,
    Unavailable,
}

impl std::fmt::Display for ProxyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestError(error) => write!(formatter, "request error: {error}"),
            Self::ParseError(error) => write!(formatter, "parse error: {error}"),
            Self::ContentTooLarge => formatter.write_str("request body exceeds 5 MiB"),
            Self::Timeout => formatter.write_str("execution RPC timed out"),
            Self::Unavailable => formatter.write_str("execution RPC concurrency is saturated"),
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
            Self::ContentTooLarge => ProblemResponse::new(CommonCode::ContentTooLarge).finish(),
            Self::Timeout => ProblemResponse::new(NodeCode::UpstreamTimeout)
                .retry_after(PERMIT_WAIT)
                .finish(),
            Self::Unavailable => ProblemResponse::new(CommonCode::Unavailable)
                .retry_after(PERMIT_WAIT)
                .finish(),
        }
    }
}

#[utoipa::path(
    post,
    path = "/v1/execution-rpc",
    operation_id = "executionRpc",
    summary = "Execution JSON-RPC",
    description = "Forward a JSON-RPC request to the execution client. A successful response is the execution client body, unchanged.",
    request_body(content = serde_json::Value, description = "A JSON-RPC request."),
    responses(
        (status = 200, description = "The execution client response, forwarded unchanged.", body = serde_json::Value),
        (status = 400, description = "Problem (`MALFORMED_BODY`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 413, description = "Problem (`CONTENT_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 502, description = "Problem (`UPSTREAM_FAILED`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try."))),
        (status = 504, description = "Problem (`UPSTREAM_TIMEOUT`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn proxy(
    request: HttpRequest,
    mut payload: web::Payload,
    client: web::Data<Client>,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ProxyError> {
    let (body, permit) =
        admit_request(&request, &mut payload, &state.execution_rpc_admission).await?;
    let deadline = tokio::time::Instant::now() + TOTAL_TIMEOUT;

    let mut upstream_request = client
        .post(&state.reth_http_url)
        .no_decompress()
        .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()));
    let named_headers = connection_named_headers(request.headers());
    for (name, value) in request.headers() {
        if !drop_header(name, &named_headers) {
            upstream_request = upstream_request.append_header((name.clone(), value.clone()));
        }
    }

    let upstream = upstream_request
        .send_body(body)
        .await
        .map_err(map_send_error)?;
    let mut response = HttpResponse::build(upstream.status());
    let named_headers = connection_named_headers(upstream.headers());
    for (name, value) in upstream.headers() {
        if !drop_header(name, &named_headers) {
            response.append_header((name.clone(), value.clone()));
        }
    }

    let body = forward_body_until_deadline(upstream, permit, deadline);
    Ok(passthrough_response(response.streaming(body)))
}

/// Reads the body before it takes a permit: a client that stops sending must not hold one.
async fn admit_request<S>(
    request: &HttpRequest,
    payload: &mut S,
    admission: &Arc<Semaphore>,
) -> Result<(web::Bytes, OwnedSemaphorePermit), ProxyError>
where
    S: Stream<Item = Result<web::Bytes, PayloadError>> + Unpin,
{
    let body = tokio::time::timeout(REQUEST_BODY_TIMEOUT, read_request_body(request, payload))
        .await
        .map_err(|_| {
            ProxyError::ParseError("the request body did not arrive in time".to_owned())
        })??;
    Ok((body, acquire_permit(admission).await?))
}

async fn acquire_permit(admission: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ProxyError> {
    tokio::time::timeout(PERMIT_WAIT, Arc::clone(admission).acquire_owned())
        .await
        .map_err(|_| ProxyError::Unavailable)?
        .map_err(|error| ProxyError::RequestError(error.to_string()))
}

async fn read_request_body<S>(
    request: &HttpRequest,
    payload: &mut S,
) -> Result<web::Bytes, ProxyError>
where
    S: Stream<Item = Result<web::Bytes, PayloadError>> + Unpin,
{
    if request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > REQUEST_BODY_LIMIT)
    {
        return Err(ProxyError::ContentTooLarge);
    }
    let mut body = web::BytesMut::new();
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|error| ProxyError::ParseError(error.to_string()))?;
        let length = body
            .len()
            .checked_add(chunk.len())
            .ok_or(ProxyError::ContentTooLarge)?;
        if length > REQUEST_BODY_LIMIT {
            return Err(ProxyError::ContentTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

/// Copies the upstream body in a task on this worker (the upstream body is not
/// `Send`). The task owns the permit, so a client that stops reading cannot keep
/// it after the deadline.
///
/// `Ok(None)` marks the end of the upstream body. Without it the stream ends
/// with an error: a cut body must not look complete to the client.
fn forward_body_until_deadline<S, E>(
    upstream: S,
    permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
) -> impl Stream<Item = Result<web::Bytes, actix_web::Error>>
where
    S: Stream<Item = Result<web::Bytes, E>> + 'static,
    E: std::fmt::Display + 'static,
{
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    tokio::task::spawn_local(async move {
        let _permit = permit;
        let copy = async {
            let mut upstream = std::pin::pin!(upstream);
            loop {
                let item = upstream.next().await.transpose();
                let last = !matches!(item, Ok(Some(_)));
                let item = item.map_err(|error| error.to_string());
                if sender.send(item).await.is_err() || last {
                    break;
                }
            }
        };
        tokio::select! {
            () = sender.closed() => {}
            _ = tokio::time::timeout_at(deadline, copy) => {}
        }
    });
    async_stream::stream! {
        loop {
            match receiver.recv().await {
                Some(Ok(Some(bytes))) => yield Ok(bytes),
                Some(Ok(None)) => break,
                Some(Err(error)) => {
                    yield Err(actix_web::error::ErrorBadGateway(error));
                    break;
                }
                None => {
                    yield Err(actix_web::error::ErrorGatewayTimeout(
                        "execution RPC response timed out",
                    ));
                    break;
                }
            }
        }
    }
}

fn map_send_error(error: SendRequestError) -> ProxyError {
    if matches!(
        error,
        SendRequestError::Timeout | SendRequestError::Connect(ConnectError::Timeout)
    ) {
        ProxyError::Timeout
    } else {
        ProxyError::RequestError(error.to_string())
    }
}

const HOP_BY_HOP_HEADERS: [HeaderName; 9] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-authenticate"),
    HeaderName::from_static("proxy-authorization"),
    HeaderName::from_static("te"),
    TRAILER,
    HeaderName::from_static("transfer-encoding"),
    HeaderName::from_static("upgrade"),
    HeaderName::from_static("proxy-connection"),
];

fn connection_named_headers(headers: &HeaderMap) -> HashSet<HeaderName> {
    headers
        .get_all(CONNECTION)
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::try_from(name.trim()).ok())
        .collect()
}

fn drop_header(name: &HeaderName, connection_named: &HashSet<HeaderName>) -> bool {
    *name == HOST
        || *name == CONTENT_LENGTH
        || HOP_BY_HOP_HEADERS.contains(name)
        || connection_named.contains(name)
}

#[cfg(test)]
mod tests {
    use actix_web::http::header;
    use actix_web::{App, middleware::from_fn, test as actix_test};
    use rstest::rstest;

    use super::*;
    use crate::conventions::problem_layer;

    #[rstest]
    #[case("connection", true)]
    #[case("keep-alive", true)]
    #[case("proxy-authenticate", true)]
    #[case("transfer-encoding", true)]
    #[case("upgrade", true)]
    #[case("proxy-authorization", true)]
    #[case("te", true)]
    #[case("trailer", true)]
    #[case("host", true)]
    #[case("content-length", true)]
    #[case("content-type", false)]
    #[case("authorization", false)]
    fn hop_by_hop_detection(#[case] header: &str, #[case] expected: bool) {
        let name = HeaderName::try_from(header).expect("header name");
        assert_eq!(drop_header(&name, &HashSet::new()), expected);
    }

    #[test]
    fn connection_nominated_headers_are_removed_in_either_direction() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, header::HeaderValue::from_static("X-One, x-two"));
        let named = connection_named_headers(&headers);
        assert!(drop_header(&HeaderName::from_static("x-one"), &named));
        assert!(drop_header(&HeaderName::from_static("x-two"), &named));
        assert!(!drop_header(&HeaderName::from_static("x-three"), &named));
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

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_sending_holds_no_permit() {
        let admission = Arc::new(Semaphore::new(1));
        let request = actix_test::TestRequest::post().to_http_request();
        let mut stalled = futures_util::stream::pending::<Result<web::Bytes, PayloadError>>();
        let stalled_request = admit_request(&request, &mut stalled, &admission);
        tokio::pin!(stalled_request);
        assert!(
            tokio::time::timeout(REQUEST_BODY_TIMEOUT / 2, stalled_request.as_mut())
                .await
                .is_err()
        );

        let mut sent = futures_util::stream::iter([Ok(web::Bytes::from_static(b"{}"))]);
        let (body, _permit) = admit_request(&request, &mut sent, &admission)
            .await
            .expect("the permit is free");
        assert_eq!(body, "{}");

        assert!(matches!(
            stalled_request.await,
            Err(ProxyError::ParseError(_))
        ));
    }

    #[actix_web::test]
    async fn a_full_proxy_group_is_unavailable_with_retry_after() {
        let admission = Arc::new(Semaphore::new(1));
        let _held = Arc::clone(&admission)
            .acquire_owned()
            .await
            .expect("permit");
        let app = actix_test::init_service(
            App::new()
                .app_data(web::Data::new(admission))
                .route(
                    "/",
                    web::get().to(|admission: web::Data<Arc<Semaphore>>| async move {
                        acquire_permit(admission.get_ref())
                            .await
                            .map(|_| HttpResponse::Ok())
                    }),
                )
                .wrap(from_fn(problem_layer)),
        )
        .await;
        let response =
            actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request())
                .await;
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            response.headers().get(header::RETRY_AFTER).expect("retry"),
            "1"
        );
    }

    #[actix_web::test]
    async fn an_upstream_timeout_is_a_gateway_timeout_problem() {
        let app = actix_test::init_service(App::new().wrap(from_fn(problem_layer)).route(
            "/",
            web::post().to(|| async { Err::<HttpResponse, _>(ProxyError::Timeout) }),
        ))
        .await;
        let response =
            actix_test::call_service(&app, actix_test::TestRequest::post().uri("/").to_request())
                .await;
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            response.headers().get(header::RETRY_AFTER).expect("retry"),
            "1"
        );
        let problem: serde_json::Value = actix_test::read_body_json(response).await;
        assert_eq!(problem["code"], "UPSTREAM_TIMEOUT");
    }

    #[actix_web::test]
    async fn an_upstream_http_error_status_passes_through() {
        let app = actix_test::init_service(App::new().wrap(from_fn(problem_layer)).route(
            "/",
            web::post().to(|| async {
                Ok::<HttpResponse, ProxyError>(passthrough_response(
                    HttpResponse::InternalServerError().json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "error": {"code": -32603, "message": "boom"},
                        "id": 1
                    })),
                ))
            }),
        ))
        .await;
        let response =
            actix_test::call_service(&app, actix_test::TestRequest::post().uri("/").to_request())
                .await;
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert!(body.get("code").is_none());
    }

    #[actix_web::test]
    async fn a_slow_proxy_reader_releases_the_permit_at_the_time_limit() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission)
            .acquire_owned()
            .await
            .expect("permit");
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        let pending = futures_util::stream::pending::<Result<web::Bytes, String>>();
        // Hold the stream and do not poll it. The worker must still drop the permit.
        let _body = forward_body_until_deadline(pending, permit, deadline);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            admission.available_permits(),
            1,
            "the permit must drop at the deadline even when the client is not reading"
        );
    }

    #[actix_web::test]
    async fn a_body_cut_at_the_time_limit_does_not_look_complete() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission)
            .acquire_owned()
            .await
            .expect("permit");
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        let endless =
            futures_util::stream::repeat_with(|| Ok::<_, String>(web::Bytes::from_static(b"part")));
        let body = forward_body_until_deadline(endless, permit, deadline);
        // The reader starts after the limit, with a part still in the channel.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let items: Vec<_> = body.collect().await;
        assert!(items.len() > 1, "the buffered part is delivered first");
        assert!(items.last().expect("last item").is_err());
    }

    #[actix_web::test]
    async fn a_whole_body_ends_without_an_error() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission)
            .acquire_owned()
            .await
            .expect("permit");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let upstream = futures_util::stream::iter([
            Ok::<_, String>(web::Bytes::from_static(b"one")),
            Ok(web::Bytes::from_static(b"two")),
        ]);
        let items: Vec<_> = forward_body_until_deadline(upstream, permit, deadline)
            .map(|item| item.expect("body part"))
            .collect()
            .await;
        assert_eq!(items, ["one", "two"]);
        tokio::task::yield_now().await;
        assert_eq!(admission.available_permits(), 1);
    }
}
