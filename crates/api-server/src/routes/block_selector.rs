use std::{fmt, str::FromStr};

use irys_types::{H256, ToBase58 as _};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockSelector {
    Latest,
    Earliest,
    Pending,
    Safe,
    Finalized,
    Height(u64),
    Hash(H256),
}

impl BlockSelector {
    #[must_use]
    pub const fn is_unsupported_tag(self) -> bool {
        matches!(self, Self::Pending | Self::Safe | Self::Finalized)
    }
}

impl FromStr for BlockSelector {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "latest" => Ok(Self::Latest),
            "earliest" => Ok(Self::Earliest),
            "pending" => Ok(Self::Pending),
            "safe" => Ok(Self::Safe),
            "finalized" => Ok(Self::Finalized),
            _ => {
                // One height has one spelling: no sign and no leading zeros.
                if let Ok(height) = value.parse::<u64>()
                    && height.to_string() == value
                {
                    return Ok(Self::Height(height));
                }
                irys_types::decode_base58_exact::<32>(value)
                    .map(H256)
                    .map(Self::Hash)
                    .map_err(|error| format!("invalid block selector: {error}"))
            }
        }
    }
}

impl fmt::Display for BlockSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Latest => formatter.write_str("latest"),
            Self::Earliest => formatter.write_str("earliest"),
            Self::Pending => formatter.write_str("pending"),
            Self::Safe => formatter.write_str("safe"),
            Self::Finalized => formatter.write_str("finalized"),
            Self::Height(height) => write!(formatter, "{height}"),
            Self::Hash(hash) => formatter.write_str(&hash.0.to_base58()),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #[test]
        fn heights_round_trip(height: u64) {
            let selector = BlockSelector::Height(height);
            prop_assert_eq!(selector.to_string().parse::<BlockSelector>(), Ok(selector));
        }

        #[test]
        fn hashes_round_trip(bytes: [u8; 32]) {
            let selector = BlockSelector::Hash(H256(bytes));
            prop_assert_eq!(selector.to_string().parse::<BlockSelector>(), Ok(selector));
        }

        #[test]
        fn arbitrary_text_never_panics(value in ".*") {
            let _ = value.parse::<BlockSelector>();
        }
    }

    #[test]
    fn tags_have_the_documented_support_split() {
        for tag in ["latest", "earliest"] {
            assert!(!tag.parse::<BlockSelector>().unwrap().is_unsupported_tag());
        }
        for tag in ["pending", "safe", "finalized"] {
            assert!(tag.parse::<BlockSelector>().unwrap().is_unsupported_tag());
        }
    }

    #[test]
    fn a_height_has_one_spelling() {
        for text in ["+1", "01", "0x1", "-1", " 1", "18446744073709551616"] {
            assert!(text.parse::<BlockSelector>().is_err(), "{text}");
        }
    }
}
