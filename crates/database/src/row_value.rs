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

/// Block header stored under its block hash.
#[derive(Clone, Default)]
pub struct CompactIrysBlockHeader {
    header: IrysBlockHeader,
    stored_hash: Option<H256>,
    /// Decode of a new row fills `block_hash` with a placeholder. The key is not in the row.
    id_pending: bool,
}

impl CompactIrysBlockHeader {
    /// The header's `block_hash` must be `key`.
    pub fn for_key(header: IrysBlockHeader, key: H256) -> Result<Self, DatabaseError> {
        if header.block_hash != key {
            return Err(log_decode(
                "IrysBlockHeaders",
                "block hash does not match the key",
            ));
        }
        Ok(Self {
            header,
            stored_hash: None,
            id_pending: false,
        })
    }

    /// Bind `key` as `block_hash`. A legacy row must already store that hash.
    pub fn into_value(self, key: H256) -> Result<IrysBlockHeader, DatabaseError> {
        bind_block(
            crate::compact_row::DecodedBlock {
                header: self.header,
                stored_hash: self.stored_hash,
            },
            key,
        )
        .map_err(|error| log_decode("IrysBlockHeaders", error))
    }
}

impl std::fmt::Debug for CompactIrysBlockHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.id_pending {
            return f
                .debug_struct("CompactIrysBlockHeader")
                .field("block_hash", &"unbound")
                .field("stored_hash", &self.stored_hash)
                .finish_non_exhaustive();
        }
        f.debug_struct("CompactIrysBlockHeader")
            .field("header", &self.header)
            .field("stored_hash", &self.stored_hash)
            .finish()
    }
}

impl Serialize for CompactIrysBlockHeader {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.id_pending {
            return Err(serde::ser::Error::custom("the row id is not bound"));
        }
        self.header.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CompactIrysBlockHeader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let header = IrysBlockHeader::deserialize(deserializer)?;
        let stored_hash = Some(header.block_hash);
        Ok(Self {
            header,
            stored_hash,
            id_pending: false,
        })
    }
}

impl Compress for CompactIrysBlockHeader {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let bytes = encode_block(&self.header).expect("block header encode");
        buf.put_slice(&bytes);
    }
}

impl Decompress for CompactIrysBlockHeader {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let decoded = decode_block(value).map_err(|error| log_decode("IrysBlockHeaders", error))?;
        Ok(Self {
            header: decoded.header,
            stored_hash: decoded.stored_hash,
            id_pending: decoded.stored_hash.is_none(),
        })
    }
}

/// Data transaction stored under its id.
#[derive(Clone, Default)]
pub struct CompactTxHeader {
    tx: DataTransactionHeader,
    stored_id: Option<H256>,
    /// Decode of a new row fills `id` with a placeholder. The key is not in the row.
    id_pending: bool,
}

impl CompactTxHeader {
    /// The transaction id must be `key`.
    pub fn for_key(tx: DataTransactionHeader, key: H256) -> Result<Self, DatabaseError> {
        if tx.id != key {
            return Err(log_decode(
                "IrysDataTxHeaders",
                "transaction id does not match the key",
            ));
        }
        Ok(Self {
            tx,
            stored_id: None,
            id_pending: false,
        })
    }

    /// Bind `key` as the transaction id. A legacy row must already store that id.
    pub fn into_value(self, key: H256) -> Result<DataTransactionHeader, DatabaseError> {
        bind_data_tx(
            crate::compact_row::DecodedDataTx {
                tx: self.tx,
                stored_id: self.stored_id,
            },
            key,
        )
        .map_err(|error| log_decode("IrysDataTxHeaders", error))
    }
}

impl std::fmt::Debug for CompactTxHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.id_pending {
            return f
                .debug_struct("CompactTxHeader")
                .field("id", &"unbound")
                .field("stored_id", &self.stored_id)
                .finish_non_exhaustive();
        }
        f.debug_struct("CompactTxHeader")
            .field("tx", &self.tx)
            .field("stored_id", &self.stored_id)
            .finish()
    }
}

impl Serialize for CompactTxHeader {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.id_pending {
            return Err(serde::ser::Error::custom("the row id is not bound"));
        }
        self.tx.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CompactTxHeader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tx = DataTransactionHeader::deserialize(deserializer)?;
        Ok(Self {
            stored_id: Some(tx.id),
            tx,
            id_pending: false,
        })
    }
}

impl Compress for CompactTxHeader {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let bytes = encode_data_tx(&self.tx).expect("data transaction encode");
        buf.put_slice(&bytes);
    }
}

impl Decompress for CompactTxHeader {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let decoded =
            decode_data_tx(value).map_err(|error| log_decode("IrysDataTxHeaders", error))?;
        Ok(Self {
            tx: decoded.tx,
            stored_id: decoded.stored_id,
            id_pending: decoded.stored_id.is_none(),
        })
    }
}

/// Commitment stored under its id.
#[derive(Clone, Default)]
pub struct CompactCommitment {
    tx: CommitmentTransaction,
    stored_id: Option<H256>,
    /// Decode of a new row fills `id` with a placeholder. The key is not in the row.
    id_pending: bool,
}

impl CompactCommitment {
    /// The commitment id must be `key`.
    pub fn for_key(tx: CommitmentTransaction, key: H256) -> Result<Self, DatabaseError> {
        if tx.id() != key {
            return Err(log_decode(
                "IrysCommitments",
                "commitment id does not match the key",
            ));
        }
        Ok(Self {
            tx,
            stored_id: None,
            id_pending: false,
        })
    }

    /// Bind `key` as the commitment id. A legacy row must already store that id.
    pub fn into_value(self, key: H256) -> Result<CommitmentTransaction, DatabaseError> {
        bind_commitment(
            crate::compact_row::DecodedCommitment {
                tx: self.tx,
                stored_id: self.stored_id,
            },
            key,
        )
        .map_err(|error| log_decode("IrysCommitments", error))
    }
}

impl std::fmt::Debug for CompactCommitment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.id_pending {
            return f
                .debug_struct("CompactCommitment")
                .field("id", &"unbound")
                .field("stored_id", &self.stored_id)
                .finish_non_exhaustive();
        }
        f.debug_struct("CompactCommitment")
            .field("tx", &self.tx)
            .field("stored_id", &self.stored_id)
            .finish()
    }
}

impl Serialize for CompactCommitment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.id_pending {
            return Err(serde::ser::Error::custom("the row id is not bound"));
        }
        self.tx.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CompactCommitment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tx = CommitmentTransaction::deserialize(deserializer)?;
        Ok(Self {
            stored_id: Some(tx.id()),
            tx,
            id_pending: false,
        })
    }
}

impl Compress for CompactCommitment {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let bytes = encode_commitment(&self.tx).expect("commitment encode");
        buf.put_slice(&bytes);
    }
}

impl Decompress for CompactCommitment {
    fn decompress(value: &[u8]) -> Result<Self, DatabaseError> {
        let decoded =
            decode_commitment(value).map_err(|error| log_decode("IrysCommitments", error))?;
        Ok(Self {
            tx: decoded.tx,
            stored_id: decoded.stored_id,
            id_pending: decoded.stored_id.is_none(),
        })
    }
}

#[cfg(feature = "arbitrary")]
mod arbitrary_impls {
    use super::{CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};
    use arbitrary::Arbitrary;

    impl<'a> Arbitrary<'a> for CompactIrysBlockHeader {
        fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            let header = irys_types::IrysBlockHeader::arbitrary(u)?;
            Ok(Self::for_key(header.clone(), header.block_hash).expect("matching key"))
        }
    }

    impl<'a> Arbitrary<'a> for CompactTxHeader {
        fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            let tx = irys_types::DataTransactionHeader::arbitrary(u)?;
            Ok(Self::for_key(tx.clone(), tx.id).expect("matching key"))
        }
    }

    impl<'a> Arbitrary<'a> for CompactCommitment {
        fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            let tx = irys_types::CommitmentTransaction::arbitrary(u)?;
            Ok(Self::for_key(tx.clone(), tx.id()).expect("matching key"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};
    use crate::compact_row::{encode_block, encode_commitment, encode_data_tx};
    use crate::legacy_row_fixtures::{commitment_v2, data_tx, hash32, ordinary_body};
    use irys_types::{BoundedFee, CommitmentTypeV2, H256, IrysBlockHeader, U256};
    use reth_db_api::table::Decompress as _;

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

    fn json_omits_placeholder(value: &impl serde::Serialize) {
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

    #[test]
    fn unbound_header_hides_placeholder_and_keeps_a_zero_key() {
        let header = IrysBlockHeader::V1(ordinary_body());
        let bytes = encode_block(&header).expect("encode");
        let unbound = CompactIrysBlockHeader::decompress(&bytes).expect("decode");
        refuses_placeholder(&format!("{unbound:?}"), "block_hash");
        json_omits_placeholder(&unbound);

        let bound = CompactIrysBlockHeader::decompress(&bytes)
            .expect("decode")
            .into_value(header.block_hash)
            .expect("bind");
        assert_eq!(bound.block_hash, header.block_hash);

        let zero_bound = CompactIrysBlockHeader::decompress(&bytes)
            .expect("decode")
            .into_value(H256::zero())
            .expect("zero key");
        assert_eq!(zero_bound.block_hash, H256::zero());

        let mut zero_header = header.clone();
        zero_header.block_hash = H256::zero();
        let wrapped =
            CompactIrysBlockHeader::for_key(zero_header.clone(), H256::zero()).expect("zero key");
        let debug = format!("{wrapped:?}");
        assert!(
            debug.contains(&format!("block_hash: {}", zero_text())),
            "a real zero key must stay visible: {debug}"
        );
        let json = serde_json::to_string(&wrapped).expect("serialize zero key");
        assert!(json.contains(&format!("\"{}\"", zero_text())));

        let supplied = serde_json::to_string(&header).expect("header json");
        let parsed: CompactIrysBlockHeader = serde_json::from_str(&supplied).expect("parse");
        assert!(parsed.clone().into_value(hash32(0x01)).is_err());
        assert_eq!(
            parsed
                .into_value(header.block_hash)
                .expect("supplied id")
                .block_hash,
            header.block_hash
        );
        let zero_json = serde_json::to_string(&zero_header).expect("zero header json");
        let parsed_zero: CompactIrysBlockHeader =
            serde_json::from_str(&zero_json).expect("parse zero");
        assert_eq!(
            parsed_zero
                .clone()
                .into_value(H256::zero())
                .expect("supplied zero")
                .block_hash,
            H256::zero()
        );
        assert!(parsed_zero.into_value(header.block_hash).is_err());
    }

    #[test]
    fn unbound_data_tx_hides_placeholder_and_keeps_a_zero_key() {
        let tx = data_tx(None, BoundedFee::from_u64(8));
        let bytes = encode_data_tx(&tx).expect("encode");
        let unbound = CompactTxHeader::decompress(&bytes).expect("decode");
        refuses_placeholder(&format!("{unbound:?}"), "id");
        json_omits_placeholder(&unbound);

        let bound = CompactTxHeader::decompress(&bytes)
            .expect("decode")
            .into_value(tx.id)
            .expect("bind");
        assert_eq!(bound.id, tx.id);

        let zero_bound = CompactTxHeader::decompress(&bytes)
            .expect("decode")
            .into_value(H256::zero())
            .expect("zero key");
        assert_eq!(zero_bound.id, H256::zero());

        let mut zero_tx = tx.clone();
        zero_tx.id = H256::zero();
        let wrapped = CompactTxHeader::for_key(zero_tx.clone(), H256::zero()).expect("zero key");
        let debug = format!("{wrapped:?}");
        assert!(
            debug.contains(&format!("id: {}", zero_text())),
            "a real zero key must stay visible: {debug}"
        );
        let json = serde_json::to_string(&wrapped).expect("serialize zero key");
        assert!(json.contains(&format!("\"{}\"", zero_text())));

        let supplied = serde_json::to_string(&tx).expect("tx json");
        let parsed: CompactTxHeader = serde_json::from_str(&supplied).expect("parse");
        assert!(parsed.clone().into_value(hash32(0x01)).is_err());
        assert_eq!(parsed.into_value(tx.id).expect("supplied id").id, tx.id);
        let zero_json = serde_json::to_string(&zero_tx).expect("zero tx json");
        let parsed_zero: CompactTxHeader = serde_json::from_str(&zero_json).expect("parse zero");
        assert_eq!(
            parsed_zero
                .clone()
                .into_value(H256::zero())
                .expect("supplied zero")
                .id,
            H256::zero()
        );
        assert!(parsed_zero.into_value(tx.id).is_err());
    }

    #[test]
    fn unbound_commitment_hides_placeholder_and_keeps_a_zero_key() {
        let tx = commitment_v2(CommitmentTypeV2::Stake, U256::from(10_u64));
        let bytes = encode_commitment(&tx).expect("encode");
        let unbound = CompactCommitment::decompress(&bytes).expect("decode");
        refuses_placeholder(&format!("{unbound:?}"), "id");
        json_omits_placeholder(&unbound);

        let bound = CompactCommitment::decompress(&bytes)
            .expect("decode")
            .into_value(tx.id())
            .expect("bind");
        assert_eq!(bound.id(), tx.id());

        let zero_bound = CompactCommitment::decompress(&bytes)
            .expect("decode")
            .into_value(H256::zero())
            .expect("zero key");
        assert_eq!(zero_bound.id(), H256::zero());

        let mut zero_tx = tx.clone();
        zero_tx.set_id(H256::zero());
        let wrapped = CompactCommitment::for_key(zero_tx.clone(), H256::zero()).expect("zero key");
        let debug = format!("{wrapped:?}");
        assert!(
            debug.contains(&format!("id: {}", zero_text())),
            "a real zero key must stay visible: {debug}"
        );
        let json = serde_json::to_string(&wrapped).expect("serialize zero key");
        assert!(json.contains(&format!("\"{}\"", zero_text())));

        let supplied = serde_json::to_string(&tx).expect("commitment json");
        let parsed: CompactCommitment = serde_json::from_str(&supplied).expect("parse");
        assert!(parsed.clone().into_value(hash32(0x01)).is_err());
        assert_eq!(
            parsed.into_value(tx.id()).expect("supplied id").id(),
            tx.id()
        );
        let zero_json = serde_json::to_string(&zero_tx).expect("zero commitment json");
        let parsed_zero: CompactCommitment = serde_json::from_str(&zero_json).expect("parse zero");
        assert_eq!(
            parsed_zero
                .clone()
                .into_value(H256::zero())
                .expect("supplied zero")
                .id(),
            H256::zero()
        );
        assert!(parsed_zero.into_value(tx.id()).is_err());
    }
}
