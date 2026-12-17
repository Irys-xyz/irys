//! Request extractors that identify the input that failed without echoing request text.

use std::borrow::Cow;
use std::fmt::{Display, Write as _};
use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;

use actix_web::body::BoxBody;
use actix_web::dev::Payload;
use actix_web::error::InternalError;
use actix_web::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use actix_web::{FromRequest, HttpRequest, HttpResponse, Responder};
use futures_util::StreamExt as _;
use irys_api_routes::problem::{CommonCode, Echo, InputError, InputLocation};
use serde::{Serialize, de::DeserializeOwned};
use serde_path_to_error::Segment;

use crate::conventions::ProblemResponse;

const PARSE_FAILURE: &str = "request input did not parse";
const BODY_UNKNOWN: &str = "The body has a field this route does not define.";
const BODY_MALFORMED: &str = "A body member does not parse.";
const QUERY_UNKNOWN: &str = "The query has a parameter this route does not define.";
const QUERY_INVALID: &str = "A query parameter does not parse.";
const PATH_INVALID: &str = "A path parameter does not parse.";

#[derive(Clone, Copy)]
pub struct JsonBodyConfig {
    limit: usize,
}

impl JsonBodyConfig {
    pub const DEFAULT_LIMIT: usize = 1024 * 1024;

    #[must_use]
    pub const fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    fn from_request(request: &HttpRequest) -> Self {
        request
            .app_data::<Self>()
            .copied()
            .or_else(|| {
                request
                    .app_data::<actix_web::web::Data<Self>>()
                    .map(|value| *value.get_ref())
            })
            .unwrap_or_default()
    }
}

impl Default for JsonBodyConfig {
    fn default() -> Self {
        Self {
            limit: Self::DEFAULT_LIMIT,
        }
    }
}

#[derive(Clone)]
pub struct Json<T>(pub T);

impl<T> Json<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> From<T> for Json<T> {
    fn from(inner: T) -> Self {
        Self(inner)
    }
}

impl<T> Deref for Json<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Serialize> Responder for Json<T> {
    type Body = BoxBody;

    fn respond_to(self, _: &HttpRequest) -> HttpResponse<Self::Body> {
        HttpResponse::Ok().json(self.0)
    }
}

impl<T: DeserializeOwned + 'static> FromRequest for Json<T> {
    type Error = actix_web::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self, Self::Error>>>>;

    fn from_request(request: &HttpRequest, payload: &mut Payload) -> Self::Future {
        let config = JsonBodyConfig::from_request(request);
        let content_type_valid = request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .is_some_and(|value| {
                value.eq_ignore_ascii_case("application/json")
                    || value
                        .to_ascii_lowercase()
                        .strip_prefix("application/")
                        .is_some_and(|subtype| subtype.ends_with("+json"))
            });
        if !content_type_valid {
            return Box::pin(std::future::ready(Err(reject_without_entry(
                CommonCode::UnsupportedMediaType,
                "request Content-Type is not JSON",
            ))));
        }
        if request
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .is_some_and(|length| length > config.limit)
        {
            return Box::pin(std::future::ready(Err(reject_without_entry(
                CommonCode::ContentTooLarge,
                "request body exceeds its limit",
            ))));
        }
        let mut payload = payload.take();
        Box::pin(async move {
            let mut bytes = actix_web::web::BytesMut::new();
            while let Some(chunk) = payload.next().await {
                let chunk = chunk.map_err(|error| {
                    reject_without_entry(CommonCode::MalformedBody, error.to_string())
                })?;
                let Some(next_length) = bytes.len().checked_add(chunk.len()) else {
                    return Err(reject_without_entry(
                        CommonCode::ContentTooLarge,
                        "request body length overflowed",
                    ));
                };
                if next_length > config.limit {
                    return Err(reject_without_entry(
                        CommonCode::ContentTooLarge,
                        "request body exceeds its limit",
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }

            let mut deserializer = serde_json::Deserializer::from_slice(&bytes);
            let parsed = serde_path_to_error::deserialize(&mut deserializer)
                .map_err(|error| reject_body(&error))?;
            deserializer.end().map_err(|error| {
                reject_without_entry(CommonCode::MalformedBody, error.to_string())
            })?;
            Ok(Self(parsed))
        })
    }
}

#[derive(Clone)]
pub struct Query<T>(pub T);

impl<T> Query<T> {
    pub fn into_inner(self) -> T {
        self.0
    }

    pub fn from_query(query: &str) -> Result<Self, actix_web::Error>
    where
        T: DeserializeOwned,
    {
        decode_query(query)
    }
}

impl<T> From<T> for Query<T> {
    fn from(inner: T) -> Self {
        Self(inner)
    }
}

impl<T> Deref for Query<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: DeserializeOwned> FromRequest for Query<T> {
    type Error = actix_web::Error;
    type Future = std::future::Ready<Result<Self, Self::Error>>;

    fn from_request(request: &HttpRequest, _payload: &mut Payload) -> Self::Future {
        std::future::ready(decode_query(request.query_string()))
    }
}

fn decode_query<T: DeserializeOwned>(query: &str) -> Result<Query<T>, actix_web::Error> {
    let parser = form_urlencoded::parse(query.as_bytes());
    let deserializer = serde_urlencoded::Deserializer::new(parser);
    serde_path_to_error::deserialize(deserializer)
        .map(Query)
        .map_err(|error| reject_query(&error))
}

#[derive(Clone)]
pub struct Path<T>(pub T);

impl<T> Path<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> From<T> for Path<T> {
    fn from(inner: T) -> Self {
        Self(inner)
    }
}

impl<T> Deref for Path<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: DeserializeOwned> FromRequest for Path<T> {
    type Error = actix_web::Error;
    type Future = std::future::Ready<Result<Self, Self::Error>>;

    fn from_request(request: &HttpRequest, _payload: &mut Payload) -> Self::Future {
        let deserializer = actix_router::PathDeserializer::new(request.match_info());
        let result = serde_path_to_error::deserialize(deserializer)
            .map(Self)
            .map_err(|error| reject_path(request, &error));
        std::future::ready(result)
    }
}

fn reject(code: CommonCode, entry: InputError<&'static str>) -> actix_web::Error {
    let response = ProblemResponse::new(code)
        .errors(vec![entry])
        .internal(PARSE_FAILURE)
        .finish();
    InternalError::from_response(PARSE_FAILURE, response).into()
}

fn reject_without_entry(code: CommonCode, internal: impl Display) -> actix_web::Error {
    let response = ProblemResponse::new(code).internal(internal).finish();
    InternalError::from_response(PARSE_FAILURE, response).into()
}

fn reject_body(error: &serde_path_to_error::Error<serde_json::Error>) -> actix_web::Error {
    let message = error.inner().to_string();
    let classification = classify(&message);
    let (code, detail) = if classification.unknown {
        (CommonCode::UnknownField, BODY_UNKNOWN)
    } else {
        (CommonCode::MalformedBody, BODY_MALFORMED)
    };
    let mut entry = InputError::new(code, InputLocation::Body, detail);
    if let Some(segments) = pointer_segments(error.path(), classification.key) {
        let references: Vec<&str> = segments.iter().map(Cow::as_ref).collect();
        entry = entry.with_pointer(&references);
    }
    reject(code, entry)
}

fn reject_query<E: Display>(error: &serde_path_to_error::Error<E>) -> actix_web::Error {
    let message = error.inner().to_string();
    let classification = classify(&message);
    let (code, detail) = if classification.unknown {
        (CommonCode::UnknownField, QUERY_UNKNOWN)
    } else {
        (CommonCode::InvalidQueryParameter, QUERY_INVALID)
    };
    let mut entry = InputError::new(code, InputLocation::Query, detail);
    if let ParameterName::Named(name) = parameter_name(error.path(), classification.key) {
        entry = entry.with_parameter(name);
    }
    reject(code, entry)
}

fn reject_path<E: Display>(
    request: &HttpRequest,
    error: &serde_path_to_error::Error<E>,
) -> actix_web::Error {
    let message = error.inner().to_string();
    let classification = classify(&message);
    let mut entry = InputError::new(
        CommonCode::InvalidPathParameter,
        InputLocation::Path,
        PATH_INVALID,
    );
    if let Some(name) = path_parameter_name(request, error.path(), classification.key) {
        entry = entry.with_parameter(name);
    }
    reject(CommonCode::InvalidPathParameter, entry)
}

fn path_parameter_name<'a>(
    request: &'a HttpRequest,
    path: &'a serde_path_to_error::Path,
    unknown: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(Segment::Seq { index }) = path.iter().next() {
        return request
            .match_info()
            .iter()
            .map(|(name, _value)| name)
            .nth(*index);
    }
    match parameter_name(path, unknown) {
        ParameterName::Named(name) => Some(name),
        ParameterName::Empty => single_path_parameter(request),
        ParameterName::Omitted => None,
    }
}

struct Classified<'a> {
    unknown: bool,
    key: Option<&'a str>,
}

fn classify(message: &str) -> Classified<'_> {
    let unknown = message.starts_with("unknown field");
    Classified {
        unknown,
        key: unknown.then(|| unknown_field_key(message)).flatten(),
    }
}

fn unknown_field_key(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("unknown field `")?;
    let (key, remainder) = rest.split_once('`')?;
    (remainder.is_empty()
        || remainder.starts_with(", expected")
        || remainder.starts_with(", there are no fields"))
    .then_some(key)
}

enum ParameterName<'a> {
    Named(&'a str),
    Empty,
    Omitted,
}

fn parameter_name<'a>(
    path: &'a serde_path_to_error::Path,
    unknown: Option<&'a str>,
) -> ParameterName<'a> {
    let mut name = None;
    let mut saw_segment = false;
    for segment in path.iter() {
        saw_segment = true;
        match segment {
            Segment::Map { key } | Segment::Enum { variant: key } => {
                if Echo::key_name(key).is_none() {
                    return ParameterName::Omitted;
                }
                name = Some(key.as_str());
            }
            Segment::Seq { .. } => {}
            Segment::Unknown => return ParameterName::Omitted,
        }
    }
    if let Some(key) = unknown {
        saw_segment = true;
        if Echo::key_name(key).is_none() {
            return ParameterName::Omitted;
        }
        name = Some(key);
    }
    if let Some(name) = name {
        ParameterName::Named(name)
    } else if saw_segment {
        ParameterName::Omitted
    } else {
        ParameterName::Empty
    }
}

fn pointer_segments<'a>(
    path: &'a serde_path_to_error::Path,
    unknown: Option<&'a str>,
) -> Option<Vec<Cow<'a, str>>> {
    let mut segments = Vec::new();
    for segment in path.iter() {
        match segment {
            Segment::Map { key } | Segment::Enum { variant: key } => {
                Echo::key_name(key)?;
                segments.push(Cow::Borrowed(key.as_str()));
            }
            Segment::Seq { index } => {
                let mut rendered = String::new();
                write!(rendered, "{index}").ok()?;
                Echo::key_name(&rendered)?;
                segments.push(Cow::Owned(rendered));
            }
            Segment::Unknown => return None,
        }
    }
    if let Some(key) = unknown
        && segments
            .last()
            .is_none_or(|segment| segment.as_ref() != key)
    {
        Echo::key_name(key)?;
        segments.push(Cow::Borrowed(key));
    }
    (!segments.is_empty()).then_some(segments)
}

fn single_path_parameter(request: &HttpRequest) -> Option<&str> {
    let mut names = request.match_info().iter().map(|(name, _value)| name);
    let name = names.next()?;
    names.next().is_none().then_some(name)
}
