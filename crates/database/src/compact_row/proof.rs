//! Grouped ingress proofs.
//!
//! A legacy group is a length-prefixed list. Each declared slice must be
//! consumed. A new group stores one width byte and `count * stride` bytes.

use super::error::{RowResult, err};
use super::io::{Layout, Reader, take_len, write_sig, write_varint};
use irys_types::ingress::{BlockIngressProof, BlockIngressProofV2};
use irys_types::{IngressProofsList, IngressRoot};

pub(crate) fn decode_proof_list(
    bytes: &[u8],
    layout: Layout,
    strict_sig: bool,
) -> RowResult<IngressProofsList> {
    match layout {
        Layout::Legacy => decode_legacy_list(bytes, strict_sig),
        Layout::New => decode_new_list(bytes, strict_sig),
    }
}

pub(crate) fn encode_proof_list(list: &IngressProofsList) -> RowResult<Vec<u8>> {
    let mut buf = Vec::new();
    write_varint(&mut buf, list.0.len());
    for group in &list.0 {
        encode_group(&mut buf, group)?;
    }
    Ok(buf)
}

fn decode_legacy_list(bytes: &[u8], strict_sig: bool) -> RowResult<IngressProofsList> {
    let mut reader = Reader::new(bytes);
    // Each group carries its length byte and at least the inner proof count.
    let groups = reader.framed(2, |group| decode_legacy_group(group, strict_sig))?;
    reader.finish()?;
    Ok(IngressProofsList(groups))
}

fn decode_legacy_group(bytes: &[u8], strict_sig: bool) -> RowResult<Vec<BlockIngressProof>> {
    let mut reader = Reader::new(bytes);
    // Length byte plus the shortest proof: version, flags, signature, and two hashes.
    let proofs = reader.framed(132, |proof| decode_legacy_proof(proof, strict_sig))?;
    reader.finish()?;
    Ok(proofs)
}

fn decode_legacy_proof(bytes: &[u8], strict_sig: bool) -> RowResult<BlockIngressProof> {
    let mut reader = Reader::new(bytes);
    if reader.u8()? != 2 {
        return err("proof version");
    }
    let mut flags = reader.flags(1)?;
    let start_len = take_len(&mut flags, 3, 4)?;
    let end_len = take_len(&mut flags, 3, 4)?;
    flags.expect_clear()?;
    let body = read_proof_body(&mut reader, start_len, end_len, false, strict_sig)?;
    reader.finish()?;
    Ok(BlockIngressProof::V2(body))
}

fn decode_new_list(bytes: &[u8], strict_sig: bool) -> RowResult<IngressProofsList> {
    let mut reader = Reader::new(bytes);
    let count = reader.varint()?;
    // An empty group is a count byte and a width byte.
    if count > reader.remaining() / 2 {
        return err("proof count");
    }
    let mut groups = Vec::with_capacity(count);
    for _ in 0..count {
        groups.push(decode_new_group(&mut reader, strict_sig)?);
    }
    reader.finish()?;
    Ok(IngressProofsList(groups))
}

fn decode_new_group(
    reader: &mut Reader<'_>,
    strict_sig: bool,
) -> RowResult<Vec<BlockIngressProof>> {
    let count = reader.varint()?;
    let width = reader.u8()?;
    let start_width = usize::from(width & 0x07);
    let end_width = usize::from(width >> 3);
    if start_width > 4 || end_width > 4 {
        return err("proof width");
    }
    if count == 0 {
        if start_width != 0 || end_width != 0 {
            return err("proof width");
        }
        return Ok(Vec::new());
    }
    let stride = 1 + 65 + start_width + end_width + 32 + 32;
    let Some(bytes) = count.checked_mul(stride) else {
        return err("proof count");
    };
    if bytes > reader.remaining() {
        return err("proof count");
    }
    let mut max_start = 0_usize;
    let mut max_end = 0_usize;
    let mut proofs = Vec::with_capacity(count);
    for _ in 0..count {
        if reader.u8()? != 2 {
            return err("proof version");
        }
        let body = read_proof_body(reader, start_width, end_width, true, strict_sig)?;
        max_start = max_start.max(minimal_u32(body.chunk_start));
        max_end = max_end.max(minimal_u32(body.chunk_end));
        proofs.push(BlockIngressProof::V2(body));
    }
    if max_start != start_width || max_end != end_width {
        return err("proof width");
    }
    Ok(proofs)
}

fn read_proof_body(
    reader: &mut Reader<'_>,
    start_len: usize,
    end_len: usize,
    padded: bool,
    strict_sig: bool,
) -> RowResult<BlockIngressProofV2> {
    let signature = reader.sig(strict_sig)?;
    let chunk_start = if padded {
        read_padded_u32(reader, start_len)?
    } else {
        reader.u32_len(start_len, false)?
    };
    let chunk_end = if padded {
        read_padded_u32(reader, end_len)?
    } else {
        reader.u32_len(end_len, false)?
    };
    let ingress_root = IngressRoot(reader.hash()?);
    let anchor = reader.hash()?;
    Ok(BlockIngressProofV2 {
        signature,
        chunk_start,
        chunk_end,
        ingress_root,
        anchor,
    })
}

fn read_padded_u32(reader: &mut Reader<'_>, width: usize) -> RowResult<u32> {
    if width > 4 {
        return err("proof width");
    }
    let bytes = reader.take(width)?;
    let mut be = [0_u8; 4];
    be[4 - width..].copy_from_slice(bytes);
    Ok(u32::from_be_bytes(be))
}

fn encode_group(buf: &mut Vec<u8>, proofs: &[BlockIngressProof]) -> RowResult<()> {
    let start_width = proofs
        .iter()
        .map(|proof| minimal_u32(proof.chunk_start))
        .max()
        .unwrap_or(0);
    let end_width = proofs
        .iter()
        .map(|proof| minimal_u32(proof.chunk_end))
        .max()
        .unwrap_or(0);
    if start_width > 4 || end_width > 4 {
        return err("proof width");
    }
    write_varint(buf, proofs.len());
    let start_byte = u8::try_from(start_width).expect("start width");
    let end_byte = u8::try_from(end_width).expect("end width");
    buf.push(start_byte | (end_byte << 3));
    for proof in proofs {
        let BlockIngressProof::V2(body) = proof;
        buf.push(2);
        write_sig(buf, &body.signature)?;
        write_padded_u32(buf, body.chunk_start, start_width);
        write_padded_u32(buf, body.chunk_end, end_width);
        buf.extend_from_slice(&body.ingress_root.0.0);
        buf.extend_from_slice(&body.anchor.0);
    }
    Ok(())
}

fn write_padded_u32(buf: &mut Vec<u8>, value: u32, width: usize) {
    let be = value.to_be_bytes();
    buf.extend_from_slice(&be[4 - width..]);
}

fn minimal_u32(value: u32) -> usize {
    super::io::minimal_len(&value.to_be_bytes())
}
