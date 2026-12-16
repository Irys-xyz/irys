use serde::{Serialize, ser};
use serde_json::{Map, Number, Value};
use std::fmt::{self, Display};

/// "canonical" JSON serializer, thrown together by Claude
/// Notable features include camelCase key conversion and serializing numeric types >=u64 as strings (max safe int for JS is 2 ^ 53)
/// Yes all this code is just to do those two things... :c

// === Error Type ===
#[derive(Debug)]
pub struct Error(pub String);

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
impl ser::Error for Error {
    fn custom<T: Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

// === Case Conversion ===
fn to_camel_case(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut cap_next = false;
    for c in s.chars() {
        if c == '_' {
            cap_next = true;
        } else if cap_next {
            result.push(c.to_ascii_uppercase());
            // Keep cap_next true if this is a digit, so the next letter gets capitalized
            cap_next = c.is_ascii_digit();
        } else {
            result.push(c);
        }
    }
    result
}

// === Public API ===
pub fn to_canonical<T: Serialize>(value: &T) -> Result<Value, Error> {
    value.serialize(CanonicalSerializer)
}

/// Wrapper struct that implements Serialize with canonical JSON format
#[derive(Debug, Clone)]
pub struct Canonical<T>(pub T);

impl<T> From<T> for Canonical<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: Serialize> Serialize for Canonical<T> {
    fn serialize<S: ser::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value = to_canonical(&self.0).map_err(ser::Error::custom)?;
        value.serialize(serializer)
    }
}

// === Serializer Implementation ===
// this serializer serializes to serde-json Values, but changes some of the rules
// notably, u/i64 are always serialized as strings, instead of numbers
struct CanonicalSerializer;

impl ser::Serializer for CanonicalSerializer {
    type Ok = Value;
    type Error = Error;
    type SerializeSeq = SeqSer;
    type SerializeTuple = SeqSer;
    type SerializeTupleStruct = SeqSer;
    type SerializeTupleVariant = TupleVariantSer;
    type SerializeMap = MapSer;
    type SerializeStruct = MapSer;
    type SerializeStructVariant = StructVariantSer;

    fn serialize_bool(self, v: bool) -> Result<Value, Error> {
        Ok(Value::Bool(v))
    }
    fn serialize_i8(self, v: i8) -> Result<Value, Error> {
        Ok(Value::Number(v.into()))
    }
    fn serialize_i16(self, v: i16) -> Result<Value, Error> {
        Ok(Value::Number(v.into()))
    }
    fn serialize_i32(self, v: i32) -> Result<Value, Error> {
        Ok(Value::Number(v.into()))
    }
    fn serialize_i64(self, v: i64) -> Result<Value, Error> {
        Ok(Value::String(v.to_string()))
    }
    fn serialize_i128(self, v: i128) -> Result<Value, Error> {
        Ok(Value::String(v.to_string()))
    }
    fn serialize_u8(self, v: u8) -> Result<Value, Error> {
        Ok(Value::Number(v.into()))
    }
    fn serialize_u16(self, v: u16) -> Result<Value, Error> {
        Ok(Value::Number(v.into()))
    }
    fn serialize_u32(self, v: u32) -> Result<Value, Error> {
        Ok(Value::Number(v.into()))
    }
    fn serialize_u64(self, v: u64) -> Result<Value, Error> {
        Ok(Value::String(v.to_string()))
    }
    fn serialize_u128(self, v: u128) -> Result<Value, Error> {
        Ok(Value::String(v.to_string()))
    }
    fn serialize_f32(self, v: f32) -> Result<Value, Error> {
        Ok(Number::from_f64(v as f64)
            .map(Value::Number)
            .unwrap_or(Value::Null))
    }
    fn serialize_f64(self, v: f64) -> Result<Value, Error> {
        Ok(Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null))
    }
    fn serialize_char(self, v: char) -> Result<Value, Error> {
        Ok(Value::String(v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<Value, Error> {
        Ok(Value::String(v.to_owned()))
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Value, Error> {
        Ok(Value::Array(
            v.iter().map(|&b| Value::Number(b.into())).collect(),
        ))
    }
    fn serialize_none(self) -> Result<Value, Error> {
        Ok(Value::Null)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<Value, Error> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<Value, Error> {
        Ok(Value::Null)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<Value, Error> {
        Ok(Value::Null)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
    ) -> Result<Value, Error> {
        Ok(Value::String(to_camel_case(var)))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<Value, Error> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
        v: &T,
    ) -> Result<Value, Error> {
        let mut map = Map::new();
        map.insert(to_camel_case(var), v.serialize(Self)?);
        Ok(Value::Object(map))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<SeqSer, Error> {
        Ok(SeqSer(Vec::with_capacity(len.unwrap_or(0))))
    }
    fn serialize_tuple(self, len: usize) -> Result<SeqSer, Error> {
        self.serialize_seq(Some(len))
    }
    fn serialize_tuple_struct(self, _: &'static str, len: usize) -> Result<SeqSer, Error> {
        self.serialize_seq(Some(len))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
        len: usize,
    ) -> Result<TupleVariantSer, Error> {
        Ok(TupleVariantSer {
            name: to_camel_case(var),
            vec: Vec::with_capacity(len),
        })
    }
    fn serialize_map(self, len: Option<usize>) -> Result<MapSer, Error> {
        Ok(MapSer {
            map: Map::with_capacity(len.unwrap_or(0)),
            key: None,
        })
    }
    fn serialize_struct(self, _: &'static str, len: usize) -> Result<MapSer, Error> {
        self.serialize_map(Some(len))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
        len: usize,
    ) -> Result<StructVariantSer, Error> {
        Ok(StructVariantSer {
            name: to_camel_case(var),
            map: Map::with_capacity(len),
        })
    }
}

struct SeqSer(Vec<Value>);
impl ser::SerializeSeq for SeqSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        self.0.push(v.serialize(CanonicalSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, Error> {
        Ok(Value::Array(self.0))
    }
}
impl ser::SerializeTuple for SeqSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, v)
    }
    fn end(self) -> Result<Value, Error> {
        ser::SerializeSeq::end(self)
    }
}
impl ser::SerializeTupleStruct for SeqSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, v)
    }
    fn end(self) -> Result<Value, Error> {
        ser::SerializeSeq::end(self)
    }
}

struct TupleVariantSer {
    name: String,
    vec: Vec<Value>,
}
impl ser::SerializeTupleVariant for TupleVariantSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        self.vec.push(v.serialize(CanonicalSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, Error> {
        let mut map = Map::new();
        map.insert(self.name, Value::Array(self.vec));
        Ok(Value::Object(map))
    }
}

struct MapSer {
    map: Map<String, Value>,
    key: Option<String>,
}
impl ser::SerializeMap for MapSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), Error> {
        match k.serialize(CanonicalSerializer)? {
            Value::String(s) => {
                self.key = Some(to_camel_case(&s));
                Ok(())
            }
            _ => Err(Error("map key must be string".into())),
        }
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        let k = self.key.take().ok_or_else(|| Error("missing key".into()))?;
        self.map.insert(k, v.serialize(CanonicalSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, Error> {
        Ok(Value::Object(self.map))
    }
}
impl ser::SerializeStruct for MapSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        k: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.map
            .insert(to_camel_case(k), v.serialize(CanonicalSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, Error> {
        Ok(Value::Object(self.map))
    }
}

struct StructVariantSer {
    name: String,
    map: Map<String, Value>,
}
impl ser::SerializeStructVariant for StructVariantSer {
    type Ok = Value;
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        k: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.map
            .insert(to_camel_case(k), v.serialize(CanonicalSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Value, Error> {
        let mut outer = Map::new();
        outer.insert(self.name, Value::Object(self.map));
        Ok(Value::Object(outer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConsensusConfig;

    #[test]
    fn case_conversion_handles_digit_patterns() {
        assert_eq!(to_camel_case("sha_1s_difficulty"), "sha1SDifficulty");
    }

    #[test]
    fn consensus_config_uses_camel_case_keys() {
        let v = to_canonical(&ConsensusConfig::testing()).unwrap();

        assert!(v.get("chainId").is_some());
        assert!(v.get("chunkSize").is_some());
        assert!(v.get("blockMigrationDepth").is_some());
        assert!(v.get("numChunksInPartition").is_some());
        assert!(v.get("difficultyAdjustment").is_some());
        assert!(v["difficultyAdjustment"].get("blockTime").is_some());
        assert!(
            v["difficultyAdjustment"]
                .get("difficultyAdjustmentInterval")
                .is_some()
        );
        assert!(v.get("mempool").is_some());
        assert!(v["mempool"].get("maxDataTxsPerBlock").is_some());
        assert!(v["mempool"].get("txAnchorExpiryDepth").is_some());
        assert!(v["mempool"].get("commitmentAnchorExpiryDepth").is_some());
    }

    #[test]
    fn consensus_config_u64_fields_serialize_as_strings() {
        let v = to_canonical(&ConsensusConfig::testing()).unwrap();

        assert!(v["chainId"].is_string());
        assert!(v["chunkSize"].is_string());
        assert!(v["numChunksInPartition"].is_string());
    }

    #[test]
    fn u64_i64_serialize_as_strings() {
        assert_eq!(
            to_canonical(&9_007_199_254_740_993_u64).unwrap(),
            serde_json::json!("9007199254740993")
        );
        assert_eq!(
            to_canonical(&(-9_007_199_254_740_993_i64)).unwrap(),
            serde_json::json!("-9007199254740993")
        );
    }

    #[test]
    fn option_none_serializes_as_null() {
        let v = to_canonical(&ConsensusConfig::testing()).unwrap();
        assert_eq!(v["expectedGenesisHash"], serde_json::Value::Null);
    }

    #[test]
    fn hashmap_keys_use_camel_case() {
        let v = to_canonical(&ConsensusConfig::testing()).unwrap();
        // `alloc` is now nested under the `genesis_evm_state` enum (camelCased to
        // `genesisEvmState`); its map keys (addresses) must survive canonicalization.
        assert!(v["reth"]["genesisEvmState"]["alloc"].is_object());
    }

    #[derive(Debug, Clone, Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Status {
        Active,
        Suspended { reason: String, by_user_id: u64 },
    }

    #[derive(Debug, Clone, Serialize)]
    struct Account {
        account_id: u64,
        status: Status,
    }

    #[test]
    fn wrapper_and_enum_variants() {
        // Test Canonical wrapper with enum unit variant
        let active = Account {
            account_id: 12345678901234,
            status: Status::Active,
        };
        let wrapped = Canonical(active);
        let json_str = serde_json::to_string(&wrapped).unwrap();
        assert!(json_str.contains("accountId"));
        assert!(json_str.contains("\"12345678901234\""));
        assert!(json_str.contains("active"));

        // Test enum struct variant
        let suspended = Account {
            account_id: 999,
            status: Status::Suspended {
                reason: "spam".into(),
                by_user_id: 9007199254740993,
            },
        };
        let v = to_canonical(&suspended).unwrap();
        assert_eq!(v["accountId"], "999");
        assert_eq!(v["status"]["suspended"]["reason"], "spam");
        assert_eq!(v["status"]["suspended"]["byUserId"], "9007199254740993");
    }
}
