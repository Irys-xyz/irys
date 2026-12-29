//! Migration-only decoder for V4 (legacy Compact) rows.
//!
//! Used exclusively by the `V4 -> V5` migration path (and `V1 -> V2` metadata
//! backfill) to validate and rewrite untagged V1 headers and V1/V2 commitments
//! into the storage-tagged layout. Runtime `Decompress` never calls this module.

use super::commitment::{read_kind_v1, read_kind_v2};
use super::error::{RowResult, err, fail};
use super::io::{Reader, take_len};
use irys_types::{
    CommitmentTransaction, CommitmentTransactionMetadata, CommitmentTransactionV1,
    CommitmentTransactionV2, CommitmentV1WithMetadata, CommitmentV2WithMetadata,
    DataTransactionLedger, H256, H256List, IngressProofsList, IrysBlockHeader, IrysBlockHeaderV1,
    IrysTokenPrice, PoaData, SystemTransactionLedger, U256, UnixTimestampMs, VDFLimiterInfo,
};

fn read_legacy_selector(bytes: &[u8]) -> RowResult<(u8, &[u8])> {
    let (&byte, rest) = bytes.split_first().ok_or_else(|| fail("truncated"))?;
    if byte & 0x80 != 0 {
        return err("bad selector");
    }
    if byte != 1 && byte != 2 {
        return err("bad selector");
    }
    Ok((byte, rest))
}

/// Legacy version-1 header probe. Proof lists stay opaque: only an absent list
/// or a one-byte empty list counts as no proofs.
pub(crate) fn legacy_header_has_ingress_proofs(bytes: &[u8]) -> RowResult<bool> {
    let (version, rest) = read_legacy_selector(bytes)?;
    if version != 1 {
        return err("bad selector");
    }
    let (_, _, has_proofs) = decode_legacy_header_body(rest, true)?;
    Ok(has_proofs)
}

/// Decode a legacy V1 block header (no ingress proofs) and verify its stored
/// `block_hash` matches `key`.
pub(crate) fn decode_legacy_block(bytes: &[u8], key: H256) -> RowResult<IrysBlockHeader> {
    let (version, rest) = read_legacy_selector(bytes)?;
    if version != 1 {
        return err("bad selector");
    }
    let (body, stored_hash, _) = decode_legacy_header_body(rest, false)?;
    if stored_hash != key {
        return err("id mismatch");
    }
    Ok(IrysBlockHeader::V1(body))
}

/// Decode a legacy V1 or V2 commitment and verify its stored `id` matches `key`.
pub(crate) fn decode_legacy_commitment(
    bytes: &[u8],
    key: H256,
) -> RowResult<CommitmentTransaction> {
    let (version, rest) = read_legacy_selector(bytes)?;
    let mut reader = Reader::new(rest);
    let mut flags = reader.flags(2)?;
    let chain_len = take_len(&mut flags, 4, 8)?;
    let fee_len = take_len(&mut flags, 4, 8)?;
    let value_len = take_len(&mut flags, 6, 32)?;
    flags.expect_clear()?;

    let stored_id = reader.hash()?;
    let anchor = reader.hash()?;
    let signer = reader.addr()?;
    let tx = match version {
        1 => {
            let commitment_type = read_kind_v1(&mut reader)?;
            let chain_id = reader.u64_len_raw(chain_len)?;
            let fee = reader.u64_len_raw(fee_len)?;
            let value = read_legacy_word(&mut reader, value_len)?;
            let signature = reader.sig()?;
            reader.finish()?;
            CommitmentTransaction::V1(CommitmentV1WithMetadata {
                tx: CommitmentTransactionV1 {
                    id: stored_id,
                    anchor,
                    signer,
                    commitment_type,
                    chain_id,
                    fee,
                    value,
                    signature,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
        2 => {
            let commitment_type = read_kind_v2(&mut reader)?;
            let chain_id = reader.u64_len_raw(chain_len)?;
            let fee = reader.u64_len_raw(fee_len)?;
            let value = read_legacy_word(&mut reader, value_len)?;
            let signature = reader.sig()?;
            reader.finish()?;
            CommitmentTransaction::V2(CommitmentV2WithMetadata {
                tx: CommitmentTransactionV2 {
                    id: stored_id,
                    anchor,
                    signer,
                    commitment_type,
                    chain_id,
                    fee,
                    value,
                    signature,
                },
                metadata: CommitmentTransactionMetadata::new(),
            })
        }
        _ => return err("bad selector"),
    };
    if stored_id != key {
        return err("id mismatch");
    }
    Ok(tx)
}

fn decode_legacy_header_body(
    bytes: &[u8],
    opaque_proofs: bool,
) -> RowResult<(IrysBlockHeaderV1, H256, bool)> {
    let mut reader = Reader::new(bytes);
    let mut flags = reader.flags(6)?;
    let height_len = take_len(&mut flags, 4, 8)?;
    let diff_len = take_len(&mut flags, 6, 32)?;
    let cumulative_len = take_len(&mut flags, 6, 32)?;
    let last_diff_len = take_len(&mut flags, 5, 16)?;
    let previous_cumulative_len = take_len(&mut flags, 6, 32)?;
    let reward_len = take_len(&mut flags, 6, 32)?;
    let timestamp_len = take_len(&mut flags, 5, 16)?;
    let treasury_len = take_len(&mut flags, 6, 32)?;
    flags.expect_clear()?;

    let stored_hash = reader.hash()?;
    let signature = reader.sig()?;
    let height = reader.u64_len_raw(height_len)?;
    let diff = read_legacy_word(&mut reader, diff_len)?;
    let cumulative_diff = read_legacy_word(&mut reader, cumulative_len)?;
    let solution_hash = reader.hash()?;
    let last_diff_timestamp = UnixTimestampMs::from_millis(reader.u128_len_raw(last_diff_len)?);
    let previous_solution_hash = reader.hash()?;
    let last_epoch_hash = reader.hash()?;
    let chunk_hash = reader.hash()?;
    let previous_block_hash = reader.hash()?;
    let previous_cumulative_diff = read_legacy_word(&mut reader, previous_cumulative_len)?;
    let poa = decode_legacy_poa(&mut reader)?;
    let reward_address = reader.addr()?;
    let reward_amount = read_legacy_word(&mut reader, reward_len)?;
    let miner_address = reader.addr()?;
    let timestamp = UnixTimestampMs::from_millis(reader.u128_len_raw(timestamp_len)?);
    let system_ledgers = decode_legacy_system_ledgers(&mut reader)?;
    let (data_ledgers, saw_proofs) = decode_legacy_data_ledgers(&mut reader, opaque_proofs)?;
    let evm_block_hash = reader.b256()?;
    let vdf_limiter_info = decode_legacy_vdf(&mut reader)?;
    let oracle_irys_price = read_legacy_price(&mut reader)?;
    let ema_irys_price = read_legacy_price(&mut reader)?;
    let treasury = read_legacy_word(&mut reader, treasury_len)?;
    reader.finish()?;

    Ok((
        IrysBlockHeaderV1 {
            block_hash: stored_hash,
            signature,
            height,
            diff,
            cumulative_diff,
            solution_hash,
            last_diff_timestamp,
            previous_solution_hash,
            last_epoch_hash,
            chunk_hash,
            previous_block_hash,
            previous_cumulative_diff,
            poa,
            reward_address,
            reward_amount,
            miner_address,
            timestamp,
            system_ledgers,
            data_ledgers,
            evm_block_hash,
            vdf_limiter_info,
            oracle_irys_price,
            ema_irys_price,
            treasury,
        },
        stored_hash,
        saw_proofs,
    ))
}

fn read_legacy_word(reader: &mut Reader<'_>, len: usize) -> RowResult<U256> {
    if len == 32 {
        Ok(U256::from_be_bytes(reader.array()?))
    } else {
        err("word length")
    }
}

fn read_legacy_price(reader: &mut Reader<'_>) -> RowResult<IrysTokenPrice> {
    Ok(IrysTokenPrice::new(U256::from_be_bytes(reader.array()?)))
}

fn read_legacy_hashes(reader: &mut Reader<'_>) -> RowResult<Vec<H256>> {
    let count = reader.varint()?;
    if count > reader.remaining() / 33 {
        return err("hash count");
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if reader.varint()? != 32 {
            return err("hash length");
        }
        out.push(reader.hash()?);
    }
    Ok(out)
}

fn decode_legacy_poa(reader: &mut Reader<'_>) -> RowResult<PoaData> {
    let mut flags = reader.flags(1)?;
    let offset_len = take_len(&mut flags, 3, 4)?;
    let chunk_present = flags.take(1) != 0;
    let ledger_present = flags.take(1) != 0;
    let tx_path_present = flags.take(1) != 0;
    let data_path_present = flags.take(1) != 0;
    flags.expect_clear()?;
    Ok(PoaData {
        partition_chunk_offset: reader.u32_padded(offset_len)?,
        partition_hash: reader.hash()?,
        chunk: reader.opt_blob(chunk_present)?,
        ledger_id: reader.opt_u32_raw(ledger_present)?,
        tx_path: reader.opt_blob(tx_path_present)?,
        data_path: reader.opt_blob(data_path_present)?,
    })
}

fn decode_legacy_vdf(reader: &mut Reader<'_>) -> RowResult<VDFLimiterInfo> {
    let mut flags = reader.flags(1)?;
    let step_len = take_len(&mut flags, 4, 8)?;
    let difficulty_present = flags.take(1) != 0;
    let next_present = flags.take(1) != 0;
    flags.expect_clear()?;
    Ok(VDFLimiterInfo {
        output: reader.hash()?,
        global_step_number: reader.u64_len_raw(step_len)?,
        seed: reader.hash()?,
        next_seed: reader.hash()?,
        prev_output: reader.hash()?,
        last_step_checkpoints: H256List(read_legacy_hashes(reader)?),
        steps: H256List(read_legacy_hashes(reader)?),
        vdf_difficulty: reader.opt_u64_raw(difficulty_present)?,
        next_vdf_difficulty: reader.opt_u64_raw(next_present)?,
    })
}

fn decode_legacy_system_ledgers(
    reader: &mut Reader<'_>,
) -> RowResult<Vec<SystemTransactionLedger>> {
    reader.framed(3, |bytes| {
        let mut inner = Reader::new(bytes);
        let mut flags = inner.flags(1)?;
        let ledger_len = take_len(&mut flags, 3, 4)?;
        flags.expect_clear()?;
        let ledger_id = inner.u32_padded(ledger_len)?;
        let tx_ids = H256List(read_legacy_hashes(&mut inner)?);
        inner.finish()?;
        Ok(SystemTransactionLedger { ledger_id, tx_ids })
    })
}

fn decode_legacy_data_ledgers(
    reader: &mut Reader<'_>,
    opaque_proofs: bool,
) -> RowResult<(Vec<DataTransactionLedger>, bool)> {
    let mut saw_proofs = false;
    let ledgers = reader.framed(36, |bytes| {
        let (ledger, saw) = decode_legacy_data_ledger(bytes, opaque_proofs)?;
        saw_proofs |= saw;
        Ok(ledger)
    })?;
    Ok((ledgers, saw_proofs))
}

fn decode_legacy_data_ledger(
    bytes: &[u8],
    opaque_proofs: bool,
) -> RowResult<(DataTransactionLedger, bool)> {
    let mut reader = Reader::new(bytes);
    let mut flags = reader.flags(2)?;
    let ledger_len = take_len(&mut flags, 3, 4)?;
    let chunks_len = take_len(&mut flags, 4, 8)?;
    let expires_present = flags.take(1) != 0;
    let proofs_present = flags.take(1) != 0;
    let required_present = flags.take(1) != 0;
    flags.expect_clear()?;
    let ledger_id = reader.u32_padded(ledger_len)?;
    let tx_root = reader.hash()?;
    let tx_ids = H256List(read_legacy_hashes(&mut reader)?);
    let total_chunks = reader.u64_len_raw(chunks_len)?;
    let expires = reader.opt_u64_raw(expires_present)?;
    let (proofs, saw_proofs) = if proofs_present {
        let len = reader.varint()?;
        if len > reader.remaining() {
            return err("proof list");
        }
        let payload = reader.take(len)?;
        if opaque_proofs {
            let saw = match payload {
                [0] => false,
                [] => return err("proof list"),
                _ => true,
            };
            (None, saw)
        } else {
            match payload {
                [0] => (Some(IngressProofsList(Vec::new())), false),
                _ => return err("proof list"),
            }
        }
    } else {
        (None, false)
    };
    let required_proof_count = reader.opt_u8_raw(required_present)?;
    reader.finish()?;
    Ok((
        DataTransactionLedger {
            ledger_id,
            tx_root,
            tx_ids,
            total_chunks,
            expires,
            proofs,
            required_proof_count,
        },
        saw_proofs,
    ))
}
