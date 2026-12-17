pub mod anchor;
pub mod balance;
pub mod block;
pub mod block_index;
pub mod block_selector;
pub mod block_tree;
pub mod commitment;
pub mod config;
pub mod get_chunk;
pub mod index;
pub mod internal;
pub mod ledger;
pub mod legacy;
pub mod mempool;
pub mod mining;
pub mod peer_list;
pub mod post_chunk;
pub mod price;
pub mod proxy;
pub mod storage;
pub mod supply;
pub mod tip;
pub mod tx;
pub mod tx_ingress;

/// RFC 3339 UTC text with milliseconds. `None` for 0, which the node stores
/// for "never", and for a time past the four-digit years RFC 3339 can write:
/// one odd stored time must not fail the whole answer.
pub(crate) fn rfc3339_millis(timestamp_ms: u128) -> Option<String> {
    use chrono::{DateTime, Datelike as _, SecondsFormat, Utc};

    if timestamp_ms == 0 {
        return None;
    }
    DateTime::<Utc>::from_timestamp_millis(i64::try_from(timestamp_ms).ok()?)
        .filter(|time| time.year() <= 9999)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// A count or index that stays far below the limit, as a JSON integer.
pub(crate) fn saturating_u32(value: impl TryInto<u32>) -> u32 {
    value.try_into().unwrap_or(u32::MAX)
}

/// Shared parse for `{ledger_id}` path params (numeric [`DataLedger`] ids:
/// 0 = Publish, 1 = Submit, 10 = OneYear, 20 = ThirtyDay).
pub(crate) fn parse_ledger_id(
    ledger_id: u32,
) -> Result<irys_types::DataLedger, crate::error::ApiError> {
    irys_types::DataLedger::try_from(ledger_id).map_err(|_| crate::error::ApiError::ErrNoId {
        id: ledger_id.to_string(),
        err: "unknown data ledger".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_times_are_rfc3339_or_absent() {
        assert_eq!(
            rfc3339_millis(1_700_000_000_120).as_deref(),
            Some("2023-11-14T22:13:20.120Z")
        );
        assert_eq!(rfc3339_millis(0), None);
        assert_eq!(rfc3339_millis(253_402_300_800_000), None, "year 10000");
        assert_eq!(rfc3339_millis(u128::MAX), None);
    }
}
