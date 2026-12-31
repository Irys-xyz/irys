//! RLP list framing with a leading version byte.
#![forbid(unsafe_code)]

use alloy_rlp::{Decodable as _, Encodable as _, Error, Header};
use bytes::BufMut;

/// Consume one versioned list and reconstruct its unversioned encoding.
///
/// # Errors
/// Returns an RLP error for a malformed header or a missing or invalid version.
/// The caller decodes the remaining list elements.
pub fn decode_rlp_version(buf: &mut &[u8]) -> alloy_rlp::Result<(u8, Vec<u8>)> {
    let header = Header::decode(buf)?;
    if !header.list {
        return Err(Error::UnexpectedString);
    }

    // An absent or truncated version must never borrow bytes from the next item.
    let (mut payload, tail) = buf
        .split_at_checked(header.payload_length)
        .ok_or(Error::InputTooShort)?;
    let version = u8::decode(&mut payload)?;
    let inner = Header {
        list: true,
        payload_length: payload.len(),
    };
    let mut encoded = Vec::with_capacity(inner.length_with_payload());
    inner.encode(&mut encoded);
    encoded.extend_from_slice(payload);
    *buf = tail;
    Ok((version, encoded))
}

/// Prepend a version to a trusted encoded list, leaving the input at its payload.
///
/// # Panics
/// The input must contain a complete header from the inner encoder and the
/// output buffer must have room for the versioned list.
pub fn encode_rlp_version_inner(encoded_inner: &mut &[u8], version: u8, out: &mut dyn BufMut) {
    let mut header =
        Header::decode(encoded_inner).expect("the inner encoder produced a valid RLP header");
    // Versions above 127 take two bytes including their string prefix.
    header.payload_length += version.length();
    header.encode(out);
    version.encode(out);
    out.put_slice(encoded_inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_across_list_header_boundaries() -> alloy_rlp::Result<()> {
        for len in [0, 53, 54, 55, 56, 254, 255, 256] {
            let inner = alloy_rlp::encode(vec![1_u64; len]);
            for version in [0, 127, 128, 255] {
                let mut encoded = Vec::new();
                encode_rlp_version_inner(&mut &inner[..], version, &mut encoded);
                encoded.push(0xc0);
                let mut buf = encoded.as_slice();
                let (read, restored) = decode_rlp_version(&mut buf)?;
                assert_eq!(read, version);
                assert_eq!(restored, inner);
                assert_eq!(buf, [0xc0]);
            }
        }
        Ok(())
    }
}
