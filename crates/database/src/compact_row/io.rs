//! Checked bytes for both row layouts.
//!
//! Counts are minimal unsigned varints. A legacy integer may keep leading
//! zeros. A new integer must not. Fixed-width records check
//! `count <= remaining / stride` before allocation.

use super::error::{RowResult, err, fail};
use irys_types::{
    Base64, BoundedFee, H256, IrysAddress, IrysSignature, IrysTokenPrice, Signature, U256,
    UnixTimestamp, UnixTimestampMs,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Legacy,
    New,
}

impl Layout {
    pub(crate) fn is_new(self) -> bool {
        matches!(self, Self::New)
    }
}

pub(crate) struct Selector {
    pub(crate) version: u8,
    pub(crate) layout: Layout,
}

pub(crate) fn read_selector(bytes: &[u8]) -> RowResult<(Selector, &[u8])> {
    let (&byte, rest) = bytes.split_first().ok_or_else(|| fail("truncated"))?;
    let version = byte & 0x7F;
    if version != 1 && version != 2 {
        return err("bad selector");
    }
    let layout = if byte & 0x80 == 0 {
        Layout::Legacy
    } else {
        Layout::New
    };
    Ok((Selector { version, layout }, rest))
}

pub(crate) fn selector_byte(version: u8) -> u8 {
    version | 0x80
}

pub(crate) struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn finish(&self) -> RowResult<()> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            err("trailing bytes")
        }
    }

    pub(crate) fn take(&mut self, len: usize) -> RowResult<&'a [u8]> {
        if self.buf.len() < len {
            return err("truncated");
        }
        let (head, tail) = self.buf.split_at(len);
        self.buf = tail;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> RowResult<u8> {
        let bytes = self.take(1)?;
        Ok(bytes[0])
    }

    pub(crate) fn array<const N: usize>(&mut self) -> RowResult<[u8; N]> {
        let bytes = self.take(N)?;
        bytes.try_into().map_err(|_| fail("truncated"))
    }

    pub(crate) fn varint(&mut self) -> RowResult<usize> {
        let (value, rest) = read_varint(self.buf)?;
        self.buf = rest;
        Ok(value)
    }

    pub(crate) fn flags(&mut self, width: usize) -> RowResult<FlagBits> {
        if width > 16 {
            return err("flag width");
        }
        let bytes = self.take(width)?;
        let mut le = [0_u8; 16];
        le[..width].copy_from_slice(bytes);
        Ok(FlagBits {
            bits: u128::from_le_bytes(le),
        })
    }

    pub(crate) fn hash(&mut self) -> RowResult<H256> {
        Ok(H256(self.array()?))
    }

    pub(crate) fn addr(&mut self) -> RowResult<IrysAddress> {
        Ok(IrysAddress::from(self.array::<20>()?))
    }

    pub(crate) fn b256(&mut self) -> RowResult<alloy_primitives::B256> {
        Ok(alloy_primitives::B256::from(self.array::<32>()?))
    }

    pub(crate) fn sig(&mut self) -> RowResult<IrysSignature> {
        let bytes = self.take(65)?;
        let parity = bytes[64];
        if parity > 1 {
            return err("signature parity");
        }
        let r = alloy_primitives::U256::from_le_slice(&bytes[0..32]);
        let s = alloy_primitives::U256::from_le_slice(&bytes[32..64]);
        Ok(IrysSignature::new(Signature::new(r, s, parity == 1)))
    }

    pub(crate) fn u64_len(&mut self, len: usize, canonical: bool) -> RowResult<u64> {
        Ok(u64::from_be_bytes(pad8(
            &self.uint_bytes(len, 8, canonical)?,
        )?))
    }

    pub(crate) fn u32_len(&mut self, len: usize, canonical: bool) -> RowResult<u32> {
        Ok(u32::from_be_bytes(pad4(
            &self.uint_bytes(len, 4, canonical)?,
        )?))
    }

    pub(crate) fn u8_len(&mut self, len: usize, canonical: bool) -> RowResult<u8> {
        let bytes = self.uint_bytes(len, 1, canonical)?;
        Ok(bytes.first().copied().unwrap_or(0))
    }

    pub(crate) fn u128_len(&mut self, len: usize, canonical: bool) -> RowResult<u128> {
        Ok(u128::from_be_bytes(pad16(
            &self.uint_bytes(len, 16, canonical)?,
        )?))
    }

    pub(crate) fn word(&mut self, len: usize, layout: Layout) -> RowResult<U256> {
        if layout.is_new() {
            if len > 32 {
                return err("word length");
            }
            Ok(be_u256(&self.uint_bytes(len, 32, true)?)?)
        } else if len == 32 {
            Ok(U256::from_be_bytes(self.array()?))
        } else {
            err("word length")
        }
    }

    pub(crate) fn timestamp_ms(
        &mut self,
        len: usize,
        layout: Layout,
    ) -> RowResult<UnixTimestampMs> {
        Ok(UnixTimestampMs::from_millis(
            self.u128_len(len, layout.is_new())?,
        ))
    }

    pub(crate) fn cached_at(&mut self, len: usize) -> RowResult<UnixTimestamp> {
        if len != 8 {
            return err("timestamp length");
        }
        Ok(UnixTimestamp::from_secs(u64::from_be_bytes(self.array()?)))
    }

    pub(crate) fn price(&mut self, layout: Layout) -> RowResult<IrysTokenPrice> {
        let amount = if layout.is_new() {
            let len = usize::from(self.u8()?);
            if len > 32 {
                return err("price length");
            }
            be_u256(&self.uint_bytes(len, 32, true)?)?
        } else {
            U256::from_be_bytes(self.array()?)
        };
        Ok(IrysTokenPrice::new(amount))
    }

    pub(crate) fn opt_u64(&mut self, present: bool, canonical: bool) -> RowResult<Option<u64>> {
        let Some(len) = self.opt_len(present, 8)? else {
            return Ok(None);
        };
        Ok(Some(self.u64_len(len, canonical)?))
    }

    pub(crate) fn opt_u32(&mut self, present: bool, canonical: bool) -> RowResult<Option<u32>> {
        let Some(len) = self.opt_len(present, 4)? else {
            return Ok(None);
        };
        Ok(Some(self.u32_len(len, canonical)?))
    }

    pub(crate) fn opt_u8(&mut self, present: bool, canonical: bool) -> RowResult<Option<u8>> {
        let Some(len) = self.opt_len(present, 1)? else {
            return Ok(None);
        };
        Ok(Some(self.u8_len(len, canonical)?))
    }

    pub(crate) fn opt_blob(&mut self, present: bool) -> RowResult<Option<Base64>> {
        let Some(len) = self.opt_len(present, usize::MAX)? else {
            return Ok(None);
        };
        Ok(Some(Base64(self.take(len)?.to_vec())))
    }

    pub(crate) fn fee(&mut self, layout: Layout) -> RowResult<BoundedFee> {
        let flag = self.u8()?;
        let amount = if layout.is_new() {
            if flag > 32 {
                return err("fee length");
            }
            be_u256(&self.uint_bytes(usize::from(flag), 32, true)?)?
        } else if flag == 32 {
            U256::from_be_bytes(self.array()?)
        } else {
            return err("fee length");
        };
        Ok(BoundedFee::new(amount))
    }

    pub(crate) fn opt_fee(
        &mut self,
        present: bool,
        layout: Layout,
    ) -> RowResult<Option<BoundedFee>> {
        if !present {
            return Ok(None);
        }
        let len = self.varint()?;
        let bytes = self.take(len)?;
        let mut inner = Reader::new(bytes);
        let fee = inner.fee(layout)?;
        inner.finish()?;
        Ok(Some(fee))
    }

    pub(crate) fn hashes(&mut self, layout: Layout) -> RowResult<Vec<H256>> {
        let count = self.varint()?;
        let stride = if layout.is_new() { 32 } else { 33 };
        if count > self.remaining() / stride {
            return err("hash count");
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if !layout.is_new() {
                let len = self.varint()?;
                if len != 32 {
                    return err("hash length");
                }
            }
            out.push(self.hash()?);
        }
        Ok(out)
    }

    pub(crate) fn framed<T>(
        &mut self,
        min_frame: usize,
        mut decode: impl FnMut(&[u8]) -> RowResult<T>,
    ) -> RowResult<Vec<T>> {
        let count = self.varint()?;
        if min_frame == 0 || count > self.remaining() / min_frame {
            return err("list count");
        }
        let mut out = Vec::new();
        for _ in 0..count {
            let len = self.varint()?;
            let frame = self.take(len)?;
            if out.try_reserve(1).is_err() {
                return err("capacity");
            }
            out.push(decode(frame)?);
        }
        Ok(out)
    }

    fn opt_len(&mut self, present: bool, max: usize) -> RowResult<Option<usize>> {
        if !present {
            return Ok(None);
        }
        let len = self.varint()?;
        if len > max {
            return err("integer length");
        }
        Ok(Some(len))
    }

    fn uint_bytes(&mut self, len: usize, max: usize, canonical: bool) -> RowResult<Vec<u8>> {
        if len > max {
            return err("integer length");
        }
        let bytes = self.take(len)?.to_vec();
        if canonical && bytes.first() == Some(&0) {
            return err("leading zero");
        }
        Ok(bytes)
    }
}

pub(crate) struct FlagBits {
    bits: u128,
}

impl FlagBits {
    pub(crate) fn take(&mut self, width: u8) -> u128 {
        debug_assert!(width <= 64);
        let mask = (1_u128 << width) - 1;
        let value = self.bits & mask;
        self.bits >>= width;
        value
    }

    pub(crate) fn expect_clear(self) -> RowResult<()> {
        if self.bits == 0 {
            Ok(())
        } else {
            err("reserved bits")
        }
    }
}

pub(crate) fn take_len(flags: &mut FlagBits, width: u8, max: usize) -> RowResult<usize> {
    let len = usize::try_from(flags.take(width)).map_err(|_| fail("flag length"))?;
    if len > max {
        return err("flag length");
    }
    Ok(len)
}

#[derive(Default)]
pub(crate) struct FlagBuf {
    bits: u128,
    shift: u8,
}

impl FlagBuf {
    pub(crate) fn push(&mut self, value: u128, width: u8) {
        debug_assert!(width <= 64);
        debug_assert!(value < (1_u128 << width));
        self.bits |= value << self.shift;
        self.shift += width;
    }

    pub(crate) fn append_to(self, out: &mut Vec<u8>, nbytes: usize) {
        let bytes = self.bits.to_le_bytes();
        out.extend_from_slice(&bytes[..nbytes]);
    }
}

pub(crate) fn pack(flags: FlagBuf, width: usize, payload: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(width + payload.len());
    flags.append_to(&mut out, width);
    out.extend(payload);
    out
}

pub(crate) fn write_varint(buf: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        let low = u8::try_from(value & 0x7F).expect("seven bits");
        buf.push(low | 0x80);
        value >>= 7;
    }
    buf.push(u8::try_from(value).expect("varint tail"));
}

pub(crate) fn read_varint(buf: &[u8]) -> RowResult<(usize, &[u8])> {
    let mut value = 0_u128;
    for index in 0..10 {
        let Some(&byte) = buf.get(index) else {
            return err("truncated varint");
        };
        let piece = u128::from(byte & 0x7F);
        if index == 9 && (byte >= 0x80 || piece > 1) {
            return err("varint overflow");
        }
        value |= piece << (index * 7);
        if byte < 0x80 {
            if index > 0 && piece == 0 {
                return err("nonminimal varint");
            }
            let value = usize::try_from(value).map_err(|_| fail("varint overflow"))?;
            return Ok((value, &buf[index + 1..]));
        }
    }
    err("varint overflow")
}

pub(crate) fn write_minimal(buf: &mut Vec<u8>, be: &[u8]) -> usize {
    let len = minimal_len(be);
    buf.extend_from_slice(&be[be.len() - len..]);
    len
}

pub(crate) fn minimal_len(be: &[u8]) -> usize {
    be.iter()
        .position(|&byte| byte != 0)
        .map_or(0, |index| be.len() - index)
}

pub(crate) fn write_u64(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: u64) {
    let len = write_minimal(buf, &value.to_be_bytes());
    flags.push(len as u128, 4);
}

pub(crate) fn write_u32(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: u32) {
    let len = write_minimal(buf, &value.to_be_bytes());
    flags.push(len as u128, 3);
}

pub(crate) fn write_u8(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: u8) {
    let len = write_minimal(buf, &value.to_be_bytes());
    flags.push(len as u128, 1);
}

pub(crate) fn write_u128(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: u128) {
    let len = write_minimal(buf, &value.to_be_bytes());
    flags.push(len as u128, 5);
}

pub(crate) fn write_word(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: &U256) {
    let len = write_minimal(buf, &value.to_be_bytes());
    flags.push(len as u128, 6);
}

pub(crate) fn write_hash(buf: &mut Vec<u8>, hash: &H256) {
    buf.extend_from_slice(&hash.0);
}

pub(crate) fn write_addr(buf: &mut Vec<u8>, address: &IrysAddress) {
    buf.extend_from_slice(address.0.as_slice());
}

pub(crate) fn write_sig(buf: &mut Vec<u8>, signature: &IrysSignature) -> RowResult<()> {
    let inner = signature.reth_signature();
    let parity = inner.v() as u8;
    if parity > 1 {
        return err("signature parity");
    }
    buf.extend_from_slice(inner.r().as_le_bytes().as_ref());
    buf.extend_from_slice(inner.s().as_le_bytes().as_ref());
    buf.push(parity);
    Ok(())
}

pub(crate) fn write_price(buf: &mut Vec<u8>, price: &IrysTokenPrice) {
    let be = price.amount.to_be_bytes();
    let len = minimal_len(&be);
    buf.push(len as u8);
    buf.extend_from_slice(&be[be.len() - len..]);
}

pub(crate) fn write_fee(buf: &mut Vec<u8>, fee: &BoundedFee) {
    let be = fee.get().to_be_bytes();
    let len = minimal_len(&be);
    buf.push(len as u8);
    buf.extend_from_slice(&be[be.len() - len..]);
}

pub(crate) fn write_opt_u64(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: Option<u64>) {
    write_opt(buf, flags, value, |tmp, value| {
        write_minimal(tmp, &value.to_be_bytes());
    });
}

pub(crate) fn write_opt_u32(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: Option<u32>) {
    write_opt(buf, flags, value, |tmp, value| {
        write_minimal(tmp, &value.to_be_bytes());
    });
}

pub(crate) fn write_opt_u8(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: Option<u8>) {
    write_opt(buf, flags, value, |tmp, value| {
        write_minimal(tmp, &value.to_be_bytes());
    });
}

pub(crate) fn write_opt_blob(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: Option<&[u8]>) {
    match value {
        None => flags.push(0, 1),
        Some(bytes) => {
            flags.push(1, 1);
            write_varint(buf, bytes.len());
            buf.extend_from_slice(bytes);
        }
    }
}

pub(crate) fn write_opt_fee(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: Option<&BoundedFee>) {
    match value {
        None => flags.push(0, 1),
        Some(fee) => {
            flags.push(1, 1);
            let mut body = Vec::new();
            write_fee(&mut body, fee);
            write_varint(buf, body.len());
            buf.extend(body);
        }
    }
}

pub(crate) fn write_hashes(buf: &mut Vec<u8>, hashes: &[H256]) {
    write_varint(buf, hashes.len());
    for hash in hashes {
        write_hash(buf, hash);
    }
}

pub(crate) fn write_framed(buf: &mut Vec<u8>, parts: &[Vec<u8>]) {
    write_varint(buf, parts.len());
    for part in parts {
        write_varint(buf, part.len());
        buf.extend_from_slice(part);
    }
}

pub(crate) fn write_cached_at(buf: &mut Vec<u8>, flags: &mut FlagBuf, value: UnixTimestamp) {
    buf.extend_from_slice(&value.as_secs().to_be_bytes());
    flags.push(8, 4);
}

fn write_opt<T>(
    buf: &mut Vec<u8>,
    flags: &mut FlagBuf,
    value: Option<T>,
    write: impl Fn(&mut Vec<u8>, T),
) {
    match value {
        None => flags.push(0, 1),
        Some(value) => {
            flags.push(1, 1);
            let mut body = Vec::new();
            write(&mut body, value);
            write_varint(buf, body.len());
            buf.extend(body);
        }
    }
}

fn be_u256(bytes: &[u8]) -> RowResult<U256> {
    Ok(U256::from_be_bytes(pad32(bytes)?))
}

fn pad4(bytes: &[u8]) -> RowResult<[u8; 4]> {
    let mut out = [0_u8; 4];
    if bytes.len() > 4 {
        return err("integer length");
    }
    out[4 - bytes.len()..].copy_from_slice(bytes);
    Ok(out)
}

fn pad8(bytes: &[u8]) -> RowResult<[u8; 8]> {
    let mut out = [0_u8; 8];
    if bytes.len() > 8 {
        return err("integer length");
    }
    out[8 - bytes.len()..].copy_from_slice(bytes);
    Ok(out)
}

fn pad16(bytes: &[u8]) -> RowResult<[u8; 16]> {
    let mut out = [0_u8; 16];
    if bytes.len() > 16 {
        return err("integer length");
    }
    out[16 - bytes.len()..].copy_from_slice(bytes);
    Ok(out)
}

fn pad32(bytes: &[u8]) -> RowResult<[u8; 32]> {
    let mut out = [0_u8; 32];
    if bytes.len() > 32 {
        return err("integer length");
    }
    out[32 - bytes.len()..].copy_from_slice(bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::read_varint;

    #[test]
    fn varint_rejects_nonminimal_and_keeps_boundaries() {
        assert_eq!(read_varint(&[0x7F]).unwrap(), (127, &[][..]));
        assert_eq!(read_varint(&[0x80, 0x01]).unwrap(), (128, &[][..]));
        assert_eq!(read_varint(&[0xFF, 0x7F]).unwrap(), (16_383, &[][..]));
        assert_eq!(read_varint(&[0x80, 0x80, 0x01]).unwrap(), (16_384, &[][..]));
        assert!(read_varint(&[0x80, 0x00]).is_err());
        assert!(read_varint(&[0x80]).is_err());
        assert!(
            read_varint(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02]).is_err()
        );
    }
}
