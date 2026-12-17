//! Shared HTTP error and extractor conventions.

use std::{fmt::Display, time::Duration};

use actix_web::body::{BoxBody, MessageBody};
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::http::header::{
    CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName,
    HeaderValue, RETRY_AFTER, TRANSFER_ENCODING,
};
use actix_web::middleware::Next;
use actix_web::web;
use actix_web::{HttpMessage as _, HttpResponse, ResponseError};
use irys_api_routes::problem::{
    CommonCode, InputError, PROBLEM_JSON, Problem, ProblemCode, ProblemExtension, TraceId,
};
use opentelemetry::trace::TraceContextExt as _;
use rand::RngCore as _;
use serde::Serialize;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::extract::JsonBodyConfig;

pub const SERVER_ERROR_DETAIL: &str = "Quote the traceId when you report this error.";
const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");

/// What a handler decided about a failure. [`problem_layer`] adds the trace id and writes the
/// body, so that every error leaves the server in one form.
struct PendingProblem {
    code: &'static str,
    status: u16,
    title: &'static str,
    type_uri: String,
    detail: Option<String>,
    retry_after_secs: Option<u32>,
    internal: Option<String>,
    errors: Vec<InputError<&'static str>>,
    extension: Option<serde_json::Map<String, serde_json::Value>>,
}

impl PendingProblem {
    fn new<C: ProblemCode>(code: C) -> Self {
        Self {
            code: code.as_str(),
            status: code.status(),
            title: code.title(),
            type_uri: code.type_uri(),
            detail: None,
            retry_after_secs: None,
            internal: None,
            errors: Vec::new(),
            extension: None,
        }
    }
}

/// Marks a response that [`problem_layer`] does not rewrite.
#[derive(Clone, Copy)]
enum Exempt {
    Passthrough,
    Probe,
}

pub struct ProblemResponse {
    pending: PendingProblem,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl ProblemResponse {
    #[must_use]
    pub fn new<C: ProblemCode>(code: C) -> Self {
        Self {
            pending: PendingProblem::new(code),
            headers: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_extension<X: ProblemExtension>(members: &X) -> Self {
        let mut response = Self::new(X::CODE);
        match serde_json::to_value(members) {
            Ok(serde_json::Value::Object(map)) => response.pending.extension = Some(map),
            other => tracing::error!(?other, "Problem extension is not a JSON object"),
        }
        response
    }

    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.pending.detail = Some(detail.into());
        self
    }

    #[must_use]
    pub fn errors(mut self, errors: Vec<InputError<&'static str>>) -> Self {
        self.pending.errors = errors;
        self
    }

    #[must_use]
    pub fn retry_after(mut self, wait: Duration) -> Self {
        let seconds = wait
            .as_secs()
            .saturating_add(u64::from(wait.subsec_nanos() > 0));
        self.pending.retry_after_secs = Some(u32::try_from(seconds.max(1)).unwrap_or(u32::MAX));
        self
    }

    #[must_use]
    pub fn internal(mut self, error: impl Display) -> Self {
        self.pending.internal = Some(error.to_string());
        self
    }

    #[must_use]
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    pub fn finish(self) -> HttpResponse {
        let status =
            StatusCode::from_u16(self.pending.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut builder = HttpResponse::build(status);
        for header in self.headers {
            builder.append_header(header);
        }
        let mut response = builder.finish();
        response.extensions_mut().insert(self.pending);
        response
    }
}

/// Mark a response forwarded from the execution RPC so the layer leaves it unchanged.
pub fn passthrough_response(mut response: HttpResponse) -> HttpResponse {
    response.extensions_mut().insert(Exempt::Passthrough);
    response
}

/// Marks an operational probe response so a failing readiness probe keeps its probe body.
pub fn probe_response(mut response: HttpResponse) -> HttpResponse {
    response.extensions_mut().insert(Exempt::Probe);
    response
}

async fn route_not_found() -> HttpResponse {
    ProblemResponse::new(CommonCode::RouteNotFound).finish()
}

pub fn configure(configuration: &mut web::ServiceConfig) {
    configuration
        .app_data(JsonBodyConfig::default())
        .default_service(web::to(route_not_found));
}

#[must_use]
pub fn random_trace_id() -> TraceId {
    loop {
        let mut bytes = [0_u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        if let Some(trace_id) = TraceId::from_bytes(bytes) {
            return trace_id;
        }
    }
}

fn random_span_id() -> [u8; 8] {
    loop {
        let mut bytes = [0_u8; 8];
        rand::thread_rng().fill_bytes(&mut bytes);
        if bytes != [0; 8] {
            return bytes;
        }
    }
}

fn incoming_trace(headers: &HeaderMap) -> Option<(TraceId, u8)> {
    let value = headers.get(TRACEPARENT)?.to_str().ok()?;
    let mut parts = value.split('-');
    let (version, trace, span, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let span_valid = span.len() == 16
        && span.bytes().all(|byte| byte.is_ascii_hexdigit())
        && span != "0000000000000000";
    if version != "00" || parts.next().is_some() || !span_valid || flags.len() != 2 {
        return None;
    }
    Some((
        trace.parse().ok()?,
        u8::from_str_radix(flags, 16).unwrap_or(0),
    ))
}

#[derive(Clone, Copy)]
struct RequestTrace {
    trace_id: TraceId,
    span_id: [u8; 8],
    flags: u8,
}

impl RequestTrace {
    fn establish(request: &ServiceRequest) -> Self {
        if let Some(trace) = request.extensions().get::<Self>() {
            return *trace;
        }
        let span = tracing::Span::current();
        let context = span.context();
        let span_context = context.span().span_context().clone();
        if span_context.is_valid()
            && let Some(trace_id) = TraceId::from_bytes(span_context.trace_id().to_bytes())
        {
            return Self {
                trace_id,
                span_id: span_context.span_id().to_bytes(),
                flags: u8::from(span_context.is_sampled()),
            };
        }
        let (trace_id, flags) = incoming_trace(request.headers()).unwrap_or((random_trace_id(), 1));
        span.record("trace_id", tracing::field::display(trace_id));
        Self {
            trace_id,
            span_id: random_span_id(),
            flags,
        }
    }

    fn traceparent(&self) -> HeaderValue {
        let span_id: String = self
            .span_id
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        HeaderValue::from_str(&format!(
            "00-{}-{span_id}-{:02x}",
            self.trace_id, self.flags
        ))
        .unwrap_or_else(|_| {
            HeaderValue::from_static("00-00000000000000000000000000000001-0000000000000001-01")
        })
    }
}

/// Give every error the Problem form, and every response a `traceparent`.
///
/// An error that a handler or inner middleware returns stays an `Err`, so that outer middleware
/// still sees a failed request.
pub async fn problem_layer<B: MessageBody + 'static>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let trace = RequestTrace::establish(&request);
    request.extensions_mut().insert(trace);
    match next.call(request).await {
        Ok(response) => Ok(finish(response.map_into_boxed_body(), &trace)),
        Err(error) => {
            if error.as_error::<ProblemError>().is_some() {
                return Err(error);
            }
            let mut response = error.as_response_error().error_response();
            let pending = response.extensions_mut().remove::<PendingProblem>();
            let pending = complete(pending, response.status(), Some(error.to_string()));
            Err(ProblemError(render(response.headers(), pending, &trace, false)).into())
        }
    }
}

fn finish(
    mut response: ServiceResponse<BoxBody>,
    trace: &RequestTrace,
) -> ServiceResponse<BoxBody> {
    response
        .headers_mut()
        .insert(TRACEPARENT, trace.traceparent());
    // Copy the mark out before touching the response again. The extension
    // borrow must not stay live across a header write or a return.
    let exempt = response.response().extensions().get::<Exempt>().copied();
    if let Some(exempt) = exempt {
        if matches!(exempt, Exempt::Probe) && !response.headers().contains_key(CACHE_CONTROL) {
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        return response;
    }
    if !response.headers().contains_key(CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    let pending = response
        .response_mut()
        .extensions_mut()
        .remove::<PendingProblem>();
    let status = response.status();
    if pending.is_none() && !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    let cause = response.response().error().map(ToString::to_string);
    let pending = complete(pending, status, cause);
    let pending = enforce_documented(response.request(), pending);
    let is_head = response.request().method() == actix_web::http::Method::HEAD;
    let (request, old_response) = response.into_parts();
    ServiceResponse::new(
        request,
        render(old_response.headers(), pending, trace, is_head).response(),
    )
}

/// A debug build replaces a code the operation does not name. Release builds keep the answer.
///
/// Missing app data means a test app that does not serve the document. Those answers stay as written.
fn enforce_documented(request: &actix_web::HttpRequest, pending: PendingProblem) -> PendingProblem {
    if !cfg!(debug_assertions) {
        return pending;
    }
    let Some(declared) = request.app_data::<web::Data<crate::openapi::DeclaredCodes>>() else {
        return pending;
    };
    let Some(pattern) = request.match_pattern() else {
        return pending;
    };
    let method = request.method().as_str();
    let outcome = declared.enforce(method, pattern.as_str(), pending.status, pending.code);
    if outcome == crate::openapi::Enforcement::Keep {
        return pending;
    }
    let mut replacement = PendingProblem::new(CommonCode::Internal);
    replacement.internal = Some(format!(
        "{method} {pattern} returned {} {}, which the operation does not declare",
        pending.status, pending.code
    ));
    replacement
}

fn complete(
    pending: Option<PendingProblem>,
    status: StatusCode,
    cause: Option<String>,
) -> PendingProblem {
    let Some(mut pending) = pending else {
        let mut pending = synthesize(status);
        if pending.code == CommonCode::Internal.as_str() {
            pending.internal = Some(cause.unwrap_or_else(|| {
                format!("an error response ({status}) left the handler without a Problem")
            }));
        }
        return pending;
    };
    if pending.internal.is_none() {
        pending.internal = cause;
    }
    pending
}

fn synthesize(status: StatusCode) -> PendingProblem {
    let code = match status {
        StatusCode::METHOD_NOT_ALLOWED => CommonCode::MethodNotAllowed,
        StatusCode::PAYLOAD_TOO_LARGE => CommonCode::ContentTooLarge,
        StatusCode::UNSUPPORTED_MEDIA_TYPE => CommonCode::UnsupportedMediaType,
        _ => CommonCode::Internal,
    };
    PendingProblem::new(code)
}

/// Headers that describe the body this layer replaces. All others (`Allow`, CORS) are kept.
const REPLACED_HEADERS: &[HeaderName] = &[
    CONTENT_TYPE,
    CONTENT_LENGTH,
    TRANSFER_ENCODING,
    CONTENT_ENCODING,
    RETRY_AFTER,
];

const PROBLEM_MEMBER_NAMES: &[&str] = &[
    "type",
    "title",
    "status",
    "code",
    "detail",
    "traceId",
    "retryAfterSecs",
    "errors",
];

#[derive(Serialize)]
struct WithExtension<'a> {
    #[serde(flatten)]
    problem: &'a Problem<&'static str>,
    #[serde(flatten)]
    members: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug)]
struct RenderedProblem {
    status: StatusCode,
    code: &'static str,
    headers: HeaderMap,
    body: web::Bytes,
}

impl RenderedProblem {
    fn response(&self) -> HttpResponse {
        let mut response =
            HttpResponse::with_body(self.status, self.body.clone()).map_into_boxed_body();
        *response.headers_mut() = self.headers.clone();
        response.extensions_mut().insert(Exempt::Passthrough);
        response
    }
}

struct ProblemError(RenderedProblem);

impl std::fmt::Debug for ProblemError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProblemError")
            .field("status", &self.0.status.as_u16())
            .field("code", &self.0.code)
            .finish()
    }
}

impl Display for ProblemError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "a Problem answer with status {}", self.0.status)
    }
}

impl ResponseError for ProblemError {
    fn status_code(&self) -> StatusCode {
        self.0.status
    }

    fn error_response(&self) -> HttpResponse {
        self.0.response()
    }
}

fn render(
    old_headers: &HeaderMap,
    mut pending: PendingProblem,
    trace: &RequestTrace,
    is_head: bool,
) -> RenderedProblem {
    let status = StatusCode::from_u16(pending.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    // A 5xx cause can hold internal state: it goes to the log, and the caller gets the trace id.
    let detail = if status == StatusCode::SERVICE_UNAVAILABLE {
        // Load shedding is expected, and callers control its rate: it must not flood the error log.
        tracing::warn!(
            trace_id = %trace.trace_id,
            code = pending.code,
            internal = pending.internal.as_deref().unwrap_or(""),
            "request refused"
        );
        Some(SERVER_ERROR_DETAIL.to_owned())
    } else if status.is_server_error() {
        tracing::error!(
            trace_id = %trace.trace_id,
            code = pending.code,
            internal = pending.internal.as_deref().unwrap_or(""),
            "request failed"
        );
        Some(SERVER_ERROR_DETAIL.to_owned())
    } else {
        pending.detail
    };
    if status.is_client_error()
        && let Some(internal) = pending.internal.as_deref()
    {
        tracing::info!(trace_id = %trace.trace_id, code = pending.code, internal, "request refused");
    }
    let errors = if status.is_server_error() || status == StatusCode::UNAUTHORIZED {
        Vec::new()
    } else {
        std::mem::take(&mut pending.errors)
    };
    let problem = Problem {
        type_uri: pending.type_uri,
        title: pending.title.to_owned(),
        status: pending.status,
        code: pending.code,
        detail,
        trace_id: trace.trace_id,
        retry_after_secs: pending.retry_after_secs,
        errors,
    };
    if let Some(members) = pending.extension.as_mut() {
        for name in PROBLEM_MEMBER_NAMES {
            members.remove(*name);
        }
        members.retain(|_, value| !value.is_null());
    }
    let body = if is_head {
        Ok(Vec::new())
    } else if let Some(members) = pending.extension {
        serde_json::to_vec(&WithExtension {
            problem: &problem,
            members,
        })
    } else {
        serde_json::to_vec(&problem)
    }
    .unwrap_or_default();
    let mut headers = HeaderMap::new();
    for (name, value) in old_headers {
        if !REPLACED_HEADERS.contains(name) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(PROBLEM_JSON));
    if !old_headers.contains_key(CACHE_CONTROL) {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if let Some(seconds) = pending.retry_after_secs {
        headers.insert(RETRY_AFTER, HeaderValue::from(seconds));
    }
    headers.insert(TRACEPARENT, trace.traceparent());
    RenderedProblem {
        status,
        code: pending.code,
        headers,
        body: web::Bytes::from(body),
    }
}
