//! Generic versioning primitives for consensus data structures.
use alloy_primitives::keccak256;
use bytes::BufMut;
use reth_codecs::Compact;
use thiserror::Error;

/// Error type for versioning / decoding issues.
#[derive(Debug, Error)]
pub enum VersioningError {
    #[error("unsupported version {0}")]
    UnsupportedVersion(u8),
}

/// Marker for root objects that have a semantic version fixed by an enum discriminant.
pub trait VersionDiscriminant {
    /// Returns the u8 discriminant (stable across encoding formats and hashing preimage).
    fn version(&self) -> u8;
}

/// Implemented by inner versions (e.g., V1 struct) to declare their static version constant.
pub trait Versioned {
    const VERSION: u8;
}

/// Trait for types that produce a signing / hashing preimage.
/// DO NOT IMPLEMENT THIS FOR VERSIONED VARIANTS
/// IT MUST BE IMPLEMENTED ON THE VERSIONED CONTAINER
pub trait Signable {
    /// Writes the canonical preimage into the provided buffer.
    /// YOU MUST HAVE A VERY GOOD REASON TO CHANGE THIS FROM THE RLP ENCODING
    fn encode_for_signing(&self, out: &mut dyn BufMut);

    /// Returns the Keccak-256 hash of the signing preimage.
    fn signature_hash(&self) -> [u8; 32] {
        let mut buf = Vec::new();
        self.encode_for_signing(&mut buf);
        keccak256(&buf).0
    }
}

/// Helper to write the discriminant + delegate compact encoding for a versioned enum.
pub fn compact_with_discriminant<E, B>(disc: u8, inner: &E, buf: &mut B) -> usize
where
    E: Compact,
    B: BufMut + AsMut<[u8]>,
{
    buf.put_u8(disc);
    1 + inner.to_compact(buf)
}

/// Helper to decode a discriminant (first byte) and return the remainder.
pub fn split_discriminant(buf: &[u8]) -> (u8, &[u8]) {
    let (first, rest) = buf.split_first().expect("buffer must contain discriminant");
    (*first, rest)
}

/// Shared serialization helper for [`impl_integer_tagged!`].
///
/// - Human-readable (JSON): merges `tag: version` with the inner struct's JSON fields.
/// - Binary: serializes as the 2-tuple `(version, inner)` to avoid `SequenceMustHaveLength`.
pub(crate) fn serialize_integer_tagged<T, S>(
    tag: &str,
    version: u8,
    inner: &T,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    T: serde::Serialize,
    S: serde::Serializer,
{
    if serializer.is_human_readable() {
        use serde::ser::SerializeMap as _;

        // Convert inner to JSON first so we know the exact map length (+1 for tag).
        let inner_value = serde_json::to_value(inner).map_err(serde::ser::Error::custom)?;
        if let serde_json::Value::Object(inner_map) = inner_value {
            let mut map = serializer.serialize_map(Some(inner_map.len() + 1))?;
            map.serialize_entry(tag, &version)?;
            for (key, value) in inner_map {
                map.serialize_entry(&key, &value)?;
            }
            map.end()
        } else {
            Err(serde::ser::Error::custom("inner value must be a struct"))
        }
    } else {
        use serde::ser::SerializeTuple as _;

        let mut tuple = serializer.serialize_tuple(2)?;
        tuple.serialize_element(&version)?;
        tuple.serialize_element(inner)?;
        tuple.end()
    }
}

/// Implements integer-tagged `serde::Serialize` and `serde::Deserialize` for a versioned enum
/// without `#[serde(flatten)]` (avoiding `SequenceMustHaveLength` errors in binary formats).
///
/// - JSON: `{"<tag>": N, "field1": ..., "field2": ...}`
/// - Binary: `(N_u8, inner)`
macro_rules! impl_integer_tagged {
    ($enum_name:ident, tag = $tag:literal, { $($version:literal => $variant:ident($inner:ty)),+ $(,)? }) => {
        impl ::serde::Serialize for $enum_name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: ::serde::Serializer,
            {
                match self {
                    $(
                        Self::$variant(inner) => {
                            $crate::versioning::serialize_integer_tagged(
                                $tag,
                                $version,
                                inner,
                                serializer,
                            )
                        }
                    )+
                }
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $enum_name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: ::serde::Deserializer<'de>,
            {
                struct EnumVisitor;

                impl<'de> ::serde::de::Visitor<'de> for EnumVisitor {
                    type Value = $enum_name;

                    fn expecting(
                        &self,
                        formatter: &mut ::std::fmt::Formatter<'_>,
                    ) -> ::std::fmt::Result {
                        formatter.write_str(concat!(
                            "an internally tagged ",
                            stringify!($enum_name)
                        ))
                    }

                    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                    where
                        A: ::serde::de::MapAccess<'de>,
                    {
                        let mut version: Option<u8> = None;
                        let mut fields = ::serde_json::Map::new();

                        while let Some(key) = map.next_key::<String>()? {
                            if (key == $tag && version.is_some()) || fields.contains_key(&key) {
                                return Err(::serde::de::Error::custom(format!("duplicate field `{key}`")));
                            }
                            if key == $tag {
                                version = Some(map.next_value()?);
                            } else {
                                let value: ::serde_json::Value = map.next_value()?;
                                fields.insert(key, value);
                            }
                        }

                        match version {
                            $(
                                Some($version) => {
                                    let inner: $inner = ::serde_json::from_value(
                                        ::serde_json::Value::Object(fields),
                                    )
                                    .map_err(::serde::de::Error::custom)?;
                                    Ok($enum_name::$variant(inner))
                                }
                            )+
                            Some(v) => Err(::serde::de::Error::custom(format!(
                                "unknown {}: {}",
                                $tag, v
                            ))),
                            None => Err(::serde::de::Error::missing_field($tag)),
                        }
                    }

                    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
                    where
                        A: ::serde::de::SeqAccess<'de>,
                    {
                        let version: u8 = seq
                            .next_element()?
                            .ok_or_else(|| ::serde::de::Error::invalid_length(0, &self))?;

                        match version {
                            $(
                                $version => {
                                    let inner: $inner = seq
                                        .next_element()?
                                        .ok_or_else(|| {
                                            ::serde::de::Error::invalid_length(1, &self)
                                        })?;
                                    Ok($enum_name::$variant(inner))
                                }
                            )+
                            v => Err(::serde::de::Error::custom(format!(
                                "unknown version: {}",
                                v
                            ))),
                        }
                    }
                }

                if deserializer.is_human_readable() {
                    deserializer.deserialize_map(EnumVisitor)
                } else {
                    deserializer.deserialize_tuple(2, EnumVisitor)
                }
            }
        }
    };
}
pub(crate) use impl_integer_tagged;

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct InnerV1 {
        alpha: u32,
        label: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct InnerV2 {
        alpha: u32,
        extra: bool,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum SampleTagged {
        V1(InnerV1),
        V2(InnerV2),
    }

    impl_integer_tagged!(SampleTagged, tag = "version", {
        1 => V1(InnerV1),
        2 => V2(InnerV2),
    });

    #[test]
    fn json_roundtrip_and_field_order() {
        let v1 = SampleTagged::V1(InnerV1 {
            alpha: 7,
            label: "hi".to_owned(),
        });
        let json = serde_json::to_string(&v1).unwrap();
        assert_eq!(json, r#"{"version":1,"alpha":7,"label":"hi"}"#);
        let decoded: SampleTagged = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, v1);

        // Version tag can appear anywhere in the incoming JSON object.
        let reordered = r#"{"extra":true,"version":2,"alpha":9}"#;
        let decoded_v2: SampleTagged = serde_json::from_str(reordered).unwrap();
        assert_eq!(
            decoded_v2,
            SampleTagged::V2(InnerV2 {
                alpha: 9,
                extra: true,
            })
        );
    }

    #[test]
    fn json_rejects_missing_and_unknown_version() {
        let missing = serde_json::from_str::<SampleTagged>(r#"{"alpha":1,"label":"x"}"#)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("missing field `version`"), "{missing}");

        let unknown = serde_json::from_str::<SampleTagged>(r#"{"version":99,"alpha":1}"#)
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("unknown version: 99"), "{unknown}");
    }
}
