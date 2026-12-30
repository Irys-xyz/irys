//! Cache root rows. Leading `0x81` selector byte, 1 flag byte, and fixed
//! 8-byte `cached_at`.

use super::error::{RowResult, err};
use super::io::{
    FlagBuf, Layout, Reader, pack_with_selector, read_selector, take_len, write_cached_at,
    write_hash, write_hashes, write_opt_u64, write_u64,
};
use crate::db_cache::CachedDataRoot;
use irys_types::DataRoot;

pub(crate) fn encode_cache(row: &CachedDataRoot) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut flags = FlagBuf::default();
    write_u64(&mut payload, &mut flags, row.data_size);
    write_hash(&mut payload, &row.data_root.0);
    write_hashes(&mut payload, &row.txid_set);
    write_hashes(&mut payload, &row.block_set);
    write_opt_u64(&mut payload, &mut flags, row.expiry_height);
    write_cached_at(&mut payload, row.cached_at);

    pack_with_selector(1, flags, 1, payload)
}

pub(crate) fn decode_cache(bytes: &[u8]) -> RowResult<CachedDataRoot> {
    let (selector, rest) = read_selector(bytes)?;
    if !selector.layout.is_new() || selector.version != 1 {
        return err("bad selector");
    }
    let mut reader = Reader::new(rest);
    let mut flags = reader.flags(1)?;
    let data_size_len = take_len(&mut flags, 4, 8)?;
    let expiry_present = flags.take(1) != 0;
    flags.expect_clear()?;
    let row = CachedDataRoot {
        data_size: reader.u64_len(data_size_len, true)?,
        data_root: DataRoot(reader.hash()?),
        txid_set: reader.hashes(Layout::New)?,
        block_set: reader.hashes(Layout::New)?,
        expiry_height: reader.opt_u64(expiry_present, true)?,
        cached_at: reader.cached_at()?,
    };
    reader.finish()?;
    Ok(row)
}
