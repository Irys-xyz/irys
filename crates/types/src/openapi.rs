//! OpenAPI schemas for types that write their own JSON.
//!
//! Each schema describes the JSON that serde already writes. The tests compare the protocol
//! objects with real values.

use std::borrow::Cow;

use utoipa::openapi::RefOr;
use utoipa::openapi::schema::{
    AdditionalProperties, ArrayBuilder, KnownFormat, ObjectBuilder, OneOfBuilder, Schema,
    SchemaFormat, SchemaType, Type,
};
use utoipa::{PartialSchema, ToSchema};

use crate::partition_resize::PartitionGeometry;
use crate::serialization::{Base64, H256List, U256};
use crate::{
    BoundedFee, ChunkFormat, CombinedBlockHeader, ConsensusConfig, DataCommitment, DataRoot, H256,
    IrysAddress, IrysSignature, IrysTransactionResponse, TxChunkOffset,
};

const BASE58: &str = "^[1-9A-HJ-NP-Za-km-z]+$";
const DECIMAL: &str = "^[0-9]+$";
const EVM_HASH: &str = "^0x[0-9a-fA-F]{64}$";

/// A non-negative integer written as a decimal string.
pub struct DecimalString;

/// An RFC 3339 timestamp. Protocol timestamps stay decimal strings.
pub struct DateTimeString;

/// A data ledger id.
pub struct LedgerId;

/// Metadata format byte on a data transaction.
pub struct MetadataFormat;

macro_rules! schema_for {
    ($ty:ty, $name:literal, $schema:expr) => {
        impl PartialSchema for $ty {
            fn schema() -> RefOr<Schema> {
                $schema
            }
        }

        impl ToSchema for $ty {
            fn name() -> Cow<'static, str> {
                Cow::Borrowed($name)
            }
        }
    };
}

schema_for!(
    DecimalString,
    "DecimalString",
    decimal("A non-negative integer as a decimal string.")
);
schema_for!(
    DateTimeString,
    "DateTimeString",
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::String))
        .format(Some(SchemaFormat::KnownFormat(KnownFormat::DateTime)))
        .into()
);
schema_for!(
    LedgerId,
    "LedgerId",
    integer_enum(
        [0, 1, 10, 20],
        "Publish is 0, Submit is 1, one year is 10, thirty days is 20."
    )
);
schema_for!(
    MetadataFormat,
    "MetadataFormat",
    integer_enum([0, 1, 2, 3], "How the transaction metadata is encoded.")
);
schema_for!(H256, "H256", base58("32 bytes, base58."));
schema_for!(IrysAddress, "IrysAddress", base58("An address, base58."));
schema_for!(
    IrysSignature,
    "IrysSignature",
    base58("A signature, base58.")
);
schema_for!(DataRoot, "DataRoot", base58("A data root, base58."));
schema_for!(
    DataCommitment,
    "DataCommitment",
    base58("A data commitment, base58.")
);
schema_for!(
    U256,
    "U256",
    decimal("A non-negative integer as a decimal string.")
);
schema_for!(
    BoundedFee,
    "BoundedFee",
    decimal("A fee as a decimal string.")
);
schema_for!(
    Base64,
    "Base64",
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::String))
        .description(Some("Bytes as base64url."))
        .into()
);
schema_for!(H256List, "H256List", array(H256::schema()));
schema_for!(TxChunkOffset, "TxChunkOffset", integer(KnownFormat::Int32));
schema_for!(
    PartitionGeometry,
    "PartitionGeometry",
    object(
        vec![
            ("partitionChunks", decimal("Chunks in one partition.")),
            ("recallChunks", decimal("Chunks in one recall range.")),
            ("samplingOrigin", decimal("First sampled offset.")),
        ],
        vec![],
    )
);
schema_for!(
    IrysTransactionResponse,
    "IrysTransactionResponse",
    OneOfBuilder::new()
        .item(storage_transaction())
        .item(commitment_transaction())
        .into()
);
schema_for!(
    ChunkFormat,
    "ChunkFormat",
    OneOfBuilder::new()
        .item(unpacked_chunk())
        .item(packed_chunk())
        .into()
);
schema_for!(CombinedBlockHeader, "CombinedBlockHeader", block_header());
schema_for!(
    ConsensusConfig,
    "ConsensusConfig",
    ObjectBuilder::new()
        .description(Some("The canonical consensus configuration JSON."))
        .additional_properties(Some(AdditionalProperties::FreeForm(true)))
        .into()
);

fn patterned(pattern: &str, description: &str) -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::String))
        .pattern(Some(pattern))
        .description(Some(description))
        .into()
}

fn base58(description: &str) -> RefOr<Schema> {
    patterned(BASE58, description)
}

fn decimal(description: &str) -> RefOr<Schema> {
    patterned(DECIMAL, description)
}

fn integer(format: KnownFormat) -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::Integer))
        .format(Some(SchemaFormat::KnownFormat(format)))
        .into()
}

fn integer_enum<const N: usize>(values: [u32; N], description: &str) -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::Integer))
        .format(Some(SchemaFormat::KnownFormat(KnownFormat::Int32)))
        .enum_values(Some(values))
        .description(Some(description))
        .into()
}

/// A string with one legal value: the tag of a tagged union.
fn tag(value: &str) -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::String))
        .enum_values(Some([value]))
        .into()
}

fn array(items: RefOr<Schema>) -> RefOr<Schema> {
    ArrayBuilder::new().items(items).into()
}

/// The field is always present. Its value can be `null`.
fn nullable(schema: RefOr<Schema>) -> RefOr<Schema> {
    let RefOr::T(Schema::Object(mut object)) = schema else {
        unreachable!("only scalar schemas are made nullable");
    };
    if let SchemaType::Type(kind) = object.schema_type {
        object.schema_type = SchemaType::Array(vec![kind, Type::Null]);
    }
    RefOr::T(Schema::Object(object))
}

type Fields = Vec<(&'static str, RefOr<Schema>)>;

/// An object that always has the `required` fields and can omit the `optional` ones.
fn object(required: Fields, optional: Fields) -> RefOr<Schema> {
    let mut builder = ObjectBuilder::new();
    for (name, schema) in required {
        builder = builder.property(name, schema).required(name);
    }
    for (name, schema) in optional {
        builder = builder.property(name, schema);
    }
    builder.into()
}

fn storage_transaction() -> RefOr<Schema> {
    object(
        vec![
            ("type", tag("storage")),
            ("version", integer(KnownFormat::Int32)),
            ("id", H256::schema()),
            ("anchor", H256::schema()),
            ("signer", IrysAddress::schema()),
            ("dataRoot", DataRoot::schema()),
            ("dataSize", decimal("Data size in bytes.")),
            ("prefixSize", decimal("Prefix size in bytes.")),
            ("prefixHash", H256::schema()),
            ("termFee", BoundedFee::schema()),
            ("ledgerId", LedgerId::schema()),
            ("chainId", decimal("EVM chain id.")),
            ("signature", IrysSignature::schema()),
            ("metadataFormat", MetadataFormat::schema()),
            ("permFee", nullable(BoundedFee::schema())),
        ],
        vec![],
    )
}

fn commitment_transaction() -> RefOr<Schema> {
    object(
        vec![
            ("type", tag("commitment")),
            ("version", integer(KnownFormat::Int32)),
            ("id", H256::schema()),
            ("anchor", H256::schema()),
            ("signer", IrysAddress::schema()),
            ("commitmentType", commitment_type()),
            ("chainId", decimal("EVM chain id.")),
            ("fee", decimal("The commitment fee.")),
            ("value", U256::schema()),
            ("signature", IrysSignature::schema()),
        ],
        vec![],
    )
}

fn commitment_type() -> RefOr<Schema> {
    let pledge_count = || decimal("Pledges before this one.");
    OneOfBuilder::new()
        .item(object(vec![("type", tag("stake"))], vec![]))
        .item(object(
            vec![
                ("type", tag("pledge")),
                ("pledgeCountBeforeExecuting", pledge_count()),
            ],
            vec![],
        ))
        .item(object(
            vec![
                ("type", tag("unpledge")),
                ("pledgeCountBeforeExecuting", pledge_count()),
                ("partitionHash", H256::schema()),
            ],
            vec![],
        ))
        .item(object(vec![("type", tag("unstake"))], vec![]))
        .item(object(
            vec![
                ("type", tag("updateRewardAddress")),
                ("newRewardAddress", IrysAddress::schema()),
            ],
            vec![],
        ))
        .into()
}

fn unpacked_chunk() -> RefOr<Schema> {
    object(
        vec![
            ("type", tag("unpacked")),
            ("dataRoot", DataRoot::schema()),
            ("dataSize", decimal("Data size in bytes.")),
            ("dataPath", Base64::schema()),
            ("bytes", Base64::schema()),
            ("txOffset", TxChunkOffset::schema()),
        ],
        vec![],
    )
}

fn packed_chunk() -> RefOr<Schema> {
    object(
        vec![
            ("type", tag("packed")),
            ("dataRoot", DataRoot::schema()),
            // The packed form writes the size as a JSON number.
            ("dataSize", integer(KnownFormat::Int64)),
            ("dataPath", Base64::schema()),
            ("bytes", Base64::schema()),
            ("packingAddress", IrysAddress::schema()),
            ("partitionOffset", integer(KnownFormat::Int32)),
            ("txOffset", TxChunkOffset::schema()),
            ("partitionHash", H256::schema()),
            ("packingFormat", tag("sha256Matrix")),
            ("packingIterations", integer(KnownFormat::Int32)),
        ],
        vec![],
    )
}

fn block_header() -> RefOr<Schema> {
    object(
        vec![
            ("version", integer(KnownFormat::Int32)),
            ("blockHash", H256::schema()),
            ("signature", IrysSignature::schema()),
            ("height", decimal("Block height.")),
            ("diff", decimal("Block difficulty.")),
            ("cumulativeDiff", decimal("Cumulative difficulty.")),
            ("solutionHash", H256::schema()),
            (
                "lastDiffTimestamp",
                decimal("Last difficulty adjustment, unix milliseconds."),
            ),
            ("previousSolutionHash", H256::schema()),
            ("lastEpochHash", H256::schema()),
            ("chunkHash", H256::schema()),
            ("previousBlockHash", H256::schema()),
            (
                "previousCumulativeDiff",
                decimal("Previous cumulative difficulty."),
            ),
            ("poa", proof_of_access()),
            ("rewardAddress", IrysAddress::schema()),
            ("rewardAmount", decimal("Block reward.")),
            ("minerAddress", IrysAddress::schema()),
            ("timestamp", decimal("Block time, unix milliseconds.")),
            ("systemLedgers", array(system_ledger())),
            ("dataLedgers", array(data_ledger())),
            (
                "evmBlockHash",
                patterned(EVM_HASH, "Execution block hash, hex."),
            ),
            ("vdfLimiterInfo", vdf_limiter_info()),
            ("oracleIrysPrice", token_price("Oracle price.")),
            ("emaIrysPrice", token_price("EMA price.")),
            ("treasury", decimal("Treasury balance.")),
            ("execution", execution_header()),
        ],
        vec![],
    )
}

fn token_price(description: &str) -> RefOr<Schema> {
    object(vec![("amount", decimal(description))], vec![])
}

fn proof_of_access() -> RefOr<Schema> {
    object(
        vec![
            ("partitionChunkOffset", integer(KnownFormat::Int32)),
            ("partitionHash", H256::schema()),
            ("chunk", nullable(Base64::schema())),
            ("ledgerId", nullable(integer(KnownFormat::Int32))),
            ("txPath", nullable(Base64::schema())),
            ("dataPath", nullable(Base64::schema())),
        ],
        vec![],
    )
}

fn vdf_limiter_info() -> RefOr<Schema> {
    object(
        vec![
            ("output", H256::schema()),
            ("globalStepNumber", decimal("VDF step.")),
            ("seed", H256::schema()),
            ("nextSeed", H256::schema()),
            ("prevOutput", H256::schema()),
            ("lastStepCheckpoints", H256List::schema()),
            ("steps", H256List::schema()),
            (
                "vdfDifficulty",
                nullable(decimal("Current VDF difficulty.")),
            ),
            (
                "nextVdfDifficulty",
                nullable(decimal("Next VDF difficulty.")),
            ),
        ],
        vec![],
    )
}

fn system_ledger() -> RefOr<Schema> {
    object(
        vec![
            ("ledgerId", integer(KnownFormat::Int32)),
            ("txIds", H256List::schema()),
        ],
        vec![],
    )
}

fn data_ledger() -> RefOr<Schema> {
    object(
        vec![
            ("ledgerId", LedgerId::schema()),
            ("txRoot", H256::schema()),
            ("txIds", H256List::schema()),
            (
                "totalChunks",
                decimal("Chunks in the ledger after this block."),
            ),
        ],
        vec![
            ("expires", decimal("Epochs until the data expires.")),
            ("proofs", array(ingress_proof())),
            ("requiredProofCount", integer(KnownFormat::Int32)),
        ],
    )
}

fn ingress_proof() -> RefOr<Schema> {
    object(
        vec![
            ("version", integer(KnownFormat::Int32)),
            ("signature", IrysSignature::schema()),
            ("txId", H256::schema()),
            ("dataRoot", DataRoot::schema()),
            ("dataSize", integer(KnownFormat::Int64)),
            ("chunkStart", integer(KnownFormat::Int32)),
            ("chunkEnd", integer(KnownFormat::Int32)),
            ("ingressRoot", H256::schema()),
            ("chainId", integer(KnownFormat::Int64)),
            ("anchor", H256::schema()),
        ],
        vec![],
    )
}

fn execution_header() -> RefOr<Schema> {
    ObjectBuilder::new()
        .description(Some(
            "The execution block header, plus its transaction hashes.",
        ))
        .property(
            "transactions",
            array(patterned(EVM_HASH, "Execution transaction hash, hex.")),
        )
        .required("transactions")
        .additional_properties(Some(AdditionalProperties::FreeForm(true)))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CommitmentTransaction, CommitmentTypeV1, CommitmentTypeV2, DataTransactionHeader,
        ExecutionHeader, IngressProof, IngressProofsList, IrysBlockHeader, PackedChunk,
        UnpackedChunk, partition_packing::PartitionPacking,
    };
    use serde::Serialize;
    use serde_json::Value;

    /// Every way `value` differs from `schema`: a wrong type, value or pattern, a missing
    /// required field, or a field the schema does not name.
    fn differences(schema: &Value, value: &Value, at: &str) -> Vec<String> {
        if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
            let each: Vec<_> = variants
                .iter()
                .map(|variant| differences(variant, value, at))
                .collect();
            return match each.iter().filter(|found| found.is_empty()).count() {
                1 => Vec::new(),
                count => vec![format!("{at}: {count} variants match: {each:?}")],
            };
        }
        let actual = match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "integer",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        let allowed = match &schema["type"] {
            Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
            kind => vec![kind.as_str().expect("the schema names a type")],
        };
        if !allowed.contains(&actual) {
            return vec![format!("{at}: {actual} is not one of {allowed:?}")];
        }
        let mut found = Vec::new();
        if let Some(values) = schema.get("enum").and_then(Value::as_array)
            && !values.contains(value)
        {
            found.push(format!("{at}: {value} is not one of {values:?}"));
        }
        match value {
            Value::String(text) => {
                let matches = match schema.get("pattern").and_then(Value::as_str) {
                    None => true,
                    Some(DECIMAL) => {
                        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
                    }
                    Some(BASE58) => {
                        !text.is_empty()
                            && text.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() && !b"0OIl".contains(&byte)
                            })
                    }
                    Some(EVM_HASH) => text.parse::<alloy_primitives::B256>().is_ok(),
                    Some(other) => panic!("{at}: the test does not know the pattern {other}"),
                };
                if !matches {
                    found.push(format!("{at}: {text} does not match the pattern"));
                }
            }
            Value::Array(items) => {
                for item in items {
                    found.extend(differences(&schema["items"], item, &format!("{at}[]")));
                }
            }
            Value::Object(fields) => {
                for name in schema["required"].as_array().into_iter().flatten() {
                    let name = name.as_str().expect("a field name");
                    if !fields.contains_key(name) {
                        found.push(format!("{at}.{name}: required but absent"));
                    }
                }
                for (name, field) in fields {
                    match schema["properties"].get(name) {
                        Some(property) => {
                            found.extend(differences(property, field, &format!("{at}.{name}")));
                        }
                        None if schema.get("additionalProperties") == Some(&Value::Bool(true)) => {}
                        None => found.push(format!("{at}.{name}: not in the schema")),
                    }
                }
            }
            _ => {}
        }
        found
    }

    fn assert_described<T: PartialSchema + Serialize>(value: &T) {
        let schema = serde_json::to_value(T::schema()).expect("schema JSON");
        let value = serde_json::to_value(value).expect("value JSON");
        assert_eq!(differences(&schema, &value, "$"), Vec::<String>::new());
    }

    #[test]
    fn the_block_header_schema_describes_the_serialized_header() {
        let mut irys = IrysBlockHeader::new_mock_header();
        assert_described(&CombinedBlockHeader {
            irys: irys.clone(),
            execution: ExecutionHeader::default(),
        });

        irys.poa.chunk = Some(Base64(vec![1]));
        irys.poa.ledger_id = Some(1);
        irys.poa.tx_path = Some(Base64(vec![2]));
        irys.poa.data_path = Some(Base64(vec![3]));
        irys.vdf_limiter_info.vdf_difficulty = Some(1);
        irys.vdf_limiter_info.next_vdf_difficulty = Some(2);
        irys.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        let ledger = irys.data_ledgers.first_mut().expect("a data ledger");
        ledger.expires = Some(5);
        ledger.required_proof_count = Some(1);
        ledger.proofs = Some(IngressProofsList(vec![IngressProof::default()]));
        assert_described(&CombinedBlockHeader {
            irys,
            execution: ExecutionHeader {
                transactions: vec![Default::default()],
                ..Default::default()
            },
        });
    }

    #[test]
    fn the_transaction_schema_describes_each_serialized_transaction() {
        let config = ConsensusConfig::testing();
        let mut data = DataTransactionHeader::new(&config);
        assert_described(&IrysTransactionResponse::Storage(data.clone()));
        data.perm_fee = Some(BoundedFee::from(7_u64));
        assert_described(&IrysTransactionResponse::Storage(data));

        for commitment_type in [
            CommitmentTypeV2::Stake,
            CommitmentTypeV2::Pledge {
                pledge_count_before_executing: 1,
            },
            CommitmentTypeV2::Unpledge {
                pledge_count_before_executing: 1,
                partition_hash: H256::zero(),
            },
            CommitmentTypeV2::Unstake,
            CommitmentTypeV2::UpdateRewardAddress {
                new_reward_address: IrysAddress::default(),
            },
        ] {
            let mut tx = crate::CommitmentTransactionV2::new(&config);
            tx.commitment_type = commitment_type;
            assert_described(&IrysTransactionResponse::Commitment(
                CommitmentTransaction::V2(crate::CommitmentV2WithMetadata {
                    tx,
                    metadata: Default::default(),
                }),
            ));
        }
        let mut tx = crate::CommitmentTransactionV1::new(&config);
        tx.commitment_type = CommitmentTypeV1::Unpledge {
            pledge_count_before_executing: 1,
            partition_hash: H256::zero(),
        };
        assert_described(&IrysTransactionResponse::Commitment(
            CommitmentTransaction::V1(crate::CommitmentV1WithMetadata {
                tx,
                metadata: Default::default(),
            }),
        ));
    }

    #[test]
    fn the_chunk_schema_describes_each_serialized_chunk() {
        assert_described(&ChunkFormat::Unpacked(UnpackedChunk::default()));
        assert_described(&ChunkFormat::Packed(PackedChunk::for_test(
            PartitionPacking::Sha256Matrix { iterations: 1 },
        )));
    }

    #[test]
    fn the_geometry_schema_describes_the_serialized_geometry() {
        assert_described(&PartitionGeometry::legacy(&ConsensusConfig::testing()));
    }
}
