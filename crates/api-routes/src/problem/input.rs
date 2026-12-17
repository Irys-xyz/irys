//! One failed input on a Problem `errors` entry.

use std::fmt;

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ProblemCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum InputLocation {
    Body,
    Query,
    Path,
    Header,
}

const ID_CAP: usize = 68;
const KEY_CAP: usize = 64;
const NUMBER_DIGITS: usize = 20;

fn is_token_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
}

fn token(value: &str, cap: usize) -> Option<Echo> {
    (!value.is_empty() && value.len() <= cap && value.chars().all(is_token_character))
        .then(|| Echo(value.to_owned()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Echo(String);

impl Echo {
    #[must_use]
    pub fn raw_hex(bytes: &[u8; 32]) -> Option<Self> {
        let value = data_encoding::HEXLOWER.encode(bytes);
        token(&value, ID_CAP)
    }

    #[must_use]
    pub fn u64(value: u64) -> Option<Self> {
        number(&value.to_string())
    }

    #[must_use]
    pub fn i64(value: i64) -> Option<Self> {
        number(&value.to_string())
    }

    #[must_use]
    pub fn enum_token(value: &'static str) -> Option<Self> {
        token(value, KEY_CAP)
    }

    #[must_use]
    pub fn key_name(value: &str) -> Option<Self> {
        token(value, KEY_CAP)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn number(text: &str) -> Option<Echo> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    (!digits.is_empty()
        && digits.len() <= NUMBER_DIGITS
        && digits.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| Echo(text.to_owned()))
}

impl Serialize for Echo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

fn deserialize_received<'de, D>(deserializer: D) -> Result<Option<Echo>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_any(ReceivedVisitor)
}

struct ReceivedVisitor;

impl<'de> Visitor<'de> for ReceivedVisitor {
    type Value = Option<Echo>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a short received token")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(token(value, ID_CAP))
    }

    fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
        self.visit_str(&value)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        while sequence.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct InputError<C> {
    pub code: C,
    #[serde(rename = "in")]
    pub location: InputLocation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub detail: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_received"
    )]
    pub received: Option<Echo>,
}

impl InputError<&'static str> {
    #[must_use]
    pub fn new(code: impl ProblemCode, location: InputLocation, detail: &'static str) -> Self {
        Self {
            code: code.as_str(),
            location,
            name: None,
            detail: detail.to_owned(),
            received: None,
        }
    }

    #[must_use]
    pub fn with_parameter(mut self, name: &str) -> Self {
        self.name = Echo::key_name(name).map(|value| value.as_str().to_owned());
        self
    }

    #[must_use]
    pub fn with_pointer(mut self, segments: &[&str]) -> Self {
        self.name = pointer(segments);
        self
    }

    #[must_use]
    pub fn with_received(mut self, received: Echo) -> Self {
        self.received = Some(received);
        self
    }
}

fn pointer(segments: &[&str]) -> Option<String> {
    if segments.is_empty() {
        return None;
    }
    let mut pointer = String::new();
    for segment in segments {
        let safe = Echo::key_name(segment)?;
        pointer.push('/');
        pointer.push_str(safe.as_str());
    }
    Some(pointer)
}

#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for Echo {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ObjectBuilder, SchemaType, Type};
        ObjectBuilder::new()
            .schema_type(SchemaType::new(Type::String))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for Echo {}

impl fmt::Display for Echo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::problem::CommonCode;

    #[test]
    fn only_short_tokens_can_be_echoed() {
        assert_eq!(Echo::u64(u64::MAX).unwrap().as_str().len(), 20);
        assert!(Echo::key_name("user@example.com").is_none());
        assert!(Echo::key_name("Bearer secret").is_none());
        assert!(Echo::key_name(&"x".repeat(ID_CAP + 1)).is_none());
    }

    #[test]
    fn sensitive_received_values_do_not_survive_parsing() {
        let marker = "MARKER-7f3c9a1e-SECRET-INPUT-do-not-return-0123456789abcdefEXTRA-TOO-LONG";
        for received in [
            json!("user@example.com"),
            json!(marker),
            json!(42),
            json!(true),
            json!([marker]),
            json!({"secret": marker}),
        ] {
            let wire = json!({
                "code": "MALFORMED_BODY",
                "in": "BODY",
                "name": "/n",
                "detail": "A body member does not parse.",
                "received": received,
            });
            let error: InputError<CommonCode> = serde_json::from_value(wire).unwrap();
            assert!(error.received.is_none());
        }
    }

    #[test]
    fn echo_round_trips_and_unsafe_pointer_segments_are_dropped() {
        let error = InputError::new(
            CommonCode::MalformedBody,
            InputLocation::Body,
            "A body member does not parse.",
        )
        .with_pointer(&["n"])
        .with_received(Echo::u64(42).unwrap());
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["name"], "/n");
        assert_eq!(wire["received"], "42");

        let unsafe_name = InputError::new(
            CommonCode::MalformedBody,
            InputLocation::Body,
            "A body member does not parse.",
        )
        .with_pointer(&["n", "user@example.com"]);
        assert!(unsafe_name.name.is_none());
    }
}
