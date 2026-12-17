//! Codes shared by every HTTP service.

use super::ProblemCode;

problem_codes! {
    pub enum CommonCode {
        MalformedBody => (400, "MALFORMED_BODY", "Malformed request body"),
        InvalidPathParameter => (400, "INVALID_PATH_PARAMETER", "Invalid path parameter"),
        InvalidQueryParameter => (400, "INVALID_QUERY_PARAMETER", "Invalid query parameter"),
        UnknownField => (400, "UNKNOWN_FIELD", "Unknown request field"),
        InvalidHeader => (400, "INVALID_HEADER", "Invalid request header"),
        HeaderRequired => (400, "HEADER_REQUIRED", "Item header required"),
        Unauthenticated => (401, "UNAUTHENTICATED", "Authentication required"),
        Forbidden => (403, "FORBIDDEN", "Forbidden"),
        RouteNotFound => (404, "ROUTE_NOT_FOUND", "Route not found"),
        NotFound => (404, "NOT_FOUND", "Not found"),
        MethodNotAllowed => (405, "METHOD_NOT_ALLOWED", "Method not allowed"),
        ContentTooLarge => (413, "CONTENT_TOO_LARGE", "Content too large"),
        UnsupportedMediaType => (415, "UNSUPPORTED_MEDIA_TYPE", "Unsupported media type"),
        RateLimited => (429, "RATE_LIMITED", "Rate limited"),
        Internal => (500, "INTERNAL", "Internal error"),
        NotImplemented => (501, "NOT_IMPLEMENTED", "Not implemented"),
        UpstreamFailed => (502, "UPSTREAM_FAILED", "Upstream failed"),
        Unavailable => (503, "UNAVAILABLE", "Service unavailable"),
        UpstreamTimeout => (504, "UPSTREAM_TIMEOUT", "Upstream timed out"),
    }
}

impl CommonCode {
    pub const LAYER: &'static [Self] = &[
        Self::RouteNotFound,
        Self::MethodNotAllowed,
        Self::ContentTooLarge,
        Self::UnsupportedMediaType,
        Self::MalformedBody,
        Self::UnknownField,
        Self::InvalidPathParameter,
        Self::InvalidQueryParameter,
        Self::Internal,
    ];
}
