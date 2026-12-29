//! System and data ledgers inside a block header.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Layout, Reader, pack, take_len, write_hashes, write_opt_u8, write_opt_u64, write_u32,
    write_u64, write_varint,
};
use super::proof::{decode_proof_list, encode_proof_list};
use irys_types::{DataTransactionLedger, H256List, IngressProofsList, SystemTransactionLedger};

pub(crate) fn decode_system_ledgers(
    reader: &mut Reader<'_>,
    layout: Layout,
) -> RowResult<Vec<SystemTransactionLedger>> {
    // Flag byte, empty hash-list length, and the frame length.
    reader.framed(3, |bytes| decode_system_ledger(bytes, layout))
}

pub(crate) fn decode_data_ledgers(
    reader: &mut Reader<'_>,
    layout: Layout,
    opaque_proofs: bool,
) -> RowResult<(Vec<DataTransactionLedger>, bool)> {
    let mut saw_proofs = false;
    // Two flag bytes, a transaction root, an empty hash list, and the frame length.
    let ledgers = reader.framed(36, |bytes| {
        let (ledger, saw) = decode_data_ledger(bytes, layout, opaque_proofs)?;
        saw_proofs |= saw;
        Ok(ledger)
    })?;
    Ok((ledgers, saw_proofs))
}

pub(crate) fn encode_system_ledgers(ledgers: &[SystemTransactionLedger]) -> Vec<u8> {
    encode_framed(ledgers, encode_system_ledger)
}

pub(crate) fn encode_data_ledgers(ledgers: &[DataTransactionLedger]) -> Vec<u8> {
    encode_framed(ledgers, encode_data_ledger)
}

fn encode_framed<T>(items: &[T], encode: impl Fn(&T) -> Vec<u8>) -> Vec<u8> {
    let mut buf = Vec::new();
    write_varint(&mut buf, items.len());
    for item in items {
        let part = encode(item);
        write_varint(&mut buf, part.len());
        buf.extend_from_slice(&part);
    }
    buf
}

fn decode_system_ledger(bytes: &[u8], layout: Layout) -> RowResult<SystemTransactionLedger> {
    let mut reader = Reader::new(bytes);
    let mut flags = reader.flags(1)?;
    let ledger_len = take_len(&mut flags, 3, 4)?;
    flags.expect_clear()?;
    let ledger_id = reader.u32_len(ledger_len, layout.is_new())?;
    let tx_ids = H256List(reader.hashes(layout)?);
    reader.finish()?;
    Ok(SystemTransactionLedger { ledger_id, tx_ids })
}

fn decode_data_ledger(
    bytes: &[u8],
    layout: Layout,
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
    let canonical = layout.is_new();
    let ledger_id = reader.u32_len(ledger_len, canonical)?;
    let tx_root = reader.hash()?;
    let tx_ids = H256List(reader.hashes(layout)?);
    let total_chunks = reader.u64_len(chunks_len, canonical)?;
    let expires = reader.opt_u64(expires_present, canonical)?;
    let (proofs, saw_proofs) = if proofs_present {
        let len = reader.varint()?;
        if len > reader.remaining() {
            return err("proof list");
        }
        let payload = reader.take(len)?;
        match layout {
            Layout::Legacy if opaque_proofs => {
                let saw = match payload {
                    [0] => false,
                    [] => return err("proof list"),
                    _ => true,
                };
                (None, saw)
            }
            Layout::Legacy => match payload {
                [0] => (Some(IngressProofsList(Vec::new())), false),
                _ => return err("proof list"),
            },
            Layout::New => (Some(decode_proof_list(payload)?), false),
        }
    } else {
        (None, false)
    };
    let required_proof_count = reader.opt_u8(required_present, canonical)?;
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

fn encode_system_ledger(ledger: &SystemTransactionLedger) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_u32(&mut payload, &mut flags, ledger.ledger_id);
    write_hashes(&mut payload, &ledger.tx_ids.0);
    pack(flags, 1, payload)
}

fn encode_data_ledger(ledger: &DataTransactionLedger) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_u32(&mut payload, &mut flags, ledger.ledger_id);
    payload.extend_from_slice(&ledger.tx_root.0);
    write_hashes(&mut payload, &ledger.tx_ids.0);
    write_u64(&mut payload, &mut flags, ledger.total_chunks);
    write_opt_u64(&mut payload, &mut flags, ledger.expires);
    write_opt_proofs(&mut payload, &mut flags, ledger.proofs.as_ref());
    write_opt_u8(&mut payload, &mut flags, ledger.required_proof_count);
    pack(flags, 2, payload)
}

fn write_opt_proofs(buf: &mut Vec<u8>, flags: &mut FlagBuf, proofs: Option<&IngressProofsList>) {
    match proofs {
        None => flags.push(0, 1),
        Some(list) => {
            flags.push(1, 1);
            let body = encode_proof_list(list);
            write_varint(buf, body.len());
            buf.extend(body);
        }
    }
}
