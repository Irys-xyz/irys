use crate::U256;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum AddressParseError {
    #[error("Invalid address format: {0}")]
    InvalidFormat(String),
}

/// Convert little-endian bytes to U256
pub fn u256_from_le_bytes(bytes: &[u8]) -> U256 {
    U256::from_little_endian(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_parse_zero() {
        assert_eq!(u256_from_le_bytes(&[]), U256::from(0));
        assert_eq!(u256_from_le_bytes(&[0_u8; 32]), U256::from(0));
    }

    #[test]
    fn should_parse_single_byte() {
        assert_eq!(u256_from_le_bytes(&[1]), U256::from(1));
        assert_eq!(u256_from_le_bytes(&[0xff]), U256::from(255_u64));
    }

    #[test]
    fn should_respect_little_endian() {
        // 0x1234 in LE is [0x34, 0x12]
        assert_eq!(u256_from_le_bytes(&[0x34, 0x12]), U256::from(0x1234_u64));
        // 0x0001020304 in LE is [0x04, 0x03, 0x02, 0x01, 0x00]
        assert_eq!(
            u256_from_le_bytes(&[0x04, 0x03, 0x02, 0x01, 0x00]),
            U256::from(0x0000_0102_0304_u64)
        );
    }

    #[test]
    fn should_handle_longer_inputs() {
        // Ensure it handles lengths > 8 bytes without panic and yields non-zero for non-zero input
        let bytes = vec![7_u8; 17];
        let val = u256_from_le_bytes(&bytes);
        assert!(val > U256::from(0));
    }
}
