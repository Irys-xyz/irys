use crate::CommitmentTypeV2;
use crate::commitment_common::{
    COMMITMENT_TYPE_PLEDGE, COMMITMENT_TYPE_STAKE, COMMITMENT_TYPE_UNPLEDGE,
    COMMITMENT_TYPE_UNSTAKE, PARTITION_HASH_SIZE, define_commitment_transaction,
};
pub use crate::{
    Base64, CommitmentValidationError, ConsensusConfig, H256, IrysAddress, IrysSignature,
    IrysTransactionId, Node, PledgeDataProvider, Proof, Signature, U256, address_base58_stringify,
    compare_commitment_transactions, ingress::IngressProof, optional_string_u64, string_u64,
};
use alloy_rlp::{Decodable, Encodable, Error as RlpError};
use bytes::Buf as _;
use serde::{Deserialize, Serialize};

define_commitment_transaction!(CommitmentTransactionV1, CommitmentTypeV1, version = 1);

impl CommitmentTransactionV1 {
    /// Create a new CommitmentTransaction with default values from config
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new(config: &ConsensusConfig) -> Self {
        Self {
            id: H256::zero(),
            anchor: H256::zero(),
            signer: IrysAddress::default(),
            commitment_type: CommitmentTypeV1::default(),
            chain_id: config.chain_id,
            fee: 0,
            value: U256::zero(),
            signature: IrysSignature::new(Signature::test_signature()),
        }
    }
}

#[derive(
    PartialEq, Debug, Default, Eq, Clone, Copy, Hash, serde::Serialize, serde::Deserialize,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum CommitmentTypeV1 {
    #[default]
    Stake,
    Pledge {
        #[serde(rename = "pledgeCountBeforeExecuting", with = "string_u64")]
        pledge_count_before_executing: u64,
    },
    Unpledge {
        #[serde(rename = "pledgeCountBeforeExecuting", with = "string_u64")]
        pledge_count_before_executing: u64,
        #[serde(rename = "partitionHash")]
        partition_hash: H256,
    },
    Unstake,
}

/// WARNING: THE BELOW ENCODING/DECODING IS NON-CANONICAL (NOT TO THE RLP SPEC) WHICH IS WHY CommitmentTransaction/CommitmentTypeV2 WERE CREATED
/// THESE ARE HERE FOR BACKWARDS COMPATIBILITY
impl Encodable for CommitmentTypeV1 {
    fn encode(&self, out: &mut dyn bytes::BufMut) {
        // note: RLP headers should not be used for single byte values
        match self {
            Self::Stake => {
                out.put_u8(COMMITMENT_TYPE_STAKE);
            }
            Self::Pledge {
                pledge_count_before_executing,
            } => {
                out.put_u8(COMMITMENT_TYPE_PLEDGE);
                pledge_count_before_executing.encode(out);
            }
            Self::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            } => {
                out.put_u8(COMMITMENT_TYPE_UNPLEDGE);
                pledge_count_before_executing.encode(out);
                out.put_slice(&partition_hash.0);
            }
            Self::Unstake => {
                out.put_u8(COMMITMENT_TYPE_UNSTAKE);
            }
        };
    }

    fn length(&self) -> usize {
        match self {
            Self::Stake | Self::Unstake => 1,
            Self::Pledge {
                pledge_count_before_executing,
            } => 1 + pledge_count_before_executing.length(),
            Self::Unpledge {
                pledge_count_before_executing,
                ..
            } => 1 + pledge_count_before_executing.length() + PARTITION_HASH_SIZE,
        }
    }
}

impl Decodable for CommitmentTypeV1 {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        if buf.is_empty() {
            return Err(RlpError::InputTooShort);
        }

        let type_id = buf[0];
        buf.advance(1);

        match type_id {
            COMMITMENT_TYPE_STAKE => Ok(Self::Stake),
            COMMITMENT_TYPE_PLEDGE => {
                let count = u64::decode(buf)?;
                Ok(Self::Pledge {
                    pledge_count_before_executing: count,
                })
            }
            COMMITMENT_TYPE_UNPLEDGE => {
                let count = u64::decode(buf)?;
                if buf.len() < PARTITION_HASH_SIZE {
                    return Err(RlpError::InputTooShort);
                }
                let mut ph = [0_u8; 32];
                ph.copy_from_slice(&buf[..PARTITION_HASH_SIZE]);
                buf.advance(PARTITION_HASH_SIZE);
                Ok(Self::Unpledge {
                    pledge_count_before_executing: count,
                    partition_hash: ph.into(),
                })
            }
            COMMITMENT_TYPE_UNSTAKE => Ok(Self::Unstake),
            _ => Err(RlpError::Custom("unknown commitment type")),
        }
    }
}

// Compact encoding for V1 shares the exact wire layout of V2's variants 1..=4.
impl reth_codecs::Compact for CommitmentTypeV1 {
    fn to_compact<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) -> usize {
        CommitmentTypeV2::from(*self).to_compact(buf)
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        if let Some(&type_id) = buf.first()
            && !matches!(
                type_id,
                COMMITMENT_TYPE_STAKE
                    | COMMITMENT_TYPE_PLEDGE
                    | COMMITMENT_TYPE_UNPLEDGE
                    | COMMITMENT_TYPE_UNSTAKE
            )
        {
            panic!("CommitmentType::from_compact: unknown commitment type discriminant: {type_id}");
        }
        let (v2, rest) = CommitmentTypeV2::from_compact(buf, len);
        let v1 = match v2 {
            CommitmentTypeV2::Stake => Self::Stake,
            CommitmentTypeV2::Pledge {
                pledge_count_before_executing,
            } => Self::Pledge {
                pledge_count_before_executing,
            },
            CommitmentTypeV2::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            } => Self::Unpledge {
                pledge_count_before_executing,
                partition_hash,
            },
            CommitmentTypeV2::Unstake => Self::Unstake,
            CommitmentTypeV2::UpdateRewardAddress { .. } => {
                unreachable!("UpdateRewardAddress discriminant filtered above")
            }
        };
        (v1, rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use reth_codecs::Compact as _;
    use rstest::rstest;

    #[rstest]
    #[case::stake(CommitmentTypeV1::Stake)]
    #[case::pledge_zero(CommitmentTypeV1::Pledge { pledge_count_before_executing: 0 })]
    #[case::pledge_one(CommitmentTypeV1::Pledge { pledge_count_before_executing: 1 })]
    #[case::pledge_hundred(CommitmentTypeV1::Pledge { pledge_count_before_executing: 100 })]
    #[case::pledge_max(CommitmentTypeV1::Pledge { pledge_count_before_executing: u64::MAX })]
    #[case::unpledge(CommitmentTypeV1::Unpledge { pledge_count_before_executing: 42, partition_hash: [255_u8; 32].into() })]
    fn test_commitment_type_rlp_roundtrip(#[case] original: CommitmentTypeV1) {
        // Encode
        let mut buf = BytesMut::new();
        original.encode(&mut buf);

        // Decode
        let mut slice = buf.as_ref();
        let decoded = CommitmentTypeV1::decode(&mut slice).unwrap();

        assert_eq!(original, decoded);
        assert!(slice.is_empty(), "Buffer should be fully consumed");
    }

    #[rstest]
    #[case::stake(CommitmentTypeV1::Stake, 1, COMMITMENT_TYPE_STAKE)]
    #[case::pledge_zero(CommitmentTypeV1::Pledge { pledge_count_before_executing: 0 }, 9, COMMITMENT_TYPE_PLEDGE)]
    #[case::pledge_one(CommitmentTypeV1::Pledge { pledge_count_before_executing: 1 }, 9, COMMITMENT_TYPE_PLEDGE)]
    #[case::pledge_hundred(CommitmentTypeV1::Pledge { pledge_count_before_executing: 100 }, 9, COMMITMENT_TYPE_PLEDGE)]
    #[case::pledge_max(CommitmentTypeV1::Pledge { pledge_count_before_executing: u64::MAX }, 9, COMMITMENT_TYPE_PLEDGE)]
    #[case::unpledge(CommitmentTypeV1::Unpledge { pledge_count_before_executing: 42, partition_hash: [7_u8; 32].into() }, 1 + 8 + 32, COMMITMENT_TYPE_UNPLEDGE)]
    fn test_commitment_type_compact_roundtrip(
        #[case] original: CommitmentTypeV1,
        #[case] expected_len: usize,
        #[case] expected_discriminant: u8,
    ) {
        // Encode
        let mut buf = Vec::new();
        let encoded_len = original.to_compact(&mut buf);
        assert_eq!(encoded_len, expected_len);
        assert_eq!(buf.len(), expected_len);
        assert_eq!(buf[0], expected_discriminant);

        // Decode
        let (decoded, remaining) = CommitmentTypeV1::from_compact(&buf, buf.len());

        assert_eq!(original, decoded);
        assert!(remaining.is_empty(), "Buffer should be fully consumed");
    }

    #[rstest]
    #[case::empty_buffer(&[])]
    #[case::invalid_discriminant(&[99_u8])]
    #[case::pledge_buffer_too_short(&[COMMITMENT_TYPE_PLEDGE])]
    fn test_commitment_type_rlp_decode_errors(#[case] buf: &[u8]) {
        let mut slice = buf;
        assert!(CommitmentTypeV1::decode(&mut slice).is_err());
    }

    #[test]
    #[should_panic(expected = "buffer too short, expected at least 1 byte")]
    fn test_commitment_type_compact_decode_empty_buffer() {
        std::panic::set_hook(Box::new(|_| {})); // Suppress panic output
        let empty_buf = vec![];
        CommitmentTypeV1::from_compact(&empty_buf, 0);
    }

    #[test]
    #[should_panic(expected = "unknown commitment type discriminant: 99")]
    fn test_commitment_type_compact_decode_invalid_type() {
        std::panic::set_hook(Box::new(|_| {})); // Suppress panic output
        let invalid_buf = vec![99_u8];
        CommitmentTypeV1::from_compact(&invalid_buf, invalid_buf.len());
    }

    #[test]
    #[should_panic(expected = "buffer too short for Pledge variant")]
    fn test_commitment_type_compact_decode_pledge_buffer_too_short() {
        std::panic::set_hook(Box::new(|_| {})); // Suppress panic output
        let short_buf = vec![COMMITMENT_TYPE_PLEDGE, 1, 2, 3]; // Only 4 bytes, need 9
        CommitmentTypeV1::from_compact(&short_buf, short_buf.len());
    }

    #[rstest]
    #[case::stake(CommitmentTypeV1::Stake, 1)]
    #[case::pledge(CommitmentTypeV1::Pledge { pledge_count_before_executing: 100 }, 1 + 100_u64.length())]
    #[case::unpledge(CommitmentTypeV1::Unpledge { pledge_count_before_executing: 5, partition_hash: [9_u8; 32].into() }, 1 + 5_u64.length() + 32)]
    fn test_commitment_type_rlp_length(
        #[case] commitment_type: CommitmentTypeV1,
        #[case] expected_length: usize,
    ) {
        assert_eq!(commitment_type.length(), expected_length);
    }

    #[test]
    fn validate_value_pledge_u64_max_returns_err_without_panicking() {
        let config = ConsensusConfig::testing();
        let tx = CommitmentTransactionV1 {
            id: H256::zero(),
            signer: IrysAddress::from([1_u8; 20]),
            commitment_type: CommitmentTypeV1::Pledge {
                pledge_count_before_executing: u64::MAX,
            },
            anchor: H256::zero(),
            chain_id: config.chain_id,
            fee: config.mempool.commitment_fee,
            value: config.pledge_base_value.amount,
            signature: IrysSignature::default(),
        };
        assert!(matches!(
            tx.validate_value(&config),
            Err(CommitmentValidationError::InvalidPledgeValue {
                pledge_count: u64::MAX,
                ..
            })
        ));
    }
}
