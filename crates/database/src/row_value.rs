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
#[derive(Debug, Clone, Default)]
pub struct CompactIrysBlockHeader {
    header: IrysBlockHeader,
    stored_hash: Option<H256>,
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

impl Serialize for CompactIrysBlockHeader {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.header.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CompactIrysBlockHeader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            header: IrysBlockHeader::deserialize(deserializer)?,
            stored_hash: None,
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
        })
    }
}

/// Data transaction stored under its id.
#[derive(Debug, Clone, Default)]
pub struct CompactTxHeader {
    tx: DataTransactionHeader,
    stored_id: Option<H256>,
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

impl Serialize for CompactTxHeader {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.tx.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CompactTxHeader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            tx: DataTransactionHeader::deserialize(deserializer)?,
            stored_id: None,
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
        })
    }
}

/// Commitment stored under its id.
#[derive(Debug, Clone, Default)]
pub struct CompactCommitment {
    tx: CommitmentTransaction,
    stored_id: Option<H256>,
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

impl Serialize for CompactCommitment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.tx.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CompactCommitment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            tx: CommitmentTransaction::deserialize(deserializer)?,
            stored_id: None,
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
