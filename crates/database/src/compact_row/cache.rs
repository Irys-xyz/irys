//! Cache root rows. Bit 15 of the flag word selects the new layout.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Layout, Reader, take_len, write_cached_at, write_hash, write_hashes, write_opt_u64,
    write_u64,
};
use crate::db_cache::CachedDataRoot;
use irys_types::DataRoot;

pub(crate) fn encode_cache(row: &CachedDataRoot) -> RowResult<Vec<u8>> {
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_u64(&mut payload, &mut flags, row.data_size);
    write_hash(&mut payload, &row.data_root.0);
    write_hashes(&mut payload, &row.txid_set);
    write_hashes(&mut payload, &row.block_set);
    write_opt_u64(&mut payload, &mut flags, row.expiry_height);
    write_cached_at(&mut payload, &mut flags, row.cached_at);
    flags.push(0, 6);
    flags.push(1, 1);

    let mut out = Vec::with_capacity(2 + payload.len());
    flags.append_to(&mut out, 2);
    out.extend(payload);
    Ok(out)
}

pub(crate) fn decode_cache(bytes: &[u8]) -> RowResult<CachedDataRoot> {
    let mut reader = Reader::new(bytes);
    let mut flags = reader.flags(2)?;
    let data_size_len = take_len(&mut flags, 4, 8)?;
    let expiry_present = flags.take(1) != 0;
    let cached_at_len = take_len(&mut flags, 4, 8)?;
    let reserved = flags.take(6);
    let tag = flags.take(1);
    if reserved != 0 {
        return err("reserved bits");
    }
    flags.expect_clear()?;
    let layout = if tag == 0 {
        Layout::Legacy
    } else {
        Layout::New
    };
    let canonical = layout.is_new();
    let row = CachedDataRoot {
        data_size: reader.u64_len(data_size_len, canonical)?,
        data_root: DataRoot(reader.hash()?),
        txid_set: reader.hashes(layout)?,
        block_set: reader.hashes(layout)?,
        expiry_height: reader.opt_u64(expiry_present, canonical)?,
        cached_at: reader.cached_at(cached_at_len)?,
    };
    reader.finish()?;
    Ok(row)
}
