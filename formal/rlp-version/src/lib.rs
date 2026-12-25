//! Bounded RLP checks on the versioned codec used by irys-types.
#[cfg(kani)]
mod proofs {
    use irys_rlp_version::{decode_rlp_version, encode_rlp_version_inner};

    #[kani::proof]
    #[kani::unwind(10)]
    fn arbitrary_framing() {
        let input: [u8; 32] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= input.len());
        let mut buf = &input[..len];
        if let Ok((version, inner)) = decode_rlp_version(&mut buf) {
            // Every canonical list that fits here has a one-byte header.
            assert!(input[0] > 0xc0 && input[0] <= 0xf7);
            let end = 1 + usize::from(input[0] - 0xc0);
            assert!(end <= len);
            assert_eq!(buf.len(), len - end);
            let prefix = if version < 128 { 2 } else { 3 };
            assert!(end >= prefix);
            assert_eq!(inner.len(), 1 + end - prefix);
            assert_eq!(usize::from(inner[0]), 0xc0 + end - prefix);
            let i: usize = kani::any();
            if i < buf.len() {
                assert_eq!(buf[i], input[end + i]);
            }
            if i < end - prefix {
                assert_eq!(inner[i + 1], input[prefix + i]);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn missing_or_truncated_version() {
        assert!(decode_rlp_version(&mut &[0xc0][..]).is_err());
        assert!(decode_rlp_version(&mut &[0xc0, kani::any(), kani::any()][..]).is_err());
        assert!(decode_rlp_version(&mut &[0xc1, 0x81, 0x80][..]).is_err());
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn round_trip_and_adjacent_value() {
        let version: u8 = kani::any();
        let payload = kani::any::<u8>() & 0x7f;
        let mut bytes = [0u8; 5];
        let mut out = &mut bytes[..];
        encode_rlp_version_inner(&mut &[0xc1, payload][..], version, &mut out);
        let len = 5 - out.len();
        assert_eq!(len, if version < 128 { 3 } else { 4 });
        bytes[len] = 0xc0;
        let mut buf = &bytes[..=len];
        let (read, inner) = decode_rlp_version(&mut buf).expect("valid encoded list");
        assert_eq!(read, version);
        assert_eq!(inner.len(), 2);
        assert_eq!(inner[0], 0xc1);
        assert_eq!(inner[1], payload);
        assert_eq!(buf.len(), 1);
        assert_eq!(buf[0], 0xc0);
    }
}
