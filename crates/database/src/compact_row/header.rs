//! Block header rows. The storage selector is not a protocol version.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Layout, Reader, pack_with_selector, read_selector, take_len, write_addr, write_hash,
    write_hashes, write_price, write_sig, write_u64, write_u128, write_word,
};
use super::ledger::{
    decode_data_ledgers, decode_system_ledgers, encode_data_ledgers, encode_system_ledgers,
};
use irys_types::{H256, H256List, IrysBlockHeader, IrysBlockHeaderV1, PoaData, VDFLimiterInfo};

#[derive(Debug)]
pub(crate) struct DecodedBlock {
    pub(crate) header: IrysBlockHeader,
    /// `Some` only for a legacy row. The bytes include this hash.
    pub(crate) stored_hash: Option<H256>,
}

pub(crate) fn encode_block(header: &IrysBlockHeader) -> Vec<u8> {
    let (version, body) = match header {
        IrysBlockHeader::V1(body) => (1_u8, body),
        IrysBlockHeader::V2(body) => (2, body),
    };
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_sig(&mut payload, &body.signature);
    write_u64(&mut payload, &mut flags, body.height);
    write_word(&mut payload, &mut flags, &body.diff);
    write_word(&mut payload, &mut flags, &body.cumulative_diff);
    write_hash(&mut payload, &body.solution_hash);
    write_u128(
        &mut payload,
        &mut flags,
        body.last_diff_timestamp.as_millis(),
    );
    write_hash(&mut payload, &body.previous_solution_hash);
    write_hash(&mut payload, &body.last_epoch_hash);
    write_hash(&mut payload, &body.chunk_hash);
    write_hash(&mut payload, &body.previous_block_hash);
    write_word(&mut payload, &mut flags, &body.previous_cumulative_diff);
    payload.extend(encode_poa(&body.poa));
    write_addr(&mut payload, &body.reward_address);
    write_word(&mut payload, &mut flags, &body.reward_amount);
    write_addr(&mut payload, &body.miner_address);
    write_u128(&mut payload, &mut flags, body.timestamp.as_millis());
    payload.extend(encode_system_ledgers(&body.system_ledgers));
    payload.extend(encode_data_ledgers(&body.data_ledgers));
    payload.extend_from_slice(body.evm_block_hash.as_slice());
    payload.extend(encode_vdf(&body.vdf_limiter_info));
    write_price(&mut payload, &body.oracle_irys_price);
    write_price(&mut payload, &body.ema_irys_price);
    write_word(&mut payload, &mut flags, &body.treasury);

    pack_with_selector(version, flags, 6, payload)
}

pub(crate) fn decode_block(bytes: &[u8]) -> RowResult<DecodedBlock> {
    let (selector, rest) = read_selector(bytes)?;
    if !selector.layout.is_new() && selector.version != 1 {
        return err("bad selector");
    }
    let (body, stored_hash, _) = decode_body(rest, selector.layout, false)?;
    let header = match selector.version {
        1 => IrysBlockHeader::V1(body),
        2 => IrysBlockHeader::V2(body),
        _ => return err("bad selector"),
    };
    Ok(DecodedBlock {
        header,
        stored_hash,
    })
}

/// Legacy version-1 header. Proof lists stay opaque: only an absent list or a
/// one-byte empty list counts as no proofs.
#[cfg(test)]
pub(crate) fn legacy_header_has_ingress_proofs(bytes: &[u8]) -> RowResult<bool> {
    let (selector, rest) = read_selector(bytes)?;
    if selector.layout.is_new() || selector.version != 1 {
        return err("bad selector");
    }
    let (_, _, has_proofs) = decode_body(rest, Layout::Legacy, true)?;
    Ok(has_proofs)
}

/// Same as [`legacy_header_has_ingress_proofs`], also verifying the stored
/// `block_hash` matches `key` when the header does not carry legacy V1 proofs.
pub(crate) fn legacy_header_has_ingress_proofs_for_key(bytes: &[u8], key: H256) -> RowResult<bool> {
    let (selector, rest) = read_selector(bytes)?;
    if selector.layout.is_new() || selector.version != 1 {
        return err("bad selector");
    }
    let (_, stored_hash, has_proofs) = decode_body(rest, Layout::Legacy, true)?;
    if has_proofs {
        return Ok(true);
    }
    if let Some(stored) = stored_hash
        && stored != key
    {
        return err("id mismatch");
    }
    Ok(false)
}

pub(crate) fn bind_block(decoded: DecodedBlock, key: H256) -> RowResult<IrysBlockHeader> {
    if let Some(stored) = decoded.stored_hash
        && stored != key
    {
        return err("id mismatch");
    }
    let mut header = decoded.header;
    header.block_hash = key;
    Ok(header)
}

fn decode_body(
    bytes: &[u8],
    layout: Layout,
    opaque_proofs: bool,
) -> RowResult<(IrysBlockHeaderV1, Option<H256>, bool)> {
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

    let stored_hash = if layout.is_new() {
        None
    } else {
        Some(reader.hash()?)
    };
    let signature = reader.sig()?;
    let height = reader.u64_len(height_len, layout.is_new())?;
    let diff = reader.word(diff_len, layout)?;
    let cumulative_diff = reader.word(cumulative_len, layout)?;
    let solution_hash = reader.hash()?;
    let last_diff_timestamp = reader.timestamp_ms(last_diff_len, layout)?;
    let previous_solution_hash = reader.hash()?;
    let last_epoch_hash = reader.hash()?;
    let chunk_hash = reader.hash()?;
    let previous_block_hash = reader.hash()?;
    let previous_cumulative_diff = reader.word(previous_cumulative_len, layout)?;
    let poa = decode_poa(&mut reader, layout)?;
    let reward_address = reader.addr()?;
    let reward_amount = reader.word(reward_len, layout)?;
    let miner_address = reader.addr()?;
    let timestamp = reader.timestamp_ms(timestamp_len, layout)?;
    let system_ledgers = decode_system_ledgers(&mut reader, layout)?;
    let (data_ledgers, saw_proofs) = decode_data_ledgers(&mut reader, layout, opaque_proofs)?;
    let evm_block_hash = reader.b256()?;
    let vdf_limiter_info = decode_vdf(&mut reader, layout)?;
    let oracle_irys_price = reader.price(layout)?;
    let ema_irys_price = reader.price(layout)?;
    let treasury = reader.word(treasury_len, layout)?;
    reader.finish()?;

    Ok((
        IrysBlockHeaderV1 {
            block_hash: stored_hash.unwrap_or_else(H256::zero),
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

fn encode_poa(poa: &PoaData) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    super::io::write_u32(&mut payload, &mut flags, poa.partition_chunk_offset);
    write_hash(&mut payload, &poa.partition_hash);
    super::io::write_opt_blob(
        &mut payload,
        &mut flags,
        poa.chunk.as_ref().map(|chunk| chunk.0.as_slice()),
    );
    super::io::write_opt_u32(&mut payload, &mut flags, poa.ledger_id);
    super::io::write_opt_blob(
        &mut payload,
        &mut flags,
        poa.tx_path.as_ref().map(|path| path.0.as_slice()),
    );
    super::io::write_opt_blob(
        &mut payload,
        &mut flags,
        poa.data_path.as_ref().map(|path| path.0.as_slice()),
    );
    super::io::pack(flags, 1, payload)
}

fn decode_poa(reader: &mut Reader<'_>, layout: Layout) -> RowResult<PoaData> {
    let mut flags = reader.flags(1)?;
    let offset_len = take_len(&mut flags, 3, 4)?;
    let chunk_present = flags.take(1) != 0;
    let ledger_present = flags.take(1) != 0;
    let tx_path_present = flags.take(1) != 0;
    let data_path_present = flags.take(1) != 0;
    flags.expect_clear()?;
    let canonical = layout.is_new();
    Ok(PoaData {
        partition_chunk_offset: reader.u32_len(offset_len, canonical)?,
        partition_hash: reader.hash()?,
        chunk: reader.opt_blob(chunk_present)?,
        ledger_id: reader.opt_u32(ledger_present, canonical)?,
        tx_path: reader.opt_blob(tx_path_present)?,
        data_path: reader.opt_blob(data_path_present)?,
    })
}

fn encode_vdf(vdf: &VDFLimiterInfo) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_hash(&mut payload, &vdf.output);
    write_u64(&mut payload, &mut flags, vdf.global_step_number);
    write_hash(&mut payload, &vdf.seed);
    write_hash(&mut payload, &vdf.next_seed);
    write_hash(&mut payload, &vdf.prev_output);
    write_hashes(&mut payload, &vdf.last_step_checkpoints.0);
    write_hashes(&mut payload, &vdf.steps.0);
    super::io::write_opt_u64(&mut payload, &mut flags, vdf.vdf_difficulty);
    super::io::write_opt_u64(&mut payload, &mut flags, vdf.next_vdf_difficulty);
    super::io::pack(flags, 1, payload)
}

fn decode_vdf(reader: &mut Reader<'_>, layout: Layout) -> RowResult<VDFLimiterInfo> {
    let mut flags = reader.flags(1)?;
    let step_len = take_len(&mut flags, 4, 8)?;
    let difficulty_present = flags.take(1) != 0;
    let next_present = flags.take(1) != 0;
    flags.expect_clear()?;
    let canonical = layout.is_new();
    Ok(VDFLimiterInfo {
        output: reader.hash()?,
        global_step_number: reader.u64_len(step_len, canonical)?,
        seed: reader.hash()?,
        next_seed: reader.hash()?,
        prev_output: reader.hash()?,
        last_step_checkpoints: H256List(reader.hashes(layout)?),
        steps: H256List(reader.hashes(layout)?),
        vdf_difficulty: reader.opt_u64(difficulty_present, canonical)?,
        next_vdf_difficulty: reader.opt_u64(next_present, canonical)?,
    })
}
