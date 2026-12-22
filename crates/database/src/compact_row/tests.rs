//! The frozen file is the legacy oracle. These tests do not rebuild it.

use super::error::{RowError, RowResult};
use super::io::Layout;
use super::proof::{decode_proof_list, encode_proof_list};
use super::{
    DecodedBlock, DecodedCommitment, DecodedDataTx, bind_block, bind_commitment, bind_data_tx,
    decode_block, decode_cache, decode_commitment, decode_data_tx, encode_block, encode_cache,
    encode_commitment, encode_data_tx, legacy_header_has_ingress_proofs,
};
use crate::legacy_row_fixtures::{
    cache_row, data_tx, frozen_rows, hash32, header_with_proofs, legacy_block_cases,
    legacy_cache_cases, legacy_commitment_cases, legacy_data_tx_cases, one_block_proof,
};
use crate::row_value::{CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};
use irys_types::{
    BoundedFee, CommitmentTransaction, CommitmentTransactionMetadata, DataTransactionHeader,
    DataTransactionMetadata, H256, H256List, IngressProofsList, IrysBlockHeader, IrysBlockHeaderV1,
    SystemTransactionLedger,
};
use reth_codecs::Compact;
use reth_db_api::DatabaseError;
use reth_db_api::table::{Compress, Decompress};
use std::collections::HashMap;

fn rows() -> HashMap<&'static str, Vec<u8>> {
    frozen_rows()
}

fn row<'a>(rows: &'a HashMap<&'static str, Vec<u8>>, name: &str) -> &'a [u8] {
    rows.get(name).unwrap_or_else(|| panic!("missing {name}"))
}

fn to_compact_bytes<T: Compact>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = Compact::to_compact(value, &mut buf);
    buf
}

fn header_has_non_empty_proofs(header: &IrysBlockHeader) -> bool {
    header
        .data_ledgers
        .iter()
        .any(|l| l.proofs.as_ref().is_some_and(|p| !p.0.is_empty()))
}

/// Unified test adapter across the three keyed consensus row types (block, data tx, commitment).
trait KeyedRow: Clone + Sized {
    type Decoded;
    type Wrapper: Clone + Compress<Compressed = Vec<u8>> + Decompress;

    fn selector(&self) -> u8;
    fn id(&self) -> H256;
    fn with_id(&self, id: H256) -> Self;
    fn eq_row(&self, other: &Self) -> bool;
    fn encode(&self) -> Vec<u8>;
    fn decode(bytes: &[u8]) -> RowResult<Self::Decoded>;
    fn stored_key(d: &Self::Decoded) -> Option<H256>;
    fn decoded_val(d: &Self::Decoded) -> &Self;
    fn bind(d: Self::Decoded, key: H256) -> RowResult<Self>;
    fn wrap_for_key(self, key: H256) -> Result<Self::Wrapper, DatabaseError>;
    fn unwrap_with_key(w: Self::Wrapper, key: H256) -> Result<Self, DatabaseError>;
    fn to_legacy_bytes(&self) -> Vec<u8>;
    fn assert_default_metadata(&self) {}
    fn check_extra_new(&self, _bytes: &[u8]) {}
    fn check_extra_legacy(&self, _legacy: &[u8]) {}
    fn check_extra_consistent(_bytes: &[u8], _res: &RowResult<Self::Decoded>) {}
}

macro_rules! impl_keyed_row {
    (
        $ty:ty, $dec:ty, $wrap:ty,
        selector: |$s_sel:ident| $sel:expr,
        id: |$s_id:ident| $id:expr,
        set_id: |$s_set:ident, $k_set:ident| $set_id:expr,
        eq: |$a:ident, $b:ident| $eq:expr,
        encode: $enc:ident, decode: $decfn:ident, bind: $bind:ident,
        stored: $stored_field:ident, val: $val_field:ident,
        extra: { $($extra:tt)* }
    ) => {
        impl KeyedRow for $ty {
            type Decoded = $dec;
            type Wrapper = $wrap;
            fn selector(&self) -> u8 { let $s_sel = self; $sel }
            fn id(&self) -> H256 { let $s_id = self; $id }
            fn with_id(&self, $k_set: H256) -> Self { let mut $s_set = self.clone(); $set_id; $s_set }
            fn eq_row(&self, other: &Self) -> bool { let ($a, $b) = (self, other); $eq }
            fn encode(&self) -> Vec<u8> { $enc(self) }
            fn decode(bytes: &[u8]) -> RowResult<Self::Decoded> { $decfn(bytes) }
            fn stored_key(d: &Self::Decoded) -> Option<H256> { d.$stored_field }
            fn decoded_val(d: &Self::Decoded) -> &Self { &d.$val_field }
            fn bind(d: Self::Decoded, key: H256) -> RowResult<Self> { $bind(d, key) }
            fn wrap_for_key(self, key: H256) -> Result<Self::Wrapper, DatabaseError> { <$wrap>::for_key(self, key) }
            fn unwrap_with_key(w: Self::Wrapper, key: H256) -> Result<Self, DatabaseError> { w.into_value(key) }
            fn to_legacy_bytes(&self) -> Vec<u8> { to_compact_bytes(self) }
            $($extra)*
        }
    };
}

impl_keyed_row!(
    IrysBlockHeader, DecodedBlock, CompactIrysBlockHeader,
    selector: |s| match s { Self::V1(_) => 0x81, Self::V2(_) => 0x82 },
    id: |s| s.block_hash,
    set_id: |s, k| s.block_hash = k,
    eq: |a, b| a == b,
    encode: encode_block, decode: decode_block, bind: bind_block,
    stored: stored_hash, val: header,
    extra: {
        fn check_extra_new(&self, bytes: &[u8]) {
            // New-layout headers are always rejected by the legacy ingress-proof probe.
            assert_eq!(legacy_header_has_ingress_proofs(bytes), Err(RowError { reason: "bad selector" }));
        }
        fn check_extra_legacy(&self, legacy: &[u8]) {
            let expected = match self {
                Self::V1(_) => Ok(header_has_non_empty_proofs(self)),
                Self::V2(_) => Err(RowError { reason: "bad selector" }),
            };
            assert_eq!(legacy_header_has_ingress_proofs(legacy), expected);
        }
        fn check_extra_consistent(bytes: &[u8], res: &RowResult<Self::Decoded>) {
            let probe = legacy_header_has_ingress_proofs(bytes);
            if bytes.first().copied() != Some(0x01) {
                assert!(probe.is_err());
            }
            if let Ok(d) = res && d.stored_hash.is_some() {
                let expected = match d.header {
                    Self::V1(_) => Ok(header_has_non_empty_proofs(&d.header)),
                    Self::V2(_) => Err(RowError { reason: "bad selector" }),
                };
                assert_eq!(probe, expected);
            }
        }
    }
);

impl_keyed_row!(
    DataTransactionHeader, DecodedDataTx, CompactTxHeader,
    selector: |_s| 0x81,
    id: |s| s.id,
    set_id: |s, k| s.id = k,
    eq: |a, b| a.eq_tx(b),
    encode: encode_data_tx, decode: decode_data_tx, bind: bind_data_tx,
    stored: stored_id, val: tx,
    extra: {
        fn assert_default_metadata(&self) {
            assert_eq!(self.metadata(), &DataTransactionMetadata::new());
        }
    }
);

impl_keyed_row!(
    CommitmentTransaction, DecodedCommitment, CompactCommitment,
    selector: |s| match s { Self::V1(_) => 0x81, Self::V2(_) => 0x82 },
    id: |s| s.id(),
    set_id: |s, k| s.set_id(k),
    eq: |a, b| a == b,
    encode: encode_commitment, decode: decode_commitment, bind: bind_commitment,
    stored: stored_id, val: tx,
    extra: {
        fn assert_default_metadata(&self) {
            let meta = match self { Self::V1(w) => w.metadata, Self::V2(w) => w.metadata };
            assert_eq!(meta, CommitmentTransactionMetadata::new());
        }
    }
);

fn assert_legacy_keyed_row<R: KeyedRow>(
    rows: &HashMap<&'static str, Vec<u8>>,
    name: &str,
    expected: R,
    check_mismatch: bool,
) {
    let bytes = row(rows, name);
    let decoded = R::decode(bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(R::stored_key(&decoded), Some(expected.id()), "{name}");
    assert!(R::decoded_val(&decoded).eq_row(&expected), "{name}");
    R::decoded_val(&decoded).assert_default_metadata();
    let bound = R::bind(R::decode(bytes).expect(name), expected.id()).expect(name);
    assert!(bound.eq_row(&expected), "{name}");
    bound.assert_default_metadata();
    if check_mismatch {
        assert_eq!(
            R::bind(R::decode(bytes).expect(name), hash32(0x01))
                .err()
                .expect(name)
                .reason,
            "id mismatch"
        );
    }
}

fn assert_new_keyed_row<R: KeyedRow>(value: &R, legacy_len: Option<usize>) {
    let bytes = value.encode();
    assert_eq!(bytes[0], value.selector());
    if let Some(len) = legacy_len {
        assert!(bytes.len() < len, "{} >= {len}", bytes.len());
    }
    let decoded = R::decode(&bytes).expect("decode new");
    assert_eq!(
        (R::stored_key(&decoded), R::decoded_val(&decoded).id()),
        (None, H256::zero())
    );
    let bound = R::bind(R::decode(&bytes).expect("decode"), value.id()).expect("bind");
    assert!(bound.eq_row(value));
    bound.assert_default_metadata();
    assert_eq!(
        R::bind(R::decode(&bytes).expect("decode"), H256::zero())
            .expect("zero")
            .id(),
        H256::zero()
    );
    assert_eq!(bound.encode(), bytes);
}

#[test]
fn compact_db_legacy_rows_decode_to_frozen_objects() {
    let rows = rows();
    for (name, expected) in legacy_block_cases() {
        assert_legacy_keyed_row(&rows, name, expected, true);
    }
    for (name, expected) in legacy_data_tx_cases() {
        assert_legacy_keyed_row(&rows, name, expected, false);
    }
    assert!(decode_data_tx(row(&rows, "data_tx_mainnet_prefix_hash")).is_err());
    for (name, expected) in legacy_commitment_cases() {
        assert_legacy_keyed_row(&rows, name, expected, false);
    }
    for (name, expected) in legacy_cache_cases() {
        let bytes = row(&rows, name);
        assert_eq!(bytes[1], 0x01, "{name}");
        assert_eq!(decode_cache(bytes).expect(name), expected, "{name}");
    }
    assert!(decode_proof_list(row(&rows, "flat_ingress_list"), Layout::Legacy).is_err());
    assert_eq!(
        decode_proof_list(row(&rows, "flat_ingress_empty"), Layout::Legacy).expect("empty"),
        IngressProofsList(vec![])
    );
}

#[test]
fn compact_db_new_rows_round_trip_and_are_shorter() {
    let rows = rows();
    for (name, mut header) in legacy_block_cases() {
        if let IrysBlockHeader::V2(inner) = &mut header {
            for dl in &mut inner.data_ledgers {
                dl.block_chunks = Some(0);
            }
        }
        assert_new_keyed_row(&header, Some(row(&rows, name).len()));
    }
    for (name, tx) in legacy_data_tx_cases() {
        assert_new_keyed_row(&tx, Some(row(&rows, name).len()));
    }
    for (name, tx) in legacy_commitment_cases() {
        assert_new_keyed_row(&tx, Some(row(&rows, name).len()));
    }
    let cache = cache_row(Some(99));
    let cache_bytes = encode_cache(&cache);
    assert_eq!(cache_bytes[1] & 0x80, 0x80);
    assert!(cache_bytes.len() < row(&rows, "cache_with_expiry").len());
    let decoded = decode_cache(&cache_bytes).expect("decode");
    assert_eq!(
        (decoded.clone(), encode_cache(&decoded)),
        (cache, cache_bytes)
    );
}

#[test]
fn compact_db_edge_cases_selectors_proofs_and_hash_lists() {
    let header = encode_block(&IrysBlockHeader::default());
    for bad in [0x00_u8, 0x03, 0x7F, 0x83, 0xFF] {
        let mut bytes = header.clone();
        bytes[0] = bad;
        assert!(decode_block(&bytes).is_err(), "{bad:#x}");
    }
    assert!(decode_block(&header[..header.len() - 1]).is_err());
    let mut trailing = header.clone();
    trailing.push(0);
    assert_eq!(
        decode_block(&trailing).expect_err("trail").reason,
        "trailing bytes"
    );

    // Selector, six flag bytes, then the 65-byte signature. Byte 64 is `v`.
    let mut parity = header;
    parity[1 + 6 + 64] = 2;
    assert_eq!(
        decode_block(&parity).expect_err("parity").reason,
        "signature parity"
    );

    let mut tx = encode_data_tx(&data_tx(None, BoundedFee::from_u64(8)));
    for bad in [0x02_u8, 0x82] {
        tx[0] = bad;
        assert!(decode_data_tx(&tx).is_err());
    }
    assert!(decode_proof_list(&[0x01_u8, 0x00, 0x01], Layout::New).is_err());

    // New hash list keeps a length-sized first byte (0x20) intact.
    let hash_header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
        system_ledgers: vec![SystemTransactionLedger {
            ledger_id: 0,
            tx_ids: H256List(vec![H256([0x20; 32])]),
        }],
        ..Default::default()
    });
    let hash_bytes = encode_block(&hash_header);
    assert_eq!(
        decode_block(&hash_bytes)
            .expect("decode")
            .header
            .system_ledgers[0]
            .tx_ids
            .0,
        vec![H256([0x20; 32])]
    );
    assert!(hash_bytes.windows(32).any(|w| w == [0x20; 32]));

    // Mixed-width proof group round-trips cleanly.
    let mut wide = one_block_proof();
    (wide.chunk_start, wide.chunk_end) = (300, 4);
    let list = IngressProofsList(vec![vec![one_block_proof(), wide]]);
    let list_bytes = encode_proof_list(&list);
    let decoded = decode_proof_list(&list_bytes, Layout::New).expect("decode");
    assert_eq!(
        (decoded.clone(), encode_proof_list(&decoded)),
        (list, list_bytes)
    );

    // None, empty list, and single empty group encode to distinct byte sequences.
    let none = encode_block(&header_with_proofs(None));
    let empty = encode_block(&header_with_proofs(Some(IngressProofsList(vec![]))));
    let group = encode_block(&header_with_proofs(Some(IngressProofsList(vec![vec![]]))));
    assert!(none != empty && empty != group && none != group);

    // V8 data ledger `block_chunks` round-trips for V2 Some(0), small, and u64::MAX,
    // while V2 None and V1 Some(_) are rejected by `decode_block`.
    let make_v2_with_block_chunks = |block_chunks: Option<u64>| {
        let mut h = header_with_proofs(None);
        h.data_ledgers[0].block_chunks = block_chunks;
        IrysBlockHeader::V2(match h {
            IrysBlockHeader::V1(inner) | IrysBlockHeader::V2(inner) => inner,
        })
    };
    let v2_none_bytes = encode_block(&make_v2_with_block_chunks(None));
    assert_eq!(
        decode_block(&v2_none_bytes).expect_err("v2 none").reason,
        "v2 block_chunks"
    );
    let mut v1_some = header_with_proofs(None);
    v1_some.data_ledgers[0].block_chunks = Some(0);
    let v1_some_bytes = encode_block(&v1_some);
    assert_eq!(
        decode_block(&v1_some_bytes).expect_err("v1 some").reason,
        "v1 block_chunks"
    );
    let mut encoded_rows = Vec::new();
    for bc in [Some(0), Some(42), Some(u64::MAX)] {
        let header = make_v2_with_block_chunks(bc);
        let bytes = encode_block(&header);
        let bound =
            bind_block(decode_block(&bytes).expect("decode"), header.block_hash).expect("bind");
        assert_eq!(bound, header, "block_chunks={bc:?}");
        assert_eq!(bound.data_ledgers[0].block_chunks, bc);
        assert_eq!(encode_block(&bound), bytes);
        encoded_rows.push(bytes);
    }
    assert_ne!(v2_none_bytes, encoded_rows[0], "None != Some(0)");
}

#[test]
fn impossible_list_counts_and_proof_frame_boundaries_are_rejected() {
    use super::io::Reader;
    use super::ledger::{decode_data_ledgers, decode_system_ledgers};

    let mut inner_proofs = vec![1_u8, 11, 2];
    inner_proofs.extend(std::iter::repeat_n(0, 10));
    let cases: [(&str, RowResult<()>, &str); 5] = [
        (
            "groups",
            decode_proof_list(&[3, 0, 0, 0], Layout::Legacy).map(|_| ()),
            "list count",
        ),
        (
            "proofs",
            decode_proof_list(&inner_proofs, Layout::Legacy).map(|_| ()),
            "list count",
        ),
        (
            "new groups",
            decode_proof_list(&[2, 0, 0, 0], Layout::New).map(|_| ()),
            "proof count",
        ),
        (
            "ledgers",
            decode_data_ledgers(&mut Reader::new(&[2; 11]), Layout::Legacy, false).map(|_| ()),
            "list count",
        ),
        (
            "system",
            decode_system_ledgers(&mut Reader::new(&[4, 0, 0, 0, 0]), Layout::Legacy).map(|_| ()),
            "list count",
        ),
    ];
    for (label, res, expected) in cases {
        assert_eq!(res.expect_err(label).reason, expected, "{label}");
    }

    // One declared proof and 132 bytes left cannot hold a proof (count error before proof decode);
    // a 133-byte frame still decodes.
    let legacy_group_list = |proof_count: u8, body: &[u8]| {
        let mut group = vec![proof_count];
        group.extend_from_slice(body);
        let mut list = vec![1_u8];
        super::io::write_varint(&mut list, group.len());
        list.extend(group);
        list
    };
    assert_eq!(
        decode_proof_list(&legacy_group_list(1, &[0_u8; 132]), Layout::Legacy)
            .expect_err("132")
            .reason,
        "list count"
    );

    let mut payload = vec![2_u8, 0];
    payload.extend(std::iter::repeat_n(0, 65 + 32 + 32));
    assert_eq!(payload.len(), 131);
    let mut frame = Vec::new();
    super::io::write_varint(&mut frame, payload.len());
    assert_eq!(frame, vec![0x83, 0x01]);
    frame.extend(payload);
    assert_eq!(frame.len(), 133);
    let list =
        decode_proof_list(&legacy_group_list(1, &frame), Layout::Legacy).expect("133-byte frame");
    assert_eq!((list.0.len(), list.0[0].len()), (1, 1));
}

#[test]
fn legacy_rows_reject_signature_parity_above_one() {
    let rows = rows();
    // `r = 0x11`, `s = 0x22`, both little-endian. The next byte is the parity.
    let mut pattern = [0_u8; 64];
    (pattern[0], pattern[32]) = (0x11, 0x22);

    let legacy_err = |name: &str, bytes: &[u8]| -> Option<&'static str> {
        match name {
            "header_v1_ordinary" | "header_v1_proofs_one" => decode_block(bytes).err(),
            "data_tx_perm_absent" => decode_data_tx(bytes).err(),
            "commitment_v1_stake" | "commitment_v2_stake" => decode_commitment(bytes).err(),
            other => panic!("unknown row {other}"),
        }
        .map(|e| e.reason)
    };

    // Ordinary header: block signature, then one proof signature.
    // Proof-only header: the block signature is zeros, so the match is the proof.
    for (name, sigs) in [
        ("header_v1_ordinary", 2_usize),
        ("header_v1_proofs_one", 1),
        ("data_tx_perm_absent", 1),
        ("commitment_v1_stake", 1),
        ("commitment_v2_stake", 1),
    ] {
        let bytes = row(&rows, name);
        let indexes: Vec<_> = bytes
            .windows(64)
            .enumerate()
            .filter(|(_, w)| *w == pattern)
            .map(|(s, _)| s + 64)
            .filter(|&i| i < bytes.len())
            .collect();
        assert_eq!(indexes.len(), sigs, "{name}");
        for (nth, index) in indexes.into_iter().enumerate() {
            let mut odd = bytes.to_vec();
            odd[index] = 1;
            assert!(
                legacy_err(name, &odd).is_none(),
                "{name} sig {nth} keeps parity 1"
            );
            for parity in [2_u8, 35] {
                let mut broken = bytes.to_vec();
                broken[index] = parity;
                assert_eq!(
                    legacy_err(name, &broken),
                    Some("signature parity"),
                    "{name} sig {nth} parity {parity}"
                );
            }
        }
    }
}

mod prop_tests {
    use super::super::error::RowError;
    use super::super::io::Layout;
    use super::super::proof::{decode_proof_list, encode_proof_list};
    use super::super::{
        decode_block, decode_cache, decode_commitment, decode_data_tx, encode_block, encode_cache,
        encode_commitment, encode_data_tx, legacy_header_has_ingress_proofs,
    };
    use super::{KeyedRow, to_compact_bytes};
    use crate::db_cache::CachedDataRoot;
    use crate::legacy_row_fixtures::{
        cache_row, commitment_v1, commitment_v2, data_tx, hash32, ordinary_body,
    };
    use alloy_primitives::B256;
    use arbitrary::{Arbitrary as _, Unstructured};
    use irys_types::ingress::{BlockIngressProof, BlockIngressProofV2};
    use irys_types::{
        Base64, BoundedFee, CommitmentTransaction, CommitmentTransactionMetadata,
        CommitmentTransactionV1, CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2,
        CommitmentV1WithMetadata, CommitmentV2WithMetadata, DataRoot, DataTransactionHeader,
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionLedger,
        DataTransactionMetadata, H256, H256List, IngressProofsList, IngressRoot, IrysAddress,
        IrysBlockHeader, IrysBlockHeaderV1, IrysSignature, IrysTokenPrice, PoaData, Signature,
        SystemTransactionLedger, U256, UnixTimestamp, UnixTimestampMs, VDFLimiterInfo,
    };
    use proptest::prelude::*;
    use rand::rngs::SmallRng;
    use rand::{RngCore as _, SeedableRng as _};
    use reth_db_api::table::{Compress as _, Decompress as _};

    fn verify_keyed_roundtrip<R: KeyedRow>(row: &R, alt_key: H256) {
        let bytes = row.encode();
        assert_eq!(bytes[0], row.selector());

        let decoded = R::decode(&bytes).expect("decode new");
        assert_eq!(
            (R::stored_key(&decoded), R::decoded_val(&decoded).id()),
            (None, H256::zero())
        );
        R::decoded_val(&decoded).assert_default_metadata();

        let bound = R::bind(decoded, row.id()).expect("bind original key");
        assert!(bound.eq_row(row));
        bound.assert_default_metadata();
        assert_eq!(bound.encode(), bytes);

        let alt = R::bind(R::decode(&bytes).expect("decode"), alt_key).expect("bind alt key");
        let expected_alt = row.with_id(alt_key);
        assert!(alt.eq_row(&expected_alt));
        alt.assert_default_metadata();
        // The row key is not stored, so re-encoding with a different key is byte-identical.
        assert_eq!(alt.encode(), bytes);
        assert_eq!(
            R::bind(R::decode(&bytes).expect("decode"), H256::zero())
                .expect("zero")
                .id(),
            H256::zero()
        );
        row.check_extra_new(&bytes);

        // Table wrapper Compress/Decompress round-trip.
        let wrapped = R::wrap_for_key(row.clone(), row.id()).expect("for_key");
        if alt_key != row.id() {
            assert!(R::wrap_for_key(row.clone(), alt_key).is_err());
        }
        let compressed = wrapped.compress();
        assert_eq!(compressed, bytes);
        let decompressed = R::Wrapper::decompress(&compressed).expect("decompress");
        let restored = R::unwrap_with_key(decompressed.clone(), row.id()).expect("into_value");
        assert!(restored.eq_row(row));
        restored.assert_default_metadata();
        assert!(
            R::unwrap_with_key(decompressed, alt_key)
                .expect("alt")
                .eq_row(&expected_alt)
        );

        // Legacy Compact format round-trip and key binding check.
        let legacy = row.to_legacy_bytes();
        assert_eq!(legacy[0], row.selector() & 0x7F);
        let legacy_decoded = R::decode(&legacy).expect("decode legacy");
        assert_eq!(R::stored_key(&legacy_decoded), Some(row.id()));
        assert!(R::decoded_val(&legacy_decoded).eq_row(row));
        R::decoded_val(&legacy_decoded).assert_default_metadata();
        assert!(
            R::bind(legacy_decoded, row.id())
                .expect("bind legacy")
                .eq_row(row)
        );
        if alt_key != row.id() {
            assert_eq!(
                R::bind(R::decode(&legacy).expect("decode legacy"), alt_key).err(),
                Some(RowError {
                    reason: "id mismatch"
                })
            );
        }
        row.check_extra_legacy(&legacy);

        let legacy_wrapper = R::Wrapper::decompress(&legacy).expect("decompress legacy");
        assert!(
            R::unwrap_with_key(legacy_wrapper.clone(), row.id())
                .expect("bind legacy wrapper")
                .eq_row(row)
        );
        if alt_key != row.id() {
            assert!(R::unwrap_with_key(legacy_wrapper, alt_key).is_err());
        }
    }

    fn verify_cache_roundtrip(row: &CachedDataRoot) {
        let bytes = encode_cache(row);
        assert!(bytes.len() >= 2 && bytes[1] & 0x80 == 0x80);
        let decoded = decode_cache(&bytes).expect("decode_cache");
        assert_eq!((&decoded, encode_cache(&decoded)), (row, bytes.clone()));

        let compressed: Vec<u8> = row.clone().compress();
        assert_eq!(compressed, bytes);
        assert_eq!(
            CachedDataRoot::decompress(&compressed).expect("decompress"),
            *row
        );

        let legacy = to_compact_bytes(row);
        assert_eq!(legacy[1] & 0x80, 0);
        assert_eq!(decode_cache(&legacy).expect("decode legacy cache"), *row);
        assert_eq!(
            CachedDataRoot::decompress(&legacy).expect("decompress legacy"),
            *row
        );
    }

    fn assert_keyed_bytes_consistent<R: KeyedRow>(bytes: &[u8]) {
        let res = R::decode(bytes);
        assert_eq!(res.is_ok(), R::Wrapper::decompress(bytes).is_ok());
        R::check_extra_consistent(bytes, &res);

        if let Ok(decoded) = res {
            let val = R::decoded_val(&decoded);
            let re = val.encode();
            if let Some(stored) = R::stored_key(&decoded) {
                match R::decode(&re) {
                    Ok(re_dec) => {
                        assert_eq!(R::stored_key(&re_dec), None);
                        let bound = R::bind(re_dec, stored).expect("bind");
                        assert!(bound.eq_row(val) && bound.encode() == re);
                    }
                    Err(err) => {
                        // Legacy V2 rows predate `block_chunks`; re-encoding them as
                        // New-layout V2 is intentionally rejected by `decode_block`.
                        assert_eq!(
                            err,
                            RowError {
                                reason: "v2 block_chunks"
                            }
                        );
                    }
                }
            } else {
                // New-layout encodings are strictly canonical: decode then re-encode matches input.
                assert_eq!(re, bytes);
                let re_dec = R::decode(&re).expect("re-decode");
                assert!(R::stored_key(&re_dec).is_none() && R::decoded_val(&re_dec).eq_row(val));
            }
        }
    }

    fn assert_cache_bytes_consistent(bytes: &[u8]) {
        let res = decode_cache(bytes);
        assert_eq!(res.is_ok(), CachedDataRoot::decompress(bytes).is_ok());
        if let Ok(row) = res {
            let re = encode_cache(&row);
            if bytes.get(1).is_some_and(|&b| b & 0x80 != 0) {
                assert_eq!(re, bytes);
            }
            let re_dec = decode_cache(&re).expect("re-decode");
            assert_eq!((re_dec.clone(), encode_cache(&re_dec)), (row, re));
        }
    }

    fn assert_proof_list_bytes_consistent(bytes: &[u8], layout: Layout) {
        if let Ok(list) = decode_proof_list(bytes, layout) {
            let re = encode_proof_list(&list);
            if layout.is_new() {
                assert_eq!(re, bytes);
            }
            assert_eq!(
                decode_proof_list(&re, Layout::New).expect("re-decode"),
                list
            );
        }
    }

    // ---- Shrinking proptest strategies covering minimal-width integer boundaries ----

    fn arb_bytes32() -> BoxedStrategy<[u8; 32]> {
        prop_oneof![1 => Just([0_u8; 32]), 1 => any::<u8>().prop_map(|b| [b; 32]), 6 => prop::array::uniform32(any::<u8>())].boxed()
    }
    fn arb_h256() -> BoxedStrategy<H256> {
        arb_bytes32().prop_map(H256).boxed()
    }

    /// Generates big-endian byte arrays covering every minimal byte width `0..=N`.
    fn arb_varied_be<const N: usize>() -> BoxedStrategy<[u8; N]> {
        (0_usize..=N, prop::collection::vec(any::<u8>(), N))
            .prop_map(|(width, vec)| {
                let mut bytes = [0_u8; N];
                if width > 0 {
                    let start = N - width;
                    bytes[start..].copy_from_slice(&vec[start..]);
                    if bytes[start] == 0 {
                        bytes[start] = 1;
                    }
                }
                bytes
            })
            .boxed()
    }
    fn arb_u256_varied() -> BoxedStrategy<U256> {
        arb_varied_be::<32>().prop_map(U256::from_be_bytes).boxed()
    }
    fn arb_u64_varied() -> BoxedStrategy<u64> {
        arb_varied_be::<8>().prop_map(u64::from_be_bytes).boxed()
    }
    fn arb_u128_varied() -> BoxedStrategy<u128> {
        arb_varied_be::<16>().prop_map(u128::from_be_bytes).boxed()
    }
    fn arb_u32_varied() -> BoxedStrategy<u32> {
        prop_oneof![
            1 => Just(0_u32), 1 => Just(1_u32), 1 => Just(u32::from(u8::MAX)),
            1 => Just(u32::from(u16::MAX)), 1 => Just(0x00FF_FFFF_u32), 1 => Just(u32::MAX), 4 => any::<u32>(),
        ]
        .boxed()
    }
    fn arb_address() -> BoxedStrategy<IrysAddress> {
        prop::array::uniform20(any::<u8>())
            .prop_map(IrysAddress::from)
            .boxed()
    }
    fn arb_base64() -> BoxedStrategy<Base64> {
        prop::collection::vec(any::<u8>(), 0..32)
            .prop_map(Base64)
            .boxed()
    }
    fn arb_h256_list() -> BoxedStrategy<H256List> {
        prop::collection::vec(arb_h256(), 0..4)
            .prop_map(H256List)
            .boxed()
    }
    fn arb_signature() -> BoxedStrategy<IrysSignature> {
        (arb_bytes32(), arb_bytes32(), any::<bool>())
            .prop_map(|(r, s, p)| {
                Signature::new(
                    alloy_primitives::U256::from_be_bytes(r),
                    alloy_primitives::U256::from_be_bytes(s),
                    p,
                )
                .into()
            })
            .boxed()
    }

    prop_compose! {
        fn arb_proof()(
            signature in arb_signature(), chunk_start in arb_u32_varied(), chunk_end in arb_u32_varied(),
            ingress_root in arb_h256(), anchor in arb_h256(),
        ) -> BlockIngressProof {
            BlockIngressProof::V2(BlockIngressProofV2 { signature, chunk_start, chunk_end, ingress_root: IngressRoot(ingress_root), anchor })
        }
    }
    fn arb_proof_list() -> BoxedStrategy<IngressProofsList> {
        prop::collection::vec(prop::collection::vec(arb_proof(), 0..4), 0..4)
            .prop_map(IngressProofsList)
            .boxed()
    }
    prop_compose! {
        fn arb_poa()(
            partition_chunk_offset in arb_u32_varied(), partition_hash in arb_h256(),
            chunk in prop::option::of(arb_base64()), ledger_id in prop::option::of(arb_u32_varied()),
            tx_path in prop::option::of(arb_base64()), data_path in prop::option::of(arb_base64()),
        ) -> PoaData {
            PoaData { partition_chunk_offset, partition_hash, chunk, ledger_id, tx_path, data_path }
        }
    }
    prop_compose! {
        fn arb_vdf()(
            output in arb_h256(), global_step_number in arb_u64_varied(), seed in arb_h256(), next_seed in arb_h256(),
            prev_output in arb_h256(), last_step_checkpoints in arb_h256_list(), steps in arb_h256_list(),
            vdf_difficulty in prop::option::of(arb_u64_varied()), next_vdf_difficulty in prop::option::of(arb_u64_varied()),
        ) -> VDFLimiterInfo {
            VDFLimiterInfo { output, global_step_number, seed, next_seed, prev_output, last_step_checkpoints, steps, vdf_difficulty, next_vdf_difficulty }
        }
    }
    prop_compose! {
        fn arb_data_ledger()(
            ledger_id in arb_u32_varied(), tx_root in arb_h256(), tx_ids in arb_h256_list(), total_chunks in arb_u64_varied(),
            expires in prop::option::of(arb_u64_varied()), proofs in prop::option::of(arb_proof_list()), required_proof_count in any::<Option<u8>>(),
            block_chunks in prop::option::of(arb_u64_varied()),
        ) -> DataTransactionLedger {
            DataTransactionLedger { ledger_id, tx_root, tx_ids, total_chunks, expires, proofs, required_proof_count, block_chunks }
        }
    }
    prop_compose! {
        fn arb_block_header_part1()(
            block_hash in arb_h256(), signature in arb_signature(), height in arb_u64_varied(),
            diff in arb_u256_varied(), cumulative_diff in arb_u256_varied(), solution_hash in arb_h256(),
            last_diff_timestamp in arb_u128_varied().prop_map(UnixTimestampMs::from_millis),
            previous_solution_hash in arb_h256(), last_epoch_hash in arb_h256(), chunk_hash in arb_h256(),
        ) -> IrysBlockHeaderV1 {
            IrysBlockHeaderV1 {
                block_hash, signature, height, diff, cumulative_diff, solution_hash,
                last_diff_timestamp, previous_solution_hash, last_epoch_hash, chunk_hash, ..Default::default()
            }
        }
    }
    prop_compose! {
        fn arb_block_header()(
            mut body in arb_block_header_part1(),
            previous_block_hash in arb_h256(), previous_cumulative_diff in arb_u256_varied(),
            poa in arb_poa(), reward_address in arb_address(), reward_amount in arb_u256_varied(),
            miner_address in arb_address(), timestamp in arb_u128_varied().prop_map(UnixTimestampMs::from_millis),
            system_ledgers in prop::collection::vec((arb_u32_varied(), arb_h256_list()).prop_map(|(ledger_id, tx_ids)| SystemTransactionLedger { ledger_id, tx_ids }), 0..3),
            data_ledgers in prop::collection::vec(arb_data_ledger(), 0..3),
            evm_block_hash in arb_bytes32().prop_map(B256::from),
            (vdf, oracle, ema, treasury, is_v2) in (arb_vdf(), arb_u256_varied().prop_map(IrysTokenPrice::new), arb_u256_varied().prop_map(IrysTokenPrice::new), arb_u256_varied(), any::<bool>()),
        ) -> IrysBlockHeader {
            body.previous_block_hash = previous_block_hash;
            body.previous_cumulative_diff = previous_cumulative_diff;
            body.poa = poa;
            body.reward_address = reward_address;
            body.reward_amount = reward_amount;
            body.miner_address = miner_address;
            body.timestamp = timestamp;
            body.system_ledgers = system_ledgers;
            body.data_ledgers = data_ledgers
                .into_iter()
                .map(|mut dl| {
                    dl.block_chunks = if is_v2 {
                        Some(dl.block_chunks.unwrap_or(0))
                    } else {
                        None
                    };
                    dl
                })
                .collect();
            body.evm_block_hash = evm_block_hash;
            body.vdf_limiter_info = vdf;
            body.oracle_irys_price = oracle;
            body.ema_irys_price = ema;
            body.treasury = treasury;
            if is_v2 { IrysBlockHeader::V2(body) } else { IrysBlockHeader::V1(body) }
        }
    }
    prop_compose! {
        fn arb_data_tx()(
            (id, anchor, signer, data_root, data_size, prefix_size) in (arb_h256(), arb_h256(), arb_address(), arb_h256().prop_map(DataRoot), arb_u64_varied(), arb_u64_varied()),
            term_fee in arb_u256_varied().prop_map(BoundedFee::new), ledger_id in arb_u32_varied(),
            chain_id in arb_u64_varied(), signature in arb_signature(), metadata_format in any::<u8>(),
            perm_fee in prop::option::of(arb_u256_varied().prop_map(BoundedFee::new)),
            (included_height, promoted_height) in (any::<Option<u64>>(), any::<Option<u64>>()),
        ) -> DataTransactionHeader {
            DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 { id, anchor, signer, data_root, data_size, prefix_size, term_fee, ledger_id, chain_id, signature, metadata_format, perm_fee },
                metadata: DataTransactionMetadata { included_height, promoted_height },
            })
        }
    }
    fn arb_commitment() -> BoxedStrategy<CommitmentTransaction> {
        (
            (
                arb_h256(),
                arb_h256(),
                arb_address(),
                arb_u64_varied(),
                arb_u64_varied(),
                arb_u256_varied(),
                arb_signature(),
                any::<Option<u64>>(),
            ),
            (
                any::<bool>(),
                0_u8..5,
                arb_u64_varied(),
                arb_h256(),
                arb_address(),
            ),
        )
            .prop_map(
                |(
                    (id, anchor, signer, chain_id, fee, value, signature, included_height),
                    (is_v2, kind, n, partition_hash, new_reward_address),
                )| {
                    let metadata = CommitmentTransactionMetadata { included_height };
                    if !is_v2 {
                        let commitment_type = match kind % 4 {
                            0 => CommitmentTypeV1::Stake,
                            1 => CommitmentTypeV1::Pledge {
                                pledge_count_before_executing: n,
                            },
                            2 => CommitmentTypeV1::Unpledge {
                                pledge_count_before_executing: n,
                                partition_hash,
                            },
                            _ => CommitmentTypeV1::Unstake,
                        };
                        CommitmentTransaction::V1(CommitmentV1WithMetadata {
                            tx: CommitmentTransactionV1 {
                                id,
                                anchor,
                                signer,
                                commitment_type,
                                chain_id,
                                fee,
                                value,
                                signature,
                            },
                            metadata,
                        })
                    } else {
                        let commitment_type = match kind {
                            0 => CommitmentTypeV2::Stake,
                            1 => CommitmentTypeV2::Pledge {
                                pledge_count_before_executing: n,
                            },
                            2 => CommitmentTypeV2::Unpledge {
                                pledge_count_before_executing: n,
                                partition_hash,
                            },
                            3 => CommitmentTypeV2::Unstake,
                            _ => CommitmentTypeV2::UpdateRewardAddress { new_reward_address },
                        };
                        CommitmentTransaction::V2(CommitmentV2WithMetadata {
                            tx: CommitmentTransactionV2 {
                                id,
                                anchor,
                                signer,
                                commitment_type,
                                chain_id,
                                fee,
                                value,
                                signature,
                            },
                            metadata,
                        })
                    }
                },
            )
            .boxed()
    }
    prop_compose! {
        fn arb_cache_row()(
            data_size in arb_u64_varied(), data_root in arb_h256().prop_map(DataRoot),
            txid_set in prop::collection::vec(arb_h256(), 0..6), block_set in prop::collection::vec(arb_h256(), 0..6),
            expiry_height in prop::option::of(arb_u64_varied()), cached_at in arb_u64_varied().prop_map(UnixTimestamp::from_secs),
        ) -> CachedDataRoot {
            CachedDataRoot { data_size, data_root, txid_set, block_set, expiry_height, cached_at }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum ByteMutation {
        BitFlip(usize, u8),
        Overwrite(usize, u8),
        Xor(usize, u8),
        Insert(usize, u8),
        Delete(usize),
    }

    fn arb_mutation() -> BoxedStrategy<ByteMutation> {
        prop_oneof![
            (any::<usize>(), 0_u8..8).prop_map(|(p, b)| ByteMutation::BitFlip(p, b)),
            (any::<usize>(), any::<u8>()).prop_map(|(p, v)| ByteMutation::Overwrite(p, v)),
            (any::<usize>(), 1_u8..=u8::MAX).prop_map(|(p, m)| ByteMutation::Xor(p, m)),
            (any::<usize>(), any::<u8>()).prop_map(|(p, v)| ByteMutation::Insert(p, v)),
            any::<usize>().prop_map(ByteMutation::Delete),
        ]
        .boxed()
    }

    fn apply_mutations(original: &[u8], mutations: &[ByteMutation]) -> Vec<u8> {
        let mut out = original.to_vec();
        for &m in mutations {
            let n = out.len();
            match m {
                ByteMutation::BitFlip(p, b) if n > 0 => out[p % n] ^= 1_u8 << b,
                ByteMutation::Overwrite(p, v) if n > 0 => out[p % n] = v,
                ByteMutation::Xor(p, m) if n > 0 => out[p % n] ^= m,
                ByteMutation::Insert(p, v) => out.insert(p % (n + 1), v),
                ByteMutation::Delete(p) if n > 0 => {
                    out.remove(p % n);
                }
                _ => {}
            }
        }
        out
    }

    fn sample_wrapper<R: KeyedRow>(rng: &mut SmallRng, buf: &mut [u8], alt_key: H256) -> usize
    where
        R::Wrapper: for<'a> arbitrary::Arbitrary<'a>,
    {
        rng.fill_bytes(buf);
        let Ok(w) = R::Wrapper::arbitrary(&mut Unstructured::new(buf)) else {
            return 0;
        };
        let encoded = w.compress();
        let decoded = R::Wrapper::decompress(&encoded).expect("decompress");
        let bound = R::unwrap_with_key(decoded, alt_key).expect("bind");
        assert_eq!(bound.id(), alt_key);
        assert_eq!(
            R::wrap_for_key(bound, alt_key).expect("for_key").compress(),
            encoded
        );
        1
    }

    /// Verifies that `arbitrary::Arbitrary` generates valid structs at a high rate across all
    /// row types and wrapper types, exercises V1/V2 and nested variants, and never produces a
    /// struct rejected by `encode_*`.
    #[test]
    fn arbitrary_generators_have_high_yield_and_cover_all_variants() {
        const SAMPLES: usize = 256;
        let mut rng = SmallRng::seed_from_u64(0xC0DE_5EED_0000_0008);
        let (mut blk_ok, mut blk_v1, mut blk_v2, mut blk_sys, mut blk_data) = (0_usize, 0, 0, 0, 0);
        let (mut p_some, mut p_none, mut blk_w_ok) = (0_usize, 0, 0);
        let (mut tx_ok, mut tx_p_some, mut tx_p_none, mut tx_w_ok) = (0_usize, 0, 0, 0);
        let (mut cm_ok, mut cm_v1, mut cm_v2, mut cm_w_ok) = (0_usize, [false; 4], [false; 5], 0);
        let (mut ca_ok, mut ca_e_some, mut ca_e_none, mut ca_sets) = (0_usize, 0, 0, 0);

        let mut seed = vec![0_u8; 8192];
        for i in 0..SAMPLES {
            let alt = hash32((i as u8).wrapping_add(1));

            rng.fill_bytes(&mut seed);
            if let Ok(h) = IrysBlockHeader::arbitrary(&mut Unstructured::new(&seed)) {
                assert_eq!(
                    h,
                    IrysBlockHeader::arbitrary(&mut Unstructured::new(&seed)).unwrap()
                );
                blk_ok += 1;
                *(if matches!(h, IrysBlockHeader::V1(_)) {
                    &mut blk_v1
                } else {
                    &mut blk_v2
                }) += 1;
                blk_sys += usize::from(!h.system_ledgers.is_empty());
                blk_data += usize::from(!h.data_ledgers.is_empty());
                for l in &h.data_ledgers {
                    *(if l.proofs.is_some() {
                        &mut p_some
                    } else {
                        &mut p_none
                    }) += 1;
                }
                verify_keyed_roundtrip(&h, alt);
            }
            blk_w_ok += sample_wrapper::<IrysBlockHeader>(&mut rng, &mut seed, alt);

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(tx) = DataTransactionHeader::arbitrary(&mut Unstructured::new(&seed[..512])) {
                tx_ok += 1;
                *(if tx.perm_fee.is_some() {
                    &mut tx_p_some
                } else {
                    &mut tx_p_none
                }) += 1;
                verify_keyed_roundtrip(&tx, alt);
            }
            tx_w_ok += sample_wrapper::<DataTransactionHeader>(&mut rng, &mut seed[..512], alt);

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(tx) = CommitmentTransaction::arbitrary(&mut Unstructured::new(&seed[..512])) {
                cm_ok += 1;
                match &tx {
                    CommitmentTransaction::V1(w) => {
                        cm_v1[match w.tx.commitment_type {
                            CommitmentTypeV1::Stake => 0,
                            CommitmentTypeV1::Pledge { .. } => 1,
                            CommitmentTypeV1::Unpledge { .. } => 2,
                            CommitmentTypeV1::Unstake => 3,
                        }] = true
                    }
                    CommitmentTransaction::V2(w) => {
                        cm_v2[match w.tx.commitment_type {
                            CommitmentTypeV2::Stake => 0,
                            CommitmentTypeV2::Pledge { .. } => 1,
                            CommitmentTypeV2::Unpledge { .. } => 2,
                            CommitmentTypeV2::Unstake => 3,
                            CommitmentTypeV2::UpdateRewardAddress { .. } => 4,
                        }] = true
                    }
                }
                verify_keyed_roundtrip(&tx, alt);
            }
            cm_w_ok += sample_wrapper::<CommitmentTransaction>(&mut rng, &mut seed[..512], alt);

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(row) = CachedDataRoot::arbitrary(&mut Unstructured::new(&seed[..512])) {
                ca_ok += 1;
                *(if row.expiry_height.is_some() {
                    &mut ca_e_some
                } else {
                    &mut ca_e_none
                }) += 1;
                ca_sets += usize::from(!row.txid_set.is_empty() || !row.block_set.is_empty());
                verify_cache_roundtrip(&row);
            }
        }

        assert!(blk_ok >= SAMPLES * 95 / 100 && blk_w_ok >= SAMPLES * 95 / 100);
        assert!(
            blk_v1 > 0 && blk_v2 > 0 && blk_sys > 0 && blk_data > 0 && p_some > 0 && p_none > 0
        );
        assert_eq!(
            (tx_ok, tx_w_ok, cm_ok, cm_w_ok, ca_ok),
            (SAMPLES, SAMPLES, SAMPLES, SAMPLES, SAMPLES)
        );
        assert!(tx_p_some > 0 && tx_p_none > 0 && ca_e_some > 0 && ca_e_none > 0 && ca_sets > 0);
        assert!(cm_v1.iter().all(|&s| s) && cm_v2.iter().all(|&s| s));
    }

    #[test]
    fn exhaustive_single_bit_flips_on_representative_rows_stay_consistent() {
        let sweep = |encoded: &[u8], check: fn(&[u8])| {
            for byte_idx in 0..encoded.len() {
                for bit in 0_u8..8 {
                    let mut m = encoded.to_vec();
                    m[byte_idx] ^= 1_u8 << bit;
                    check(&m);
                }
            }
        };
        for h in [
            IrysBlockHeader::V1(ordinary_body()),
            IrysBlockHeader::V2(ordinary_body()),
        ] {
            for b in [encode_block(&h), to_compact_bytes(&h)] {
                sweep(&b, assert_keyed_bytes_consistent::<IrysBlockHeader>);
            }
        }
        for tx in [
            data_tx(None, BoundedFee::from_u64(8)),
            data_tx(Some(BoundedFee::from_u64(1234)), BoundedFee::max_value()),
        ] {
            for b in [encode_data_tx(&tx), to_compact_bytes(&tx)] {
                sweep(&b, assert_keyed_bytes_consistent::<DataTransactionHeader>);
            }
        }
        for tx in [
            commitment_v1(
                CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing: 3,
                    partition_hash: hash32(0xC3),
                },
                U256::from(12_u64),
            ),
            commitment_v2(
                CommitmentTypeV2::UpdateRewardAddress {
                    new_reward_address: IrysAddress::repeat_byte(0xC4),
                },
                U256::from(0x0102_0304_u64),
            ),
        ] {
            for b in [encode_commitment(&tx), to_compact_bytes(&tx)] {
                sweep(&b, assert_keyed_bytes_consistent::<CommitmentTransaction>);
            }
        }
        for row in [cache_row(Some(99)), cache_row(None)] {
            for b in [encode_cache(&row), to_compact_bytes(&row)] {
                sweep(&b, assert_cache_bytes_consistent);
            }
        }
    }

    fn encode_varint_u64(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 0x80 {
            out.push((value as u8 & 0x7F) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    fn assert_adversarial_varints<T>(
        site: &str,
        too_large: u64,
        count_reason: &str,
        build: impl Fn(&[u8]) -> Vec<u8>,
        decode: impl Fn(&[u8]) -> super::RowResult<T>,
    ) {
        for (label, varint, expected) in [
            ("one too many", encode_varint_u64(too_large), count_reason),
            ("max usize", encode_varint_u64(u64::MAX), count_reason),
            ("nonminimal", vec![0x80_u8, 0x00], "nonminimal varint"),
            (
                "overflow",
                vec![
                    0xFF_u8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
                ],
                "varint overflow",
            ),
        ] {
            assert_eq!(
                decode(&build(&varint))
                    .err()
                    .unwrap_or_else(|| panic!("{site} {label}"))
                    .reason,
                expected,
                "{site} {label}"
            );
        }
    }

    #[test]
    fn adversarial_count_fields_and_varint_127_128_boundaries() {
        // 1. Cache row: valid V8 prefix (tag=1, zero widths) + 32-byte data_root -> txid_set count.
        let cache_prefix = [&[0x00_u8, 0x80][..], &[0x11_u8; 32]].concat();
        assert_adversarial_varints(
            "cache",
            2,
            "hash count",
            |v| [cache_prefix.as_slice(), v, &[0_u8; 32]].concat(),
            decode_cache,
        );

        // 2. Proof list outer group count and inner proof count.
        for layout in [Layout::Legacy, Layout::New] {
            let reason = if layout.is_new() {
                "proof count"
            } else {
                "list count"
            };
            assert_adversarial_varints(
                &format!("proof outer {layout:?}"),
                3,
                reason,
                |v| [v, &[0_u8; 2]].concat(),
                |b| decode_proof_list(b, layout),
            );
            assert_adversarial_varints(
                &format!("proof inner {layout:?}"),
                2,
                reason,
                |v| {
                    let mut buf = vec![0x01_u8];
                    if layout.is_new() {
                        buf.extend_from_slice(v);
                        buf.push(0x00); // start_width=0, end_width=0 (stride=130)
                        buf.extend_from_slice(&[0_u8; 130]);
                    } else {
                        let frame = [v, &[0_u8; 133]].concat();
                        buf.extend_from_slice(&encode_varint_u64(frame.len() as u64));
                        buf.extend_from_slice(&frame);
                    }
                    buf
                },
                |b| decode_proof_list(b, layout),
            );
        }

        // 3. Block header PoA chunk blob length & system_ledgers count.
        let header_base = [&[0x82_u8][..], &[0_u8; 6 + 65 + 5 * 32]].concat();
        let poa_prefix = [header_base.as_slice(), &[0x08], &[0_u8; 32]].concat();
        assert_adversarial_varints(
            "header poa",
            5,
            "truncated",
            |v| [poa_prefix.as_slice(), v, &[0_u8; 4]].concat(),
            decode_block,
        );
        let sys_prefix = [header_base.as_slice(), &[0x00], &[0_u8; 32 + 20 + 20]].concat();
        assert_adversarial_varints(
            "header sys_ledgers",
            4,
            "list count",
            |v| [sys_prefix.as_slice(), v, &[0_u8; 3]].concat(),
            decode_block,
        );

        // 4. Varint 127 (1-byte) vs 128 (2-byte) boundary round-trips across PoA, cache, and proofs.
        let sample_proof = BlockIngressProof::V2(BlockIngressProofV2 {
            signature: Default::default(),
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: IngressRoot(hash32(0x33)),
            anchor: hash32(0x44),
        });
        for n in [127_usize, 128] {
            let mut inner = IrysBlockHeaderV1::default();
            inner.poa.chunk = Some(Base64(vec![0xAB; n]));
            inner.poa.tx_path = Some(Base64(vec![0xCD; n]));
            inner.poa.data_path = Some(Base64(vec![0xEF; n]));
            verify_keyed_roundtrip(&IrysBlockHeader::V2(inner), hash32(0x42));

            verify_cache_roundtrip(&CachedDataRoot {
                data_size: 1024,
                data_root: DataRoot(hash32(0x11)),
                txid_set: (0..n).map(|i| H256::from_low_u64_be(i as u64)).collect(),
                block_set: (0..n)
                    .map(|i| H256::from_low_u64_be((i + 1000) as u64))
                    .collect(),
                expiry_height: Some(500),
                cached_at: UnixTimestamp::from_secs(12345),
            });

            for list in [
                IngressProofsList(vec![Vec::new(); n]),
                IngressProofsList(vec![vec![sample_proof.clone(); n]]),
            ] {
                let encoded = encode_proof_list(&list);
                assert_eq!(
                    decode_proof_list(&encoded, Layout::New).expect("decode"),
                    list
                );
            }
        }
    }

    fn check_truncation_and_trailing<T>(
        encoded: &[u8],
        trailing: &[u8],
        decode: impl Fn(&[u8]) -> super::RowResult<T>,
    ) -> Result<(), TestCaseError> {
        for cut in 0..encoded.len() {
            prop_assert!(decode(&encoded[..cut]).is_err());
        }
        prop_assert_eq!(
            decode(&[encoded, trailing].concat())
                .err()
                .expect("trailing")
                .reason,
            "trailing bytes"
        );
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn proptest_structured_roundtrips_all_row_types(
            header in arb_block_header(),
            data_tx in arb_data_tx(),
            commitment in arb_commitment(),
            cache in arb_cache_row(),
            proofs in arb_proof_list(),
            alt_key in arb_h256(),
        ) {
            verify_keyed_roundtrip(&header, alt_key);
            verify_keyed_roundtrip(&data_tx, alt_key);
            verify_keyed_roundtrip(&commitment, alt_key);
            verify_cache_roundtrip(&cache);
            let new_bytes = encode_proof_list(&proofs);
            let decoded = decode_proof_list(&new_bytes, Layout::New).expect("decode new");
            assert_eq!((decoded.clone(), encode_proof_list(&decoded)), (proofs.clone(), new_bytes));
            assert_eq!(decode_proof_list(&to_compact_bytes(&proofs), Layout::Legacy).expect("decode legacy"), proofs);
        }

        #[test]
        fn proptest_mutations_never_panic_and_stay_consistent(
            header in arb_block_header(),
            data_tx in arb_data_tx(),
            commitment in arb_commitment(),
            cache in arb_cache_row(),
            mutations in prop::collection::vec(arb_mutation(), 1..=8),
        ) {
            for b in [encode_block(&header), to_compact_bytes(&header)] {
                assert_keyed_bytes_consistent::<IrysBlockHeader>(&apply_mutations(&b, &mutations));
            }
            for b in [encode_data_tx(&data_tx), to_compact_bytes(&data_tx)] {
                assert_keyed_bytes_consistent::<DataTransactionHeader>(&apply_mutations(&b, &mutations));
            }
            for b in [encode_commitment(&commitment), to_compact_bytes(&commitment)] {
                assert_keyed_bytes_consistent::<CommitmentTransaction>(&apply_mutations(&b, &mutations));
            }
            for b in [encode_cache(&cache), to_compact_bytes(&cache)] {
                assert_cache_bytes_consistent(&apply_mutations(&b, &mutations));
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn proptest_random_and_prefixed_bytes_never_panic(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            selector in prop_oneof![2 => Just(0x01_u8), 2 => Just(0x02_u8), 2 => Just(0x81_u8), 2 => Just(0x82_u8), 2 => any::<u8>()],
            flag0 in any::<u8>(),
            flag1 in prop_oneof![2 => Just(0x01_u8), 2 => Just(0x81_u8), 2 => Just(0x00_u8), 2 => Just(0x80_u8), 4 => any::<u8>()],
        ) {
            assert_keyed_bytes_consistent::<IrysBlockHeader>(&bytes);
            assert_keyed_bytes_consistent::<DataTransactionHeader>(&bytes);
            assert_keyed_bytes_consistent::<CommitmentTransaction>(&bytes);
            assert_cache_bytes_consistent(&bytes);
            assert_proof_list_bytes_consistent(&bytes, Layout::Legacy);
            assert_proof_list_bytes_consistent(&bytes, Layout::New);

            let sel_bytes = [&[selector][..], &bytes].concat();
            assert_keyed_bytes_consistent::<IrysBlockHeader>(&sel_bytes);
            assert_keyed_bytes_consistent::<DataTransactionHeader>(&sel_bytes);
            assert_keyed_bytes_consistent::<CommitmentTransaction>(&sel_bytes);
            assert_cache_bytes_consistent(&[&[flag0, flag1][..], &bytes].concat());
        }

        #[test]
        fn proptest_adversarial_varint_counts_never_oom(
            selector in prop_oneof![Just(0x01_u8), Just(0x02_u8), Just(0x81_u8), Just(0x82_u8)],
            prefix in prop::collection::vec(any::<u8>(), 0..16),
            varint_len in 1_usize..=12,
            tail in prop::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut bytes = Vec::with_capacity(1 + prefix.len() + varint_len + tail.len());
            bytes.push(selector);
            bytes.extend_from_slice(&prefix);
            // High-bit continuation bytes trying to declare huge list/string lengths.
            bytes.extend(std::iter::repeat_n(0xFF_u8, varint_len.saturating_sub(1)));
            bytes.push(0x01);
            bytes.extend_from_slice(&tail);

            assert_keyed_bytes_consistent::<IrysBlockHeader>(&bytes);
            assert_keyed_bytes_consistent::<DataTransactionHeader>(&bytes);
            assert_keyed_bytes_consistent::<CommitmentTransaction>(&bytes);
            assert_cache_bytes_consistent(&bytes);
            assert_proof_list_bytes_consistent(&bytes, Layout::Legacy);
            assert_proof_list_bytes_consistent(&bytes, Layout::New);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn proptest_block_truncation_and_trailing_bytes_rejected(
            header in arb_block_header(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            check_truncation_and_trailing(&encode_block(&header), &trailing, decode_block)?;
            let legacy = to_compact_bytes(&header);
            check_truncation_and_trailing(&legacy, &trailing, decode_block)?;
            if matches!(header, IrysBlockHeader::V1(_)) {
                check_truncation_and_trailing(&legacy, &trailing, legacy_header_has_ingress_proofs)?;
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn proptest_non_block_truncation_and_trailing_bytes_rejected(
            data_tx in arb_data_tx(),
            commitment in arb_commitment(),
            cache in arb_cache_row(),
            proofs in arb_proof_list(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            for b in [encode_data_tx(&data_tx), to_compact_bytes(&data_tx)] {
                check_truncation_and_trailing(&b, &trailing, decode_data_tx)?;
            }
            for b in [encode_commitment(&commitment), to_compact_bytes(&commitment)] {
                check_truncation_and_trailing(&b, &trailing, decode_commitment)?;
            }
            for b in [encode_cache(&cache), to_compact_bytes(&cache)] {
                check_truncation_and_trailing(&b, &trailing, decode_cache)?;
            }
            check_truncation_and_trailing(&encode_proof_list(&proofs), &trailing, |b| decode_proof_list(b, Layout::New))?;
            check_truncation_and_trailing(&to_compact_bytes(&proofs), &trailing, |b| decode_proof_list(b, Layout::Legacy))?;
        }
    }
}
