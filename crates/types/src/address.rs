use core::fmt;
use std::{borrow::Borrow, str::FromStr};

use alloy_core::hex::FromHex as _;
use alloy_primitives::{Address as AlloyAddress, FixedBytes, keccak256};
use reth_codecs::Compact;
#[cfg(feature = "db")]
use reth_db::{
    DatabaseError,
    table::{Decode, Encode},
};

use crate::ToBase58 as _;

/// A 20-byte Irys/Ethereum address with base58 display/debug/serde formatting.
///
/// Shares the exact memory layout of [`alloy_primitives::Address`] / [`FixedBytes<20>`],
/// while serializing as base58 for human-readable formats and accepting either base58
/// or hex when deserializing.
#[derive(
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    derive_more::AsMut,
    derive_more::AsRef,
    derive_more::Deref,
    derive_more::DerefMut,
    derive_more::From,
    derive_more::Index,
    derive_more::IndexMut,
    derive_more::Into,
    derive_more::IntoIterator,
    derive_more::LowerHex,
    derive_more::UpperHex,
)]
#[repr(transparent)]
pub struct IrysAddress(#[into_iterator(owned, ref, ref_mut)] pub FixedBytes<20>);

const MAX_HEX_ADDRESS_STRING_LENGTH: usize = 2 /* 0x */ + 20 * 2 /* 20 bytes, hex encoding */;

impl IrysAddress {
    /// Array of zero bytes.
    pub const ZERO: Self = Self(FixedBytes::ZERO);

    /// Wraps the given 20-byte array.
    #[inline]
    pub const fn new(bytes: [u8; 20]) -> Self {
        Self(FixedBytes(bytes))
    }

    /// Creates a new address where all bytes are set to `byte`.
    #[inline]
    pub const fn repeat_byte(byte: u8) -> Self {
        Self(FixedBytes::repeat_byte(byte))
    }

    /// Returns the size of this address in bytes.
    #[inline]
    pub const fn len_bytes() -> usize {
        20
    }

    /// Creates a new cryptographically random address.
    #[inline]
    #[track_caller]
    pub fn random() -> Self {
        Self(FixedBytes::random())
    }

    /// Converts into an [`AlloyAddress`].
    #[inline]
    pub fn to_alloy_address(self) -> AlloyAddress {
        self.into()
    }

    /// Creates a new address from a 20-byte slice (big-endian).
    ///
    /// # Panics
    ///
    /// Panics if `src.len() != 20`.
    #[inline]
    #[track_caller]
    pub fn from_slice(src: &[u8]) -> Self {
        match Self::try_from(src) {
            Ok(x) => x,
            Err(_) => {
                panic!(
                    "cannot convert a slice of length {} to IrysAddress",
                    src.len(),
                );
            }
        }
    }

    /// Decodes an address from a base58 string.
    pub fn from_base58(s: &str) -> Result<Self, String> {
        let arr = crate::decode_base58_exact::<20>(s).map_err(|e| e.to_string())?;
        Ok(Self::from(arr))
    }

    /// Decodes an address from either a base58 or hex (`0x`-prefixed or raw) string.
    pub fn from_hex_or_base58(s: &str) -> Result<Self, String> {
        if let Ok(decoded) = Self::from_base58(s) {
            return Ok(decoded);
        }
        // max allowable length here is `MAX_HEX_ADDRESS_STRING_LENGTH`
        if s.len() > MAX_HEX_ADDRESS_STRING_LENGTH {
            return Err("Input above max allowed hex length".to_owned());
        }
        Self::from_hex(s).map_err(|e| e.to_string())
    }

    /// Instantiates by hashing 64-byte uncompressed public key bytes.
    ///
    /// # Panics
    ///
    /// Panics if `pubkey.len() != 64`.
    pub fn from_raw_public_key(pubkey: &[u8]) -> Self {
        assert_eq!(pubkey.len(), 64, "raw public key must be 64 bytes");
        let digest = keccak256(pubkey);
        Self::from_slice(&digest[12..])
    }

    /// Converts an ECDSA verifying key to its corresponding Ethereum address.
    #[inline]
    pub fn from_public_key(pubkey: &k256::ecdsa::VerifyingKey) -> Self {
        use k256::elliptic_curve::sec1::ToEncodedPoint as _;
        let affine: &k256::AffinePoint = pubkey.as_ref();
        let encoded = affine.to_encoded_point(false);
        Self::from_raw_public_key(&encoded.as_bytes()[1..])
    }

    /// Converts an ECDSA signing key to its corresponding Ethereum address.
    #[inline]
    pub fn from_private_key(private_key: &k256::ecdsa::SigningKey) -> Self {
        Self::from_public_key(private_key.verifying_key())
    }
}

impl From<AlloyAddress> for IrysAddress {
    #[inline]
    fn from(value: AlloyAddress) -> Self {
        Self(value.0)
    }
}

impl From<IrysAddress> for AlloyAddress {
    #[inline]
    fn from(value: IrysAddress) -> Self {
        Self(value.0)
    }
}

impl From<&IrysAddress> for AlloyAddress {
    #[inline]
    fn from(value: &IrysAddress) -> Self {
        Self(value.0)
    }
}

impl From<[u8; 20]> for IrysAddress {
    #[inline]
    fn from(value: [u8; 20]) -> Self {
        Self(FixedBytes(value))
    }
}

impl From<&[u8; 20]> for IrysAddress {
    #[inline]
    fn from(value: &[u8; 20]) -> Self {
        Self(FixedBytes(*value))
    }
}

impl From<&mut [u8; 20]> for IrysAddress {
    #[inline]
    fn from(value: &mut [u8; 20]) -> Self {
        Self(FixedBytes(*value))
    }
}

impl From<IrysAddress> for [u8; 20] {
    #[inline]
    fn from(value: IrysAddress) -> Self {
        value.0.0
    }
}

impl TryFrom<&[u8]> for IrysAddress {
    type Error = core::array::TryFromSliceError;

    #[inline]
    fn try_from(slice: &[u8]) -> Result<Self, Self::Error> {
        <[u8; 20]>::try_from(slice).map(Self::new)
    }
}

impl TryFrom<&mut [u8]> for IrysAddress {
    type Error = core::array::TryFromSliceError;

    #[inline]
    fn try_from(slice: &mut [u8]) -> Result<Self, Self::Error> {
        Self::try_from(&*slice)
    }
}

impl AsRef<[u8; 20]> for IrysAddress {
    #[inline]
    fn as_ref(&self) -> &[u8; 20] {
        &self.0.0
    }
}

impl AsMut<[u8; 20]> for IrysAddress {
    #[inline]
    fn as_mut(&mut self) -> &mut [u8; 20] {
        &mut self.0.0
    }
}

impl AsRef<[u8]> for IrysAddress {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0.0
    }
}

impl AsMut<[u8]> for IrysAddress {
    #[inline]
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.0.0
    }
}

impl Borrow<[u8]> for IrysAddress {
    #[inline]
    fn borrow(&self) -> &[u8] {
        &self.0.0
    }
}

impl Borrow<[u8; 20]> for IrysAddress {
    #[inline]
    fn borrow(&self) -> &[u8; 20] {
        &self.0.0
    }
}

impl PartialEq<[u8; 20]> for IrysAddress {
    #[inline]
    fn eq(&self, other: &[u8; 20]) -> bool {
        self.0.0 == *other
    }
}

impl PartialEq<[u8]> for IrysAddress {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.0.0.as_slice() == other
    }
}

impl fmt::Debug for IrysAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0.to_base58(), f)
    }
}

impl fmt::Display for IrysAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_base58())
    }
}

impl FromStr for IrysAddress {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex_or_base58(s)
    }
}

impl alloy_primitives::hex::FromHex for IrysAddress {
    type Error = alloy_primitives::hex::FromHexError;

    #[inline]
    fn from_hex<T: AsRef<[u8]>>(hex: T) -> Result<Self, Self::Error> {
        alloy_primitives::hex::decode_to_array(hex).map(Self::new)
    }
}

impl Compact for IrysAddress {
    #[inline]
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        self.0.to_compact(buf)
    }

    #[inline]
    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        let (v, buf) = <[u8; core::mem::size_of::<Self>()]>::from_compact(buf, len);
        (Self::from(v), buf)
    }
}

#[cfg(feature = "db")]
impl Encode for IrysAddress {
    type Encoded = [u8; 20];

    fn encode(self) -> Self::Encoded {
        self.0.0
    }
}

#[cfg(feature = "db")]
impl Decode for IrysAddress {
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        Self::try_from(value).map_err(|_| DatabaseError::Decode)
    }
}

impl alloy_rlp::Decodable for IrysAddress {
    #[inline]
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        alloy_rlp::Decodable::decode(buf).map(Self)
    }
}

impl alloy_rlp::Encodable for IrysAddress {
    #[inline]
    fn length(&self) -> usize {
        alloy_rlp::Encodable::length(&self.0)
    }

    #[inline]
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        alloy_rlp::Encodable::encode(&self.0, out);
    }
}

#[expect(
    unsafe_code,
    reason = "IrysAddress is #[repr(transparent)] over FixedBytes<20> and delegates RLP encoding directly to it"
)]
unsafe impl alloy_rlp::MaxEncodedLen<{ 20 + alloy_rlp::length_of_length(20) }> for IrysAddress {}

#[expect(
    unsafe_code,
    reason = "IrysAddress is #[repr(transparent)] over FixedBytes<20> and delegates RLP encoding directly to it"
)]
unsafe impl alloy_rlp::MaxEncodedLenAssoc for IrysAddress {
    const LEN: usize = 20 + alloy_rlp::length_of_length(20);
}

impl serde::Serialize for IrysAddress {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            // always serialize as a base58 string
            serializer.serialize_str(&self.to_base58())
        } else {
            serializer.serialize_bytes(self.as_slice())
        }
    }
}

impl<'de> serde::Deserialize<'de> for IrysAddress {
    #[inline]
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !deserializer.is_human_readable() {
            // defer to inner FixedBytes impl
            return serde::Deserialize::deserialize(deserializer).map(Self);
        }

        let s: String = serde::Deserialize::deserialize(deserializer)?;
        Self::from_hex_or_base58(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for IrysAddress {
    #[inline]
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        <FixedBytes<20> as arbitrary::Arbitrary>::arbitrary(u).map(Self)
    }

    #[inline]
    fn arbitrary_take_rest(u: arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        <FixedBytes<20> as arbitrary::Arbitrary>::arbitrary_take_rest(u).map(Self)
    }

    #[inline]
    fn size_hint(depth: usize) -> (usize, Option<usize>) {
        <FixedBytes<20> as arbitrary::Arbitrary>::size_hint(depth)
    }
}

#[cfg(feature = "arbitrary")]
impl proptest::arbitrary::Arbitrary for IrysAddress {
    type Parameters = <FixedBytes<20> as proptest::arbitrary::Arbitrary>::Parameters;
    type Strategy = proptest::strategy::Map<
        <FixedBytes<20> as proptest::arbitrary::Arbitrary>::Strategy,
        fn(FixedBytes<20>) -> Self,
    >;

    #[inline]
    fn arbitrary() -> Self::Strategy {
        use proptest::strategy::Strategy as _;
        <FixedBytes<20> as proptest::arbitrary::Arbitrary>::arbitrary().prop_map(Self)
    }

    #[inline]
    fn arbitrary_with(args: Self::Parameters) -> Self::Strategy {
        use proptest::strategy::Strategy as _;
        <FixedBytes<20> as proptest::arbitrary::Arbitrary>::arbitrary_with(args).prop_map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("0x0000000000000000000000000000000000000001", true)]
    #[case("0x742d35cc6634c0532925a3b844bc9e7595f0beb0", true)]
    #[case("not_an_address", false)]
    #[case("0x", false)]
    #[case("0xinvalid", false)]
    fn test_parse_address(#[case] input: &str, #[case] should_succeed: bool) {
        let result = IrysAddress::from_str(input);
        assert_eq!(result.is_ok(), should_succeed);
    }

    mod serde_roundtrip {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn irys_address_json_roundtrip(bytes in proptest::array::uniform20(0_u8..)) {
                let addr = IrysAddress::from(bytes);
                let json = serde_json::to_string(&addr).unwrap();
                let decoded: IrysAddress = serde_json::from_str(&json).unwrap();
                prop_assert_eq!(decoded, addr);
            }
        }
    }
}
