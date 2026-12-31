//! Commitment rows. The variant payload stays in its historical form.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Layout, Reader, pack_with_selector, read_selector, take_len, write_addr, write_hash,
    write_sig, write_u64, write_word,
};
use irys_types::{
    CommitmentTransaction, CommitmentTransactionMetadata, CommitmentTransactionV1,
    CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2, CommitmentV1WithMetadata,
    CommitmentV2WithMetadata, H256,
};

pub(crate) fn encode_commitment(tx: &CommitmentTransaction) -> Vec<u8> {
    let (version, anchor, signer, chain_id, fee, value, signature, kind) = match tx {
        CommitmentTransaction::V1(wrapper) => (
            1_u8,
            wrapper.tx.anchor,
            wrapper.tx.signer,
            wrapper.tx.chain_id,
            wrapper.tx.fee,
            wrapper.tx.value,
            wrapper.tx.signature,
            Kind::V1(wrapper.tx.commitment_type),
        ),
        CommitmentTransaction::V2(wrapper) => (
            2,
            wrapper.tx.anchor,
            wrapper.tx.signer,
            wrapper.tx.chain_id,
            wrapper.tx.fee,
            wrapper.tx.value,
            wrapper.tx.signature,
            Kind::V2(wrapper.tx.commitment_type),
        ),
    };
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_hash(&mut payload, &anchor);
    write_addr(&mut payload, &signer);
    write_kind(&mut payload, kind);
    write_u64(&mut payload, &mut flags, chain_id);
    write_u64(&mut payload, &mut flags, fee);
    write_word(&mut payload, &mut flags, &value);
    write_sig(&mut payload, &signature);

    pack_with_selector(version, flags, 2, payload)
}

pub(super) fn decode_commitment_with_layout(
    bytes: &[u8],
    expected_layout: Layout,
) -> RowResult<(CommitmentTransaction, Option<H256>)> {
    let (selector, rest) = read_selector(bytes)?;
    if selector.layout != expected_layout {
        return err("bad selector");
    }
    let mut reader = Reader::new(rest);
    let mut flags = reader.flags(2)?;
    let chain_len = take_len(&mut flags, 4, 8)?;
    let fee_len = take_len(&mut flags, 4, 8)?;
    let value_len = take_len(&mut flags, 6, 32)?;
    flags.expect_clear()?;

    let is_new = expected_layout.is_new();
    let stored_id = (!is_new).then(|| reader.hash()).transpose()?;
    let anchor = reader.hash()?;
    let signer = reader.addr()?;
    let kind = match selector.version {
        1 => Kind::V1(read_kind_v1(&mut reader)?),
        2 => Kind::V2(read_kind_v2(&mut reader)?),
        _ => return err("bad selector"),
    };
    let id = stored_id.unwrap_or_else(H256::zero);
    let chain_id = reader.u64_len(chain_len, is_new)?;
    let fee = reader.u64_len(fee_len, is_new)?;
    let value = reader.word(value_len, expected_layout)?;
    let signature = reader.sig()?;
    reader.finish()?;

    let tx = match kind {
        Kind::V1(commitment_type) => CommitmentTransaction::V1(CommitmentV1WithMetadata {
            tx: CommitmentTransactionV1 {
                id,
                anchor,
                signer,
                commitment_type,
                chain_id,
                fee,
                value,
                signature,
            },
            metadata: CommitmentTransactionMetadata::new(),
        }),
        Kind::V2(commitment_type) => CommitmentTransaction::V2(CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                id,
                anchor,
                signer,
                commitment_type,
                chain_id,
                fee,
                value,
                signature,
            },
            metadata: CommitmentTransactionMetadata::new(),
        }),
    };
    Ok((tx, stored_id))
}

pub(crate) fn decode_commitment(bytes: &[u8]) -> RowResult<CommitmentTransaction> {
    decode_commitment_with_layout(bytes, Layout::New).map(|(tx, _)| tx)
}

pub(crate) fn bind_commitment(mut tx: CommitmentTransaction, key: H256) -> CommitmentTransaction {
    tx.set_id(key);
    tx
}

enum Kind {
    V1(CommitmentTypeV1),
    V2(CommitmentTypeV2),
}

fn write_kind(buf: &mut Vec<u8>, kind: Kind) {
    match kind {
        Kind::V1(CommitmentTypeV1::Stake) | Kind::V2(CommitmentTypeV2::Stake) => buf.push(1),
        Kind::V1(CommitmentTypeV1::Pledge {
            pledge_count_before_executing,
        })
        | Kind::V2(CommitmentTypeV2::Pledge {
            pledge_count_before_executing,
        }) => {
            buf.push(2);
            buf.extend_from_slice(&pledge_count_before_executing.to_le_bytes());
        }
        Kind::V1(CommitmentTypeV1::Unpledge {
            pledge_count_before_executing,
            partition_hash,
        })
        | Kind::V2(CommitmentTypeV2::Unpledge {
            pledge_count_before_executing,
            partition_hash,
        }) => {
            buf.push(3);
            buf.extend_from_slice(&pledge_count_before_executing.to_le_bytes());
            write_hash(buf, &partition_hash);
        }
        Kind::V1(CommitmentTypeV1::Unstake) | Kind::V2(CommitmentTypeV2::Unstake) => buf.push(4),
        Kind::V2(CommitmentTypeV2::UpdateRewardAddress { new_reward_address }) => {
            buf.push(5);
            write_addr(buf, &new_reward_address);
        }
    }
}

fn read_kind_v1(reader: &mut Reader<'_>) -> RowResult<CommitmentTypeV1> {
    Ok(match reader.u8()? {
        1 => CommitmentTypeV1::Stake,
        2 => CommitmentTypeV1::Pledge {
            pledge_count_before_executing: read_u64_le(reader)?,
        },
        3 => CommitmentTypeV1::Unpledge {
            pledge_count_before_executing: read_u64_le(reader)?,
            partition_hash: reader.hash()?,
        },
        4 => CommitmentTypeV1::Unstake,
        _ => return err("commitment type"),
    })
}

fn read_kind_v2(reader: &mut Reader<'_>) -> RowResult<CommitmentTypeV2> {
    Ok(match reader.u8()? {
        1 => CommitmentTypeV2::Stake,
        2 => CommitmentTypeV2::Pledge {
            pledge_count_before_executing: read_u64_le(reader)?,
        },
        3 => CommitmentTypeV2::Unpledge {
            pledge_count_before_executing: read_u64_le(reader)?,
            partition_hash: reader.hash()?,
        },
        4 => CommitmentTypeV2::Unstake,
        5 => CommitmentTypeV2::UpdateRewardAddress {
            new_reward_address: reader.addr()?,
        },
        _ => return err("commitment type"),
    })
}

fn read_u64_le(reader: &mut Reader<'_>) -> RowResult<u64> {
    Ok(u64::from_le_bytes(reader.array()?))
}
