//! RFC 9457 Problem Details for the node HTTP API.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const PROBLEM_TYPE_BASE: &str = "https://docs.irys.xyz/api/errors/";
pub const PROBLEM_JSON: &str = "application/problem+json";

pub trait ProblemCode: Copy + Eq + fmt::Debug + Send + Sync + 'static {
    const ALL: &'static [Self];
    fn as_str(self) -> &'static str;
    fn status(self) -> u16;
    fn title(self) -> &'static str;
    fn is_common(self) -> bool;

    fn type_uri(self) -> String {
        format!(
            "{PROBLEM_TYPE_BASE}{}",
            self.as_str().to_ascii_lowercase().replace('_', "-")
        )
    }
}

pub trait ProblemExtension: Serialize + serde::de::DeserializeOwned {
    type Code: ProblemCode;
    const CODE: Self::Code;
    const MEMBERS: &'static [&'static str];
}

macro_rules! problem_codes {
    (
        $(#[$meta:meta])*
        $visibility:vis enum $name:ident {
            common: [$($common:ident),* $(,)?];
            $($(#[$variant_meta:meta])* $variant:ident => ($status:literal, $wire:literal, $title:literal),)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $visibility enum $name {
            RouteNotFound,
            MethodNotAllowed,
            ContentTooLarge,
            UnsupportedMediaType,
            MalformedBody,
            UnknownField,
            InvalidPathParameter,
            InvalidQueryParameter,
            Internal,
            $($common,)*
            $($(#[$variant_meta])* $variant,)*
        }

        impl ProblemCode for $name {
            const ALL: &'static [Self] = &[
                Self::RouteNotFound,
                Self::MethodNotAllowed,
                Self::ContentTooLarge,
                Self::UnsupportedMediaType,
                Self::MalformedBody,
                Self::UnknownField,
                Self::InvalidPathParameter,
                Self::InvalidQueryParameter,
                Self::Internal,
                $(Self::$common,)*
                $(Self::$variant,)*
            ];

            fn as_str(self) -> &'static str {
                problem_codes!(@delegate self, as_str, [$($common),*], [$($variant => $wire),*])
            }

            fn status(self) -> u16 {
                problem_codes!(@delegate self, status, [$($common),*], [$($variant => $status),*])
            }

            fn title(self) -> &'static str {
                problem_codes!(@delegate self, title, [$($common),*], [$($variant => $title),*])
            }

            fn is_common(self) -> bool {
                problem_codes!(@delegate self, is_common, [$($common),*], [$($variant => false),*])
            }
        }

        problem_codes!(@wire $name);
    };
    (
        $(#[$meta:meta])*
        $visibility:vis enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident => ($status:literal, $wire:literal, $title:literal),)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $visibility enum $name { $($(#[$variant_meta])* $variant,)* }

        impl ProblemCode for $name {
            const ALL: &'static [Self] = &[$(Self::$variant,)*];
            fn as_str(self) -> &'static str { match self { $(Self::$variant => $wire,)* } }
            fn status(self) -> u16 { match self { $(Self::$variant => $status,)* } }
            fn title(self) -> &'static str { match self { $(Self::$variant => $title,)* } }
            fn is_common(self) -> bool { true }
        }

        problem_codes!(@wire $name);
    };
    (@delegate $value:ident, $method:ident, [$($common:ident),*], [$($variant:ident => $own:expr),*]) => {{
        use CommonCode as Common;
        match $value {
            Self::RouteNotFound => Common::RouteNotFound.$method(),
            Self::MethodNotAllowed => Common::MethodNotAllowed.$method(),
            Self::ContentTooLarge => Common::ContentTooLarge.$method(),
            Self::UnsupportedMediaType => Common::UnsupportedMediaType.$method(),
            Self::MalformedBody => Common::MalformedBody.$method(),
            Self::UnknownField => Common::UnknownField.$method(),
            Self::InvalidPathParameter => Common::InvalidPathParameter.$method(),
            Self::InvalidQueryParameter => Common::InvalidQueryParameter.$method(),
            Self::Internal => Common::Internal.$method(),
            $(Self::$common => Common::$common.$method(),)*
            $(Self::$variant => $own,)*
        }
    }};
    (@wire $name:ident) => {
        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(ProblemCode::as_str(*self))
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let wire = <String as ::serde::Deserialize>::deserialize(deserializer)?;
                Self::ALL
                    .iter()
                    .copied()
                    .find(|code| code.as_str() == wire)
                    .ok_or_else(|| serde::de::Error::custom(format!("unknown error code `{wire}`")))
            }
        }

        #[cfg(feature = "openapi")]
        impl utoipa::PartialSchema for $name {
            fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
                use utoipa::openapi::schema::{ObjectBuilder, SchemaType, Type};
                ObjectBuilder::new()
                    .schema_type(SchemaType::new(Type::String))
                    .enum_values(Some(Self::ALL.iter().map(|code| code.as_str())))
                    .into()
            }
        }

        #[cfg(feature = "openapi")]
        impl utoipa::ToSchema for $name {}
    };
}

mod common;
mod input;
mod node;

pub use common::CommonCode;
pub use input::{Echo, InputError, InputLocation};
pub use node::{InsufficientBalance, NodeCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraceId([u8; 16]);

impl TraceId {
    #[must_use]
    pub fn from_bytes(bytes: [u8; 16]) -> Option<Self> {
        (bytes != [0; 16]).then_some(Self(bytes))
    }

    #[must_use]
    pub fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

impl fmt::Display for TraceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct TraceIdParseError;

impl fmt::Display for TraceIdParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a trace id is 32 lowercase hex characters, not all zero")
    }
}

impl std::error::Error for TraceIdParseError {}

impl FromStr for TraceId {
    type Err = TraceIdParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = data_encoding::HEXLOWER
            .decode(text.as_bytes())
            .map_err(|_| TraceIdParseError)?;
        let bytes: [u8; 16] = bytes.try_into().map_err(|_| TraceIdParseError)?;
        Self::from_bytes(bytes).ok_or(TraceIdParseError)
    }
}

impl Serialize for TraceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TraceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for TraceId {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ObjectBuilder, SchemaType, Type};
        ObjectBuilder::new()
            .schema_type(SchemaType::new(Type::String))
            .pattern(Some("^[0-9a-f]{32}$"))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for TraceId {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Problem<C> {
    #[serde(rename = "type")]
    pub type_uri: String,
    pub title: String,
    pub status: u16,
    pub code: C,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub trace_id: TraceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u32>,
    #[serde(
        default = "empty_errors",
        skip_serializing_if = "Vec::is_empty",
        bound(deserialize = "C: serde::Deserialize<'de>")
    )]
    pub errors: Vec<InputError<C>>,
}

fn empty_errors<C>() -> Vec<InputError<C>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn every_code_round_trips_and_has_a_canonical_wire_value() {
        for code in CommonCode::ALL {
            let wire = serde_json::to_value(code).unwrap();
            assert_eq!(wire, json!(code.as_str()));
            assert_eq!(serde_json::from_value::<CommonCode>(wire).unwrap(), *code);
        }
        for code in NodeCode::ALL {
            let wire = code.as_str();
            assert!(wire.split('_').all(|part| {
                !part.is_empty()
                    && part.chars().all(|character| {
                        character.is_ascii_uppercase() || character.is_ascii_digit()
                    })
            }));
        }
    }

    #[test]
    fn problem_uses_the_rfc9457_shape() {
        let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736".parse().unwrap();
        let problem = Problem {
            type_uri: CommonCode::NotFound.type_uri(),
            title: CommonCode::NotFound.title().to_owned(),
            status: 404,
            code: CommonCode::NotFound,
            detail: None,
            trace_id,
            retry_after_secs: None,
            errors: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(problem).unwrap(),
            json!({
                "type": "https://docs.irys.xyz/api/errors/not-found",
                "title": "Not found",
                "status": 404,
                "code": "NOT_FOUND",
                "traceId": "4bf92f3577b34da6a3ce929d0e0e4736",
            })
        );
    }

    #[test]
    fn unknown_codes_and_noncanonical_trace_ids_are_rejected() {
        assert!(serde_json::from_value::<NodeCode>(json!("NOT_A_CODE")).is_err());
        assert!(serde_json::from_value::<NodeCode>(json!("invalid_ledger")).is_err());
        assert!(TraceId::from_bytes([0; 16]).is_none());
        assert!(
            "00000000000000000000000000000000"
                .parse::<TraceId>()
                .is_err()
        );
        assert!(
            "4BF92F3577B34DA6A3CE929D0E0E4736"
                .parse::<TraceId>()
                .is_err()
        );
        assert!("4bf92f3577b34da6a3ce929d0e0e47".parse::<TraceId>().is_err());
    }

    #[test]
    fn type_uri_is_kebab_case_and_unknown_problem_members_are_accepted() {
        assert_eq!(
            NodeCode::InsufficientBalance.type_uri(),
            "https://docs.irys.xyz/api/errors/insufficient-balance"
        );
        let wire = json!({
            "type": CommonCode::NotFound.type_uri(),
            "title": CommonCode::NotFound.title(),
            "status": 404,
            "code": "NOT_FOUND",
            "traceId": "4bf92f3577b34da6a3ce929d0e0e4736",
            "addedLater": true,
        });
        assert!(serde_json::from_value::<Problem<CommonCode>>(wire).is_ok());
    }
}
