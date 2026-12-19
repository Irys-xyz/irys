//! Data transaction rows. Only protocol version 1 is stored.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Reader, read_selector, selector_byte, take_len, write_addr, write_fee, write_hash,
    write_opt_fee, write_sig, write_u8, write_u32, write_u64,
};
use irys_types::{
    DataRoot, DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
    DataTransactionMetadata, H256,
};

pub(crate) struct DecodedDataTx {
    pub(crate) tx: DataTransactionHeader,
    pub(crate) stored_id: Option<H256>,
}

pub(crate) fn encode_data_tx(tx: &DataTransactionHeader) -> RowResult<Vec<u8>> {
    let DataTransactionHeader::V1(wrapper) = tx;
    let body = &wrapper.tx;
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_hash(&mut payload, &body.anchor);
    write_addr(&mut payload, &body.signer);
    write_hash(&mut payload, &body.data_root.0);
    write_u64(&mut payload, &mut flags, body.data_size);
    write_u64(&mut payload, &mut flags, body.prefix_size);
    write_fee(&mut payload, &body.term_fee);
    write_u32(&mut payload, &mut flags, body.ledger_id);
    write_u64(&mut payload, &mut flags, body.chain_id);
    write_sig(&mut payload, &body.signature)?;
    write_u8(&mut payload, &mut flags, body.metadata_format);
    write_opt_fee(&mut payload, &mut flags, body.perm_fee.as_ref());

    let mut out = Vec::with_capacity(1 + 3 + payload.len());
    out.push(selector_byte(1));
    flags.append_to(&mut out, 3);
    out.extend(payload);
    Ok(out)
}

pub(crate) fn decode_data_tx(bytes: &[u8]) -> RowResult<DecodedDataTx> {
    let (selector, rest) = read_selector(bytes)?;
    if selector.version != 1 {
        return err("bad selector");
    }
    let mut reader = Reader::new(rest);
    let mut flags = reader.flags(3)?;
    let data_size_len = take_len(&mut flags, 4, 8)?;
    let prefix_size_len = take_len(&mut flags, 4, 8)?;
    let ledger_len = take_len(&mut flags, 3, 4)?;
    let chain_len = take_len(&mut flags, 4, 8)?;
    let metadata_len = take_len(&mut flags, 1, 1)?;
    let perm_present = flags.take(1) != 0;
    flags.expect_clear()?;

    let layout = selector.layout;
    let stored_id = if layout.is_new() {
        None
    } else {
        Some(reader.hash()?)
    };
    let canonical = layout.is_new();
    let tx = DataTransactionHeaderV1 {
        id: stored_id.unwrap_or_else(H256::zero),
        anchor: reader.hash()?,
        signer: reader.addr()?,
        data_root: DataRoot(reader.hash()?),
        data_size: reader.u64_len(data_size_len, canonical)?,
        prefix_size: reader.u64_len(prefix_size_len, canonical)?,
        term_fee: reader.fee(layout)?,
        ledger_id: reader.u32_len(ledger_len, canonical)?,
        chain_id: reader.u64_len(chain_len, canonical)?,
        signature: reader.sig(canonical)?,
        metadata_format: reader.u8_len(metadata_len, canonical)?,
        perm_fee: reader.opt_fee(perm_present, layout)?,
    };
    reader.finish()?;
    Ok(DecodedDataTx {
        tx: DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx,
            metadata: DataTransactionMetadata::new(),
        }),
        stored_id,
    })
}

pub(crate) fn bind_data_tx(decoded: DecodedDataTx, key: H256) -> RowResult<DataTransactionHeader> {
    if let Some(stored) = decoded.stored_id
        && stored != key
    {
        return err("id mismatch");
    }
    let mut tx = decoded.tx;
    tx.id = key;
    Ok(tx)
}
