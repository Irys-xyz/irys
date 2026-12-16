use core::{
    fmt,
    ops::{Index, IndexMut},
    slice::SliceIndex,
    str::FromStr,
};

use crate::ToBase58 as _;

/// A 256-bit hash type (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct H256(pub [u8; 32]);

impl core::hash::Hash for H256 {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write(&self.0);
    }
}

impl From<[u8; 32]> for H256 {
    #[inline]
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl From<&[u8; 32]> for H256 {
    #[inline]
    fn from(bytes: &[u8; 32]) -> Self {
        Self(*bytes)
    }
}

impl From<&mut [u8; 32]> for H256 {
    #[inline]
    fn from(bytes: &mut [u8; 32]) -> Self {
        Self(*bytes)
    }
}

impl From<H256> for [u8; 32] {
    #[inline]
    fn from(s: H256) -> Self {
        s.0
    }
}

impl AsRef<[u8]> for H256 {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsMut<[u8]> for H256 {
    #[inline]
    fn as_mut(&mut self) -> &mut [u8] {
        self.as_bytes_mut()
    }
}

impl TryFrom<&[u8]> for H256 {
    type Error = eyre::Report;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        Self::try_from_slice(value)
    }
}

impl<I> Index<I> for H256
where
    I: SliceIndex<[u8]>,
{
    type Output = I::Output;

    #[inline]
    fn index(&self, index: I) -> &Self::Output {
        &self.0[index]
    }
}

impl<I> IndexMut<I> for H256
where
    I: SliceIndex<[u8]>,
{
    #[inline]
    fn index_mut(&mut self, index: I) -> &mut Self::Output {
        &mut self.0[index]
    }
}

impl H256 {
    /// Returns a new hash where all bytes are set to `byte`.
    #[inline]
    pub const fn repeat_byte(byte: u8) -> Self {
        Self([byte; 32])
    }

    /// Returns a new zero-initialized hash.
    #[inline]
    pub const fn zero() -> Self {
        Self([0_u8; 32])
    }

    /// Returns the size of this hash in bytes.
    #[inline]
    pub const fn len_bytes() -> usize {
        32
    }

    /// Extracts a byte slice containing the entire hash.
    #[inline]
    pub const fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Extracts a mutable byte slice containing the entire hash.
    #[inline]
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }

    /// Extracts a reference to the underlying byte array.
    #[inline]
    pub const fn as_fixed_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Extracts a mutable reference to the underlying byte array.
    #[inline]
    pub fn as_fixed_bytes_mut(&mut self) -> &mut [u8; 32] {
        &mut self.0
    }

    /// Returns the inner byte array.
    #[inline]
    pub const fn to_fixed_bytes(self) -> [u8; 32] {
        self.0
    }

    /// Returns a constant raw pointer to the underlying bytes.
    #[inline]
    pub const fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }

    /// Returns a mutable raw pointer to the underlying bytes.
    #[inline]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }

    /// Fallibly creates a new hash from a 32-byte slice.
    pub fn try_from_slice(slice: &[u8]) -> eyre::Result<Self> {
        let bytes: [u8; 32] = slice
            .try_into()
            .map_err(|_| eyre::eyre!("Input length must be 32, got {}", slice.len()))?;
        Ok(Self(bytes))
    }

    /// Creates a new hash from the given 32-byte slice (big-endian).
    ///
    /// # Panics
    ///
    /// Panics if `src.len() != 32`.
    #[track_caller]
    pub fn from_slice(src: &[u8]) -> Self {
        assert_eq!(src.len(), 32);
        let mut ret = [0_u8; 32];
        ret.copy_from_slice(src);
        Self(ret)
    }

    /// Returns `true` if all bytes are zero.
    #[inline]
    pub fn is_zero(&self) -> bool {
        self.0 == [0_u8; 32]
    }

    /// Creates a new hash with `val` written into the lowest 8 bytes in big-endian order.
    #[inline]
    pub fn from_low_u64_be(val: u64) -> Self {
        let mut bytes = [0_u8; 32];
        bytes[24..].copy_from_slice(&val.to_be_bytes());
        Self(bytes)
    }

    /// Creates a new hash with cryptographically random bytes from `OsRng`.
    pub fn random() -> Self {
        let mut bytes = [0_u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        Self(bytes)
    }
}

impl rand::distributions::Distribution<H256> for rand::distributions::Standard {
    fn sample<R: rand::Rng + ?Sized>(&self, rng: &mut R) -> H256 {
        let mut bytes = [0_u8; 32];
        rng.fill_bytes(&mut bytes);
        H256(bytes)
    }
}

impl fmt::Debug for H256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.to_base58())
    }
}

impl fmt::Display for H256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.0.to_base58();
        if f.alternate() {
            write!(f, "{}…{}", &s[..4], &s[s.len() - 4..])
        } else {
            f.write_str(&s)
        }
    }
}

impl fmt::LowerHex for H256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            f.write_str("0x")?;
        }
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::UpperHex for H256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            f.write_str("0X")?;
        }
        for byte in self.0 {
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}

impl FromStr for H256 {
    type Err = rustc_hex::FromHexError;

    /// Parses a 64-character hex string (with optional `0x` prefix, ignoring ASCII whitespace)
    /// into an `H256`.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.strip_prefix("0x").unwrap_or(input);
        let mut iter = rustc_hex::FromHexIter::new(input);
        let mut result = Self::zero();
        for byte in result.as_mut() {
            *byte = iter.next().ok_or(Self::Err::InvalidHexLength)??;
        }
        if iter.next().is_some() {
            return Err(Self::Err::InvalidHexLength);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h256_formatting_and_parsing() {
        let h = H256::from_low_u64_be(0x0123_4567_89ab_cdef);
        assert_eq!(h.0[24..], 0x0123_4567_89ab_cdef_u64.to_be_bytes());
        assert!(!h.is_zero());
        assert!(H256::zero().is_zero());

        let hex_plain = format!("{h:x}");
        let hex_prefixed = format!("{h:#x}");
        let hex_upper = format!("{h:#X}");
        assert_eq!(
            hex_plain,
            "0000000000000000000000000000000000000000000000000123456789abcdef"
        );
        assert_eq!(hex_prefixed, format!("0x{hex_plain}"));
        assert_eq!(
            hex_upper,
            "0X0000000000000000000000000000000000000000000000000123456789ABCDEF"
        );

        assert_eq!(H256::from_str(&hex_plain).unwrap(), h);
        assert_eq!(H256::from_str(&hex_prefixed).unwrap(), h);
        assert_eq!(
            H256::from_str(
                "0x00000000 00000000\t00000000\r\n00000000 00000000 00000000 01234567 89abcdef"
            )
            .unwrap(),
            h
        );
        assert!(H256::from_str("0x1234").is_err());

        // Verify Hash writes the raw 32 bytes directly (no length prefix), matching fixed-hash.
        use core::hash::{Hash as _, Hasher as _};
        let mut h_hasher = std::collections::hash_map::DefaultHasher::new();
        h.hash(&mut h_hasher);
        let mut raw_hasher = std::collections::hash_map::DefaultHasher::new();
        raw_hasher.write(&h.0);
        assert_eq!(h_hasher.finish(), raw_hasher.finish());

        let b58 = h.0.to_base58();
        assert_eq!(format!("{h:?}"), b58);
        assert_eq!(format!("{h}"), b58);
        assert_eq!(
            format!("{h:#}"),
            format!("{}…{}", &b58[..4], &b58[b58.len() - 4..])
        );
    }
}
