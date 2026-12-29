//! Block header rows. The storage selector is not a protocol version.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Reader, pack_with_selector, read_selector, take_len, write_addr, write_hash,
    write_hashes, write_price, write_sig, write_u64, write_u128, write_word,
};
use super::ledger::{
    decode_data_ledgers, decode_system_ledgers, encode_data_ledgers, encode_system_ledgers,
};
use irys_types::{H256, H256List, IrysBlockHeader, IrysBlockHeaderV1, PoaData, VDFLimiterInfo};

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

pub(crate) fn decode_block(bytes: &[u8]) -> RowResult<IrysBlockHeader> {
    let (version, rest) = read_selector(bytes)?;
    let body = decode_body(rest)?;
    match version {
        1 => Ok(IrysBlockHeader::V1(body)),
        2 => Ok(IrysBlockHeader::V2(body)),
        _ => err("bad selector"),
    }
}

pub(crate) fn bind_block(mut header: IrysBlockHeader, key: H256) -> IrysBlockHeader {
    header.block_hash = key;
    header
}

fn decode_body(bytes: &[u8]) -> RowResult<IrysBlockHeaderV1> {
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

    let signature = reader.sig()?;
    let height = reader.u64_len(height_len)?;
    let diff = reader.word(diff_len)?;
    let cumulative_diff = reader.word(cumulative_len)?;
    let solution_hash = reader.hash()?;
    let last_diff_timestamp = reader.timestamp_ms(last_diff_len)?;
    let previous_solution_hash = reader.hash()?;
    let last_epoch_hash = reader.hash()?;
    let chunk_hash = reader.hash()?;
    let previous_block_hash = reader.hash()?;
    let previous_cumulative_diff = reader.word(previous_cumulative_len)?;
    let poa = decode_poa(&mut reader)?;
    let reward_address = reader.addr()?;
    let reward_amount = reader.word(reward_len)?;
    let miner_address = reader.addr()?;
    let timestamp = reader.timestamp_ms(timestamp_len)?;
    let system_ledgers = decode_system_ledgers(&mut reader)?;
    let data_ledgers = decode_data_ledgers(&mut reader)?;
    let evm_block_hash = reader.b256()?;
    let vdf_limiter_info = decode_vdf(&mut reader)?;
    let oracle_irys_price = reader.price()?;
    let ema_irys_price = reader.price()?;
    let treasury = reader.word(treasury_len)?;
    reader.finish()?;

    Ok(IrysBlockHeaderV1 {
        block_hash: H256::zero(),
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
    })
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

fn decode_poa(reader: &mut Reader<'_>) -> RowResult<PoaData> {
    let mut flags = reader.flags(1)?;
    let offset_len = take_len(&mut flags, 3, 4)?;
    let chunk_present = flags.take(1) != 0;
    let ledger_present = flags.take(1) != 0;
    let tx_path_present = flags.take(1) != 0;
    let data_path_present = flags.take(1) != 0;
    flags.expect_clear()?;
    Ok(PoaData {
        partition_chunk_offset: reader.u32_len(offset_len)?,
        partition_hash: reader.hash()?,
        chunk: reader.opt_blob(chunk_present)?,
        ledger_id: reader.opt_u32(ledger_present)?,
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

fn decode_vdf(reader: &mut Reader<'_>) -> RowResult<VDFLimiterInfo> {
    let mut flags = reader.flags(1)?;
    let step_len = take_len(&mut flags, 4, 8)?;
    let difficulty_present = flags.take(1) != 0;
    let next_present = flags.take(1) != 0;
    flags.expect_clear()?;
    Ok(VDFLimiterInfo {
        output: reader.hash()?,
        global_step_number: reader.u64_len(step_len)?,
        seed: reader.hash()?,
        next_seed: reader.hash()?,
        prev_output: reader.hash()?,
        last_step_checkpoints: H256List(reader.hashes()?),
        steps: H256List(reader.hashes()?),
        vdf_difficulty: reader.opt_u64(difficulty_present)?,
        next_vdf_difficulty: reader.opt_u64(next_present)?,
    })
}
