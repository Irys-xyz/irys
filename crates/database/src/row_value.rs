//! Opaque values for the three keyed header tables.
//!
//! `Decompress` does not see the key. `into_value` binds the key. A new row
//! does not store the id. A legacy row stores it and rejects a mismatch.

use crate::compact_row::{
    bind_block, bind_commitment, bind_data_tx, decode_block, decode_commitment, decode_data_tx,
    encode_block, encode_commitment, encode_data_tx,
};
use irys_types::{CommitmentTransaction, DataTransactionHeader, H256, IrysBlockHeader};
use reth_db::DatabaseError;
use reth_db_api::table::{Compress, Decompress};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

fn log_decode(table: &str, error: impl std::fmt::Display) -> DatabaseError {
    tracing::error!(table, %error, "malformed table row");
    DatabaseError::Decode
}

macro_rules! define_keyed_row_codec {
    (
        $name:ident, $table:literal, $value_field:ident, $stored_field:ident,
        $inner:ty, $decode:ident, $bind:ident, $into_value_doc:literal,
        decoded: $decoded:ident
    ) => {
        impl $name {
            #[doc = $into_value_doc]
            pub fn into_value(self, key: H256) -> Result<$inner, DatabaseError> {
                $bind(
                    crate::compact_row::$decoded {
                        $value_field: self.$value_field,
                        $stored_field: self.$stored_field,
                    },
                    key,
                )
                .map_err(|error| log_decode($table, error))
            }
        }

        impl Decompress for $name {
            fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
                let decoded = $decode(value).map_err(|error| log_decode($table, error))?;
                Ok(Self {
                    $value_field: decoded.$value_field,
                    $stored_field: decoded.$stored_field,
                    id_pending: decoded.$stored_field.is_none(),
                })
            }
        }
    };
    (
        $name:ident, $table:literal, $value_field:ident, $stored_field:ident,
        $inner:ty, $decode:ident, $bind:ident, $into_value_doc:literal,
    ) => {
        impl $name {
            #[doc = $into_value_doc]
            pub fn into_value(self, key: H256) -> Result<$inner, DatabaseError> {
                if let Some(stored) = self.$stored_field
                    && stored != key
                {
                    return Err(log_decode($table, "id mismatch"));
                }
                Ok($bind(self.$value_field, key))
            }
        }

        impl Decompress for $name {
            fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
                let $value_field = $decode(value).map_err(|error| log_decode($table, error))?;
                Ok(Self {
                    $value_field,
                    $stored_field: None,
                    id_pending: true,
                })
            }
        }
    };
}

macro_rules! define_keyed_row {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            table: $table:literal,
            mismatch: $mismatch:literal,
            id_field: $id_field:literal,
            value_field: $value_field:ident,
            stored_field: $stored_field:ident,
            inner: $inner:ty,
            $(decoded: $decoded:ident,)?
            id: |$id_val:ident| $get_id:expr,
            encode: $encode:ident,
            decode: $decode:ident,
            bind: $bind:ident,
            for_key_doc: $for_key_doc:literal,
            into_value_doc: $into_value_doc:literal,
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Default)]
        pub struct $name {
            $value_field: $inner,
            $stored_field: Option<H256>,
            /// Decode of a new row fills the id field with a placeholder. The key is not in the row.
            id_pending: bool,
        }

        impl $name {
            #[doc = $for_key_doc]
            pub fn for_key($value_field: $inner, key: H256) -> Result<Self, DatabaseError> {
                let $id_val = &$value_field;
                if $get_id != key {
                    return Err(log_decode($table, $mismatch));
                }
                Ok(Self {
                    $value_field,
                    $stored_field: None,
                    id_pending: false,
                })
            }
        }

        define_keyed_row_codec!(
            $name, $table, $value_field, $stored_field,
            $inner, $decode, $bind, $into_value_doc,
            $(decoded: $decoded)?
        );

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                if self.id_pending {
                    return f
                        .debug_struct(stringify!($name))
                        .field($id_field, &"unbound")
                        .field(stringify!($stored_field), &self.$stored_field)
                        .finish_non_exhaustive();
                }
                f.debug_struct(stringify!($name))
                    .field(stringify!($value_field), &self.$value_field)
                    .field(stringify!($stored_field), &self.$stored_field)
                    .finish()
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if self.id_pending {
                    return Err(serde::ser::Error::custom("the row id is not bound"));
                }
                self.$value_field.serialize(serializer)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let $value_field = <$inner>::deserialize(deserializer)?;
                let $id_val = &$value_field;
                let $stored_field = Some($get_id);
                Ok(Self {
                    $value_field,
                    $stored_field,
                    id_pending: false,
                })
            }
        }

        impl Compress for $name {
            type Compressed = Vec<u8>;

            fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
                let bytes = $encode(&self.$value_field);
                buf.put_slice(&bytes);
            }
        }

        #[cfg(feature = "arbitrary")]
        impl<'a> arbitrary::Arbitrary<'a> for $name {
            fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
                let value = <$inner as arbitrary::Arbitrary>::arbitrary(u)?;
                let $id_val = &value;
                let key = $get_id;
                Ok(Self::for_key(value, key).expect("matching key"))
            }
        }
    };
}

define_keyed_row! {
    /// Block header stored under its block hash.
    pub struct CompactIrysBlockHeader {
        table: "IrysBlockHeaders",
        mismatch: "block hash does not match the key",
        id_field: "block_hash",
        value_field: header,
        stored_field: stored_hash,
        inner: IrysBlockHeader,
        decoded: DecodedBlock,
        id: |v| v.block_hash,
        encode: encode_block,
        decode: decode_block,
        bind: bind_block,
        for_key_doc: "The header's `block_hash` must be `key`.",
        into_value_doc: "Bind `key` as `block_hash`. A legacy row must already store that hash.",
    }
}

define_keyed_row! {
    /// Data transaction stored under its id.
    pub struct CompactTxHeader {
        table: "IrysDataTxHeaders",
        mismatch: "transaction id does not match the key",
        id_field: "id",
        value_field: tx,
        stored_field: stored_id,
        inner: DataTransactionHeader,
        id: |v| v.id,
        encode: encode_data_tx,
        decode: decode_data_tx,
        bind: bind_data_tx,
        for_key_doc: "The transaction id must be `key`.",
        into_value_doc: "Bind `key` as the transaction id.",
    }
}

define_keyed_row! {
    /// Commitment stored under its id.
    pub struct CompactCommitment {
        table: "IrysCommitments",
        mismatch: "commitment id does not match the key",
        id_field: "id",
        value_field: tx,
        stored_field: stored_id,
        inner: CommitmentTransaction,
        decoded: DecodedCommitment,
        id: |v| v.id(),
        encode: encode_commitment,
        decode: decode_commitment,
        bind: bind_commitment,
        for_key_doc: "The commitment id must be `key`.",
        into_value_doc: "Bind `key` as the commitment id. A legacy row must already store that id.",
    }
}

#[cfg(test)]
mod tests {
    use super::{CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};
    use crate::compact_row::{encode_block, encode_commitment, encode_data_tx};
    use crate::legacy_row_fixtures::{commitment_v2, data_tx, hash32, ordinary_body};
    use irys_types::{BoundedFee, CommitmentTypeV2, H256, IrysBlockHeader, U256};
    use reth_db::DatabaseError;
    use reth_db_api::table::Decompress;
    use serde::{Deserialize, Serialize};

    fn zero_text() -> String {
        format!("{:?}", H256::zero())
    }

    fn refuses_placeholder(text: &str, field: &str) {
        let placeholder = format!("{field}: {}", zero_text());
        assert!(
            !text.contains(&placeholder),
            "{field} debug shows the placeholder id: {text}"
        );
    }

    fn json_omits_placeholder(value: &impl Serialize) {
        match serde_json::to_string(value) {
            Ok(json) => {
                let quoted = format!("\"{}\"", zero_text());
                assert!(!json.contains(&quoted), "serialized placeholder id: {json}");
            }
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains("not bound"),
                    "serialize failed for another reason: {message}"
                );
            }
        }
    }

    fn assert_unbound_hides_placeholder_and_keeps_zero_key<W, V>(
        value: V,
        field: &str,
        encode: impl Fn(&V) -> Vec<u8>,
        get_id: impl Fn(&V) -> H256,
        set_id: impl Fn(&mut V, H256),
        for_key: impl Fn(V, H256) -> Result<W, DatabaseError>,
        into_value: impl Fn(W, H256) -> Result<V, DatabaseError>,
    ) where
        W: Clone + std::fmt::Debug + Serialize + for<'de> Deserialize<'de> + Decompress,
        V: Clone + Serialize,
    {
        let key = get_id(&value);
        let bytes = encode(&value);
        let unbound = W::decompress(&bytes).expect("decode");
        refuses_placeholder(&format!("{unbound:?}"), field);
        json_omits_placeholder(&unbound);

        let bound = into_value(W::decompress(&bytes).expect("decode"), key).expect("bind");
        assert_eq!(get_id(&bound), key);

        let zero_bound =
            into_value(W::decompress(&bytes).expect("decode"), H256::zero()).expect("zero key");
        assert_eq!(get_id(&zero_bound), H256::zero());

        let mut zero_value = value.clone();
        set_id(&mut zero_value, H256::zero());
        let wrapped = for_key(zero_value.clone(), H256::zero()).expect("zero key");
        let debug = format!("{wrapped:?}");
        assert!(
            debug.contains(&format!("{field}: {}", zero_text())),
            "a real zero key must stay visible: {debug}"
        );
        let json = serde_json::to_string(&wrapped).expect("serialize zero key");
        assert!(json.contains(&format!("\"{}\"", zero_text())));

        let supplied = serde_json::to_string(&value).expect("value json");
        let parsed: W = serde_json::from_str(&supplied).expect("parse");
        assert!(into_value(parsed.clone(), hash32(0x01)).is_err());
        assert_eq!(get_id(&into_value(parsed, key).expect("supplied id")), key);

        let zero_json = serde_json::to_string(&zero_value).expect("zero value json");
        let parsed_zero: W = serde_json::from_str(&zero_json).expect("parse zero");
        assert_eq!(
            get_id(&into_value(parsed_zero.clone(), H256::zero()).expect("supplied zero")),
            H256::zero()
        );
        assert!(into_value(parsed_zero, key).is_err());
    }

    #[test]
    fn unbound_keyed_rows_hide_placeholder_and_keep_a_zero_key() {
        assert_unbound_hides_placeholder_and_keeps_zero_key(
            IrysBlockHeader::V1(ordinary_body()),
            "block_hash",
            encode_block,
            |v| v.block_hash,
            |v, id| v.block_hash = id,
            CompactIrysBlockHeader::for_key,
            CompactIrysBlockHeader::into_value,
        );
        assert_unbound_hides_placeholder_and_keeps_zero_key(
            data_tx(None, BoundedFee::from_u64(8)),
            "id",
            encode_data_tx,
            |v| v.id,
            |v, id| v.id = id,
            CompactTxHeader::for_key,
            CompactTxHeader::into_value,
        );
        assert_unbound_hides_placeholder_and_keeps_zero_key(
            commitment_v2(CommitmentTypeV2::Stake, U256::from(10_u64)),
            "id",
            encode_commitment,
            irys_types::CommitmentTransaction::id,
            irys_types::CommitmentTransaction::set_id,
            CompactCommitment::for_key,
            CompactCommitment::into_value,
        );
    }
}
