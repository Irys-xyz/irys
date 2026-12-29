//! Data transaction rows. Only protocol version 1 is stored.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Reader, pack_with_selector, read_selector, take_len, write_addr, write_fee,
    write_hash, write_opt_fee, write_sig, write_u8, write_u32, write_u64,
};
use irys_types::{
    DataRoot, DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
    DataTransactionMetadata, H256,
};

pub(crate) fn encode_data_tx(tx: &DataTransactionHeader) -> Vec<u8> {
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
    write_sig(&mut payload, &body.signature);
    write_u8(&mut payload, &mut flags, body.metadata_format);
    write_opt_fee(&mut payload, &mut flags, body.perm_fee.as_ref());

    pack_with_selector(1, flags, 3, payload)
}

pub(crate) fn decode_data_tx(bytes: &[u8]) -> RowResult<DataTransactionHeader> {
    let (selector, rest) = read_selector(bytes)?;
    if !selector.layout.is_new() || selector.version != 1 {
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

    let tx = DataTransactionHeaderV1 {
        id: H256::zero(),
        anchor: reader.hash()?,
        signer: reader.addr()?,
        data_root: DataRoot(reader.hash()?),
        data_size: reader.u64_len(data_size_len, true)?,
        prefix_size: reader.u64_len(prefix_size_len, true)?,
        term_fee: reader.fee()?,
        ledger_id: reader.u32_len(ledger_len, true)?,
        chain_id: reader.u64_len(chain_len, true)?,
        signature: reader.sig()?,
        metadata_format: reader.u8_len(metadata_len, true)?,
        perm_fee: reader.opt_fee(perm_present)?,
    };
    reader.finish()?;
    Ok(DataTransactionHeader::V1(
        DataTransactionHeaderV1WithMetadata {
            tx,
            metadata: DataTransactionMetadata::new(),
        },
    ))
}

pub(crate) fn bind_data_tx(mut tx: DataTransactionHeader, key: H256) -> DataTransactionHeader {
    tx.id = key;
    tx
}
