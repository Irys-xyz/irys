//! Commitment rows. The variant payload stays in its historical form.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Reader, read_selector, selector_byte, take_len, write_addr, write_hash, write_sig,
    write_u64, write_word,
};
use irys_types::{
    CommitmentTransaction, CommitmentTransactionMetadata, CommitmentTransactionV1,
    CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2, CommitmentV1WithMetadata,
    CommitmentV2WithMetadata, H256,
};

pub(crate) struct DecodedCommitment {
    pub(crate) tx: CommitmentTransaction,
    pub(crate) stored_id: Option<H256>,
}

pub(crate) fn encode_commitment(tx: &CommitmentTransaction) -> RowResult<Vec<u8>> {
    let (version, id_ignored, anchor, signer, chain_id, fee, value, signature, kind) = match tx {
        CommitmentTransaction::V1(wrapper) => (
            1_u8,
            wrapper.tx.id,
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
            wrapper.tx.id,
            wrapper.tx.anchor,
            wrapper.tx.signer,
            wrapper.tx.chain_id,
            wrapper.tx.fee,
            wrapper.tx.value,
            wrapper.tx.signature,
            Kind::V2(wrapper.tx.commitment_type),
        ),
    };
    let _ = id_ignored;
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_hash(&mut payload, &anchor);
    write_addr(&mut payload, &signer);
    write_kind(&mut payload, kind)?;
    write_u64(&mut payload, &mut flags, chain_id);
    write_u64(&mut payload, &mut flags, fee);
    write_word(&mut payload, &mut flags, &value);
    write_sig(&mut payload, &signature)?;

    let mut out = Vec::with_capacity(1 + 2 + payload.len());
    out.push(selector_byte(version));
    flags.append_to(&mut out, 2);
    out.extend(payload);
    Ok(out)
}

pub(crate) fn decode_commitment(bytes: &[u8]) -> RowResult<DecodedCommitment> {
    let (selector, rest) = read_selector(bytes)?;
    let mut reader = Reader::new(rest);
    let mut flags = reader.flags(2)?;
    let chain_len = take_len(&mut flags, 4, 8)?;
    let fee_len = take_len(&mut flags, 4, 8)?;
    let value_len = take_len(&mut flags, 6, 32)?;
    flags.expect_clear()?;

    let stored_id = if selector.layout.is_new() {
        None
    } else {
        Some(reader.hash()?)
    };
    let anchor = reader.hash()?;
    let signer = reader.addr()?;
    let canonical = selector.layout.is_new();
    let tx = match selector.version {
        1 => {
            let commitment_type = read_kind_v1(&mut reader)?;
            CommitmentTransaction::V1(CommitmentV1WithMetadata {
                tx: CommitmentTransactionV1 {
                    id: stored_id.unwrap_or_else(H256::zero),
                    anchor,
                    signer,
                    commitment_type,
                    chain_id: reader.u64_len(chain_len, canonical)?,
                    fee: reader.u64_len(fee_len, canonical)?,
                    value: reader.word(value_len, selector.layout)?,
                    signature: reader.sig(canonical)?,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
        2 => {
            let commitment_type = read_kind_v2(&mut reader)?;
            CommitmentTransaction::V2(CommitmentV2WithMetadata {
                tx: CommitmentTransactionV2 {
                    id: stored_id.unwrap_or_else(H256::zero),
                    anchor,
                    signer,
                    commitment_type,
                    chain_id: reader.u64_len(chain_len, canonical)?,
                    fee: reader.u64_len(fee_len, canonical)?,
                    value: reader.word(value_len, selector.layout)?,
                    signature: reader.sig(canonical)?,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
        _ => return err("bad selector"),
    };
    reader.finish()?;
    Ok(DecodedCommitment { tx, stored_id })
}

pub(crate) fn bind_commitment(
    decoded: DecodedCommitment,
    key: H256,
) -> RowResult<CommitmentTransaction> {
    if let Some(stored) = decoded.stored_id
        && stored != key
    {
        return err("id mismatch");
    }
    let mut tx = decoded.tx;
    tx.set_id(key);
    Ok(tx)
}

enum Kind {
    V1(CommitmentTypeV1),
    V2(CommitmentTypeV2),
}

fn write_kind(buf: &mut Vec<u8>, kind: Kind) -> RowResult<()> {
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
    Ok(())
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
