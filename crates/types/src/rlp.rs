//! Versioned RLP list helpers.
pub use irys_rlp_version::{decode_rlp_version, encode_rlp_version_inner};

/// Prefix an encoded list with its version for [`decode_rlp_version`].
pub fn encode_rlp_version(encoded_inner: Vec<u8>, version: u8, out: &mut dyn bytes::BufMut) {
    encode_rlp_version_inner(&mut &encoded_inner[..], version, out);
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
