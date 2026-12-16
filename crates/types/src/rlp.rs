use bytes::{Buf as _, BufMut as _};

/// Decodes the top level header, extracts the version, and re-encodes the expected inner header to the returned vec.
pub fn decode_rlp_version(buf: &mut &[u8]) -> alloy_rlp::Result<(u8, Vec<u8>)> {
    if buf.is_empty() {
        return Err(alloy_rlp::Error::InputTooShort);
    }
    // decode outer header
    let alloy_rlp::Header {
        list,
        payload_length,
    } = alloy_rlp::Header::decode(buf)?;

    // validate outer header
    if !list {
        return Err(alloy_rlp::Error::UnexpectedString);
    }
    // An empty list has no version. Reject it before the version decode, which
    // would otherwise read bytes that follow the list.
    if payload_length == 0 || buf.len() < payload_length {
        return Err(alloy_rlp::Error::InputTooShort);
    }
    // decode version from inside the list payload only
    let mut list_payload = &buf[..payload_length];
    let version: u8 = alloy_rlp::Decodable::decode(&mut list_payload)?;
    // A version of 128 or more encodes in two bytes, so use the consumed length.
    let inner_payload_length = list_payload.len();
    buf.advance(payload_length - inner_payload_length);

    // encode the inner header
    // validation will happen in the decode methods for the txs
    let header = alloy_rlp::Header {
        list,
        payload_length: inner_payload_length,
    };

    let mut tmp = Vec::with_capacity(header.length_with_payload());
    header.encode(&mut tmp);
    // TODO: figure out how to remove this copy - we can't overwrite the now-defunct external header as the slice isn't &mut &mut [u8] (unless we're cheeky and use unsafe)
    // maybe some type that lets us create a modified "view" over the original data?

    // Copy only this value's internal payload. `buf` can also contain the next
    // RLP value, which must stay outside the reconstructed inner list.
    tmp.put_slice(&buf[..inner_payload_length]);

    // advance the inner buf by the bytes we're meant to be reading
    buf.advance(inner_payload_length);

    Ok((version, tmp))
}

/// Encodes an extra version element into an existing RLP message, re-writing the header to include it. YOU MUST USE decode_rlp_version FOR DECODING
pub fn encode_rlp_version(encoded_inner: Vec<u8>, version: u8, out: &mut dyn bytes::BufMut) {
    encode_rlp_version_inner(&mut &encoded_inner[..], version, out);
}

/// inner version that uses &mut &[u8]
/// outer version is for convenience.
/// Encodes an extra version element into an existing RLP message, re-writing the header to include it. YOU MUST USE decode_rlp_version FOR DECODING
pub fn encode_rlp_version_inner(
    encoded_inner: &mut &[u8],
    version: u8,
    out: &mut dyn bytes::BufMut,
) {
    // decode the inner header and re-write it so we include the version
    let alloy_rlp::Header {
        list,
        payload_length,
        // decode advances the slice view past the inner header
    } = alloy_rlp::Header::decode(encoded_inner)
        // inner header is from trusted encode code
        .expect("Should be able to decode inner RLP header");

    // A version of 128 or more encodes in two bytes, not one.
    let payload_length = alloy_rlp::Encodable::length(&version) + payload_length;

    alloy_rlp::Header {
        list,
        payload_length,
    }
    .encode(out);
    // encode version, then the remaining inner payload
    alloy_rlp::Encodable::encode(&version, out);
    // only encode the remaining buf, minus the inner header
    out.put_slice(encoded_inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inner() -> Vec<u8> {
        alloy_rlp::encode(vec![1_u64, 2, 300])
    }

    /// The encoding before versions of 128 or more were supported: the list
    /// header counts one byte for the version.
    fn one_byte_version_encoding(inner: &[u8], version: u8) -> Vec<u8> {
        let mut payload = inner;
        let header = alloy_rlp::Header::decode(&mut payload).unwrap();
        let mut out = Vec::new();
        alloy_rlp::Header {
            list: header.list,
            payload_length: header.payload_length + 1,
        }
        .encode(&mut out);
        alloy_rlp::Encodable::encode(&version, &mut out);
        out.extend_from_slice(payload);
        out
    }

    #[rstest::rstest]
    #[case(0)]
    #[case(1)]
    #[case(127)]
    #[case(128)]
    #[case(255)]
    fn version_round_trips(#[case] version: u8) {
        let inner = inner();
        let mut encoded = Vec::new();
        encode_rlp_version(inner.clone(), version, &mut encoded);

        // The outer header must count every payload byte.
        let mut outer = &encoded[..];
        let header = alloy_rlp::Header::decode(&mut outer).unwrap();
        assert_eq!(header.payload_length, outer.len());

        let mut buf = &encoded[..];
        let (decoded_version, decoded_inner) = decode_rlp_version(&mut buf).unwrap();
        assert_eq!(decoded_version, version);
        assert_eq!(decoded_inner, inner);
        assert!(buf.is_empty());
    }

    #[rstest::rstest]
    #[case(0)]
    #[case(1)]
    #[case(127)]
    fn versions_below_128_keep_their_bytes(#[case] version: u8) {
        let inner = inner();
        let mut encoded = Vec::new();
        encode_rlp_version(inner.clone(), version, &mut encoded);
        assert_eq!(encoded, one_byte_version_encoding(&inner, version));
    }

    #[rstest::rstest]
    #[case::empty_list(vec![0xc0])]
    #[case::empty_list_then_bytes(vec![0xc0, 0x01, 0x02])]
    #[case::list_shorter_than_two_byte_version(vec![0xc1, 0x81, 0x80])]
    fn decode_rejects_a_list_without_a_whole_version(#[case] bytes: Vec<u8>) {
        assert!(decode_rlp_version(&mut &bytes[..]).is_err());
    }

    fn decode_adjacent_values(count: u8) {
        let values: Vec<_> = (0..count)
            .map(|value| {
                let version = value + 1;
                let inner = alloy_rlp::encode(vec![u64::from(value), u64::from(value) + 300]);
                let mut encoded = Vec::new();
                encode_rlp_version(inner.clone(), version, &mut encoded);
                (version, inner, encoded)
            })
            .collect();
        let encoded: Vec<u8> = values
            .iter()
            .flat_map(|(_, _, encoded)| encoded.iter().copied())
            .collect();
        let mut remaining = encoded.len();
        let mut buf = &encoded[..];

        for (expected_version, expected_inner, encoded_value) in values {
            let (version, inner) = decode_rlp_version(&mut buf).expect("decode versioned value");
            assert_eq!(version, expected_version);
            assert_eq!(inner, expected_inner);
            remaining -= encoded_value.len();
            assert_eq!(buf.len(), remaining, "decoder consumed exactly one value");
        }
        assert!(buf.is_empty());
    }

    #[test]
    fn decodes_two_adjacent_versioned_values() {
        decode_adjacent_values(2);
    }

    #[test]
    fn decodes_three_adjacent_versioned_values() {
        decode_adjacent_values(3);
    }
}
