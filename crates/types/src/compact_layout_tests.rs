//! Layout fixtures for `IrysCompact`: `maybe_zero`, enum `u32`/`i32` payloads,
//! and on-disk PoA `u32` / `Option<u32>` encodings.

use crate::{Base64, Compact, H256, IrysCompact, PoaData};

#[derive(Debug, Clone, PartialEq, Eq, IrysCompact)]
struct MaybeZeroWithSentinel {
    #[maybe_zero]
    payload: H256,
    sentinel: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, IrysCompact)]
enum CompactIntEnum {
    Unsigned(u32),
    Signed(i32),
}

fn compact_bytes<T: Compact>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    value.to_compact(&mut buf);
    buf
}

#[test]
fn maybe_zero_omits_zero_payload_and_keeps_the_trailing_sentinel() {
    let zero = MaybeZeroWithSentinel {
        payload: H256::zero(),
        sentinel: 0xab,
    };
    let encoded = compact_bytes(&zero);
    assert_eq!(
        encoded,
        [0x02, 0xab],
        "zero payload must not consume the sentinel"
    );
    let (decoded, rest) = MaybeZeroWithSentinel::from_compact(&encoded, encoded.len());
    assert!(rest.is_empty());
    assert_eq!(decoded, zero);
}

#[test]
fn maybe_zero_writes_nonzero_payload_before_the_sentinel() {
    let value = MaybeZeroWithSentinel {
        payload: H256::repeat_byte(1),
        sentinel: 0xab,
    };
    let encoded = compact_bytes(&value);
    let mut expected = vec![0x03];
    expected.extend_from_slice(&[1_u8; 32]);
    expected.push(0xab);
    assert_eq!(encoded, expected);
    let (decoded, rest) = MaybeZeroWithSentinel::from_compact(&encoded, encoded.len());
    assert!(rest.is_empty());
    assert_eq!(decoded, value);
}

#[test]
fn enum_unsigned_and_signed_payloads_use_the_inline_integer_codec() {
    let cases = [
        (CompactIntEnum::Unsigned(0), vec![0x00, 0x00]),
        (CompactIntEnum::Unsigned(7), vec![0x00, 0x01, 0x07]),
        (
            CompactIntEnum::Unsigned(0x0001_0203),
            vec![0x00, 0x03, 0x01, 0x02, 0x03],
        ),
        (CompactIntEnum::Signed(0), vec![0x01, 0x00]),
        (CompactIntEnum::Signed(7), vec![0x01, 0x01, 0x07]),
        (
            CompactIntEnum::Signed(-1),
            vec![0x01, 0x04, 0xff, 0xff, 0xff, 0xff],
        ),
    ];
    for (value, expected) in cases {
        let encoded = compact_bytes(&value);
        assert_eq!(encoded, expected, "{value:?}");
        let (decoded, rest) = CompactIntEnum::from_compact(&encoded, encoded.len());
        assert!(rest.is_empty(), "{value:?}");
        assert_eq!(decoded, value);
    }
}

fn poa_with_ledger(ledger_id: Option<u32>) -> PoaData {
    PoaData {
        partition_chunk_offset: 0,
        partition_hash: H256::zero(),
        chunk: None,
        ledger_id,
        tx_path: Some(Base64(vec![0xaa])),
        data_path: None,
    }
}

fn poa_expected(flag: u8, ledger_payload: &[u8]) -> Vec<u8> {
    let mut expected = vec![flag];
    expected.extend_from_slice(&[0_u8; 32]);
    expected.extend_from_slice(ledger_payload);
    expected.extend_from_slice(&[0x01, 0xaa]);
    expected
}

#[test]
fn poa_data_compact_pins_absent_zero_and_multibyte_ledger_ids() {
    let cases = [
        (poa_with_ledger(None), poa_expected(0x20, &[])),
        (poa_with_ledger(Some(0)), poa_expected(0x30, &[0x00])),
        (
            poa_with_ledger(Some(0x0001_0203)),
            poa_expected(0x30, &[0x03, 0x01, 0x02, 0x03]),
        ),
    ];
    for (value, expected) in cases {
        let encoded = compact_bytes(&value);
        assert_eq!(encoded, expected, "ledger_id={:?}", value.ledger_id);
        let (decoded, rest) = PoaData::from_compact(&encoded, encoded.len());
        assert!(rest.is_empty(), "ledger_id={:?}", value.ledger_id);
        assert_eq!(decoded, value);
    }
}
