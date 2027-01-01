use chrono::{DateTime, Utc};
use eyre::{Context as _, bail, eyre};
use irys_types::UnixTimestamp;
use irys_types::storage_pricing::{
    Amount,
    phantoms::{IrysPrice, Usd},
};
use reqwest::Client;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr as _;

const CMC_QUOTES_URL: &str = "https://pro-api.coinmarketcap.com/v2/cryptocurrency/quotes/latest";

#[derive(Debug, Clone)]
pub struct CoinMarketCapOracle {
    client: Client,
    api_key: String,
    id: String,
    url: String,
}

impl CoinMarketCapOracle {
    /// Create a new CoinMarketCap oracle client
    #[must_use]
    pub fn new(api_key: String, id: String) -> Self {
        Self::new_with_url(api_key, id, CMC_QUOTES_URL.to_owned())
    }

    fn new_with_url(api_key: String, id: String, url: String) -> Self {
        let client = crate::build_http_client();
        Self {
            client,
            api_key,
            id,
            url,
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn current_price(&self) -> eyre::Result<CoinMarketCapQuote> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            "X-CMC_PRO_API_KEY",
            HeaderValue::from_str(&self.api_key).context("invalid API key header value")?,
        );

        let params: Vec<(String, String)> = vec![
            ("id".to_string(), self.id.clone()),
            ("convert".to_string(), "USD".to_string()),
        ];

        let resp = self
            .client
            .get(&self.url)
            .headers(headers)
            .query(&params)
            .send()
            .await
            .context("failed to call CoinMarketCap API")?;

        if !resp.status().is_success() {
            bail!("CoinMarketCap API returned HTTP status {}", resp.status());
        }

        let bytes = crate::read_capped_body(resp)
            .await
            .context("failed to read CMC response body")?;
        let body: CoinMarketCapResponse =
            serde_json::from_slice(&bytes).context("failed to parse CMC JSON body")?;

        if let Some(status) = &body.status
            && status.error_code != 0
        {
            let msg = status.error_message.as_deref().unwrap_or("unknown error");
            bail!("CoinMarketCap API error {}: {}", status.error_code, msg);
        }

        let quote = extract_quote_from_cmc(&body, "USD", &self.id)
            .context("failed to extract USD quote from CMC response")?;

        let amount = Amount::<(IrysPrice, Usd)>::token(quote.price)
            .context("failed to convert price to Amount")?;
        crate::reject_zero_price(amount)?;
        let last_updated = chrono_to_unix_timestamp(quote.last_updated);
        crate::reject_future_timestamp(last_updated)?;

        Ok(CoinMarketCapQuote {
            amount,
            last_updated,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CoinMarketCapQuote {
    /// Latest price converted into an `Amount`.
    pub amount: Amount<(IrysPrice, Usd)>,
    /// Timestamp reported by CoinMarketCap (seconds since UNIX epoch).
    pub last_updated: UnixTimestamp,
}

#[derive(Debug, Deserialize)]
struct CoinMarketCapResponse {
    status: Option<CoinMarketCapStatus>,
    data: HashMap<String, CmcAsset>,
}

#[derive(Debug, Deserialize)]
struct CoinMarketCapStatus {
    error_code: i64,
    error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CmcAsset {
    #[serde(default)]
    quote: HashMap<String, CmcQuoteCurrency>,
}

#[derive(Debug, Deserialize)]
struct CmcQuoteCurrency {
    #[serde(deserialize_with = "deserialize_decimal")]
    price: Decimal,
    #[serde(rename = "last_updated", deserialize_with = "deserialize_datetime")]
    last_updated: DateTime<Utc>,
}

#[derive(Debug)]
struct ExtractedQuote {
    price: Decimal,
    last_updated: DateTime<Utc>,
}

fn extract_quote_from_cmc(
    response: &CoinMarketCapResponse,
    convert: &str,
    id: &str,
) -> eyre::Result<ExtractedQuote> {
    let convert_key = if convert.is_empty() {
        "USD".to_string()
    } else {
        convert.to_uppercase()
    };

    let asset = response
        .data
        .get(id)
        .ok_or_else(|| eyre!("missing CoinMarketCap id {}", id))?;

    let quote = asset
        .quote
        .get(&convert_key)
        .ok_or_else(|| eyre!("missing quote for currency {}", convert_key))?;

    Ok(ExtractedQuote {
        price: quote.price,
        last_updated: quote.last_updated,
    })
}

fn chrono_to_unix_timestamp(dt: DateTime<Utc>) -> UnixTimestamp {
    UnixTimestamp::from_secs(u64::try_from(dt.timestamp()).unwrap_or(0))
}

fn deserialize_decimal<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Number(n) => Decimal::from_str(&n.to_string()).map_err(serde::de::Error::custom),
        Value::String(s) => Decimal::from_str(&s).map_err(serde::de::Error::custom),
        other => Err(serde::de::Error::custom(format!(
            "expected number or string for Decimal, found {other}"
        ))),
    }
}

fn deserialize_datetime<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    DateTime::parse_from_rfc3339(&s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(serde::de::Error::custom)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "simpler tests")]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use rust_decimal_macros::dec;

    #[test]
    fn parse_sample_response() {
        let sample = r#"{
"data": {
"1": {
"id": 1,
"name": "Bitcoin",
"symbol": "BTC",
"slug": "bitcoin",
"is_active": 1,
"is_fiat": 0,
"circulating_supply": 17199862,
"total_supply": 17199862,
"max_supply": 21000000,
"date_added": "2013-04-28T00:00:00.000Z",
"num_market_pairs": 331,
"cmc_rank": 1,
"last_updated": "2018-08-09T21:56:28.000Z",
"tags": [
"mineable"
],
"platform": null,
"self_reported_circulating_supply": null,
"self_reported_market_cap": null,
"quote": {
"USD": {
"price": 6602.60701122,
"volume_24h": 4314444687.5194,
"volume_change_24h": -0.152774,
"percent_change_1h": 0.988615,
"percent_change_24h": 4.37185,
"percent_change_7d": -12.1352,
"percent_change_30d": -12.1352,
"market_cap": 852164659250.2758,
"market_cap_dominance": 51,
"fully_diluted_market_cap": 952835089431.14,
"last_updated": "2018-08-09T21:56:28.000Z"
}
}
}
},
"status": {
"timestamp": "2025-10-13T00:00:34.078Z",
"error_code": 0,
"error_message": "",
"elapsed": 10,
"credit_count": 1,
"notice": ""
}
}"#;

        let response: CoinMarketCapResponse = serde_json::from_str(sample).unwrap();
        let quote =
            extract_quote_from_cmc(&response, "USD", "1").expect("quote should be available");
        assert_eq!(quote.price, dec!(6602.60701122));
        let expected_dt = DateTime::parse_from_rfc3339("2018-08-09T21:56:28.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let expected = chrono_to_unix_timestamp(expected_dt);
        let actual = chrono_to_unix_timestamp(quote.last_updated);
        assert_eq!(actual, expected);
    }

    #[rstest::rstest]
    #[case::found("302 Found")]
    #[case::temporary_redirect("307 Temporary Redirect")]
    #[tokio::test]
    async fn current_price_rejects_redirects_without_leaking_api_key(
        #[case] status_line: &'static str,
    ) {
        let now = Utc::now().to_rfc3339();
        let forged_quote = format!(
            r#"{{"status":{{"error_code":0}},"data":{{"1":{{"quote":{{"USD":{{"price":999.0,"last_updated":"{now}"}}}}}}}}}}"#
        );
        let pair = crate::test_http::RedirectPair::spawn(status_line, forged_quote).await;
        let oracle = CoinMarketCapOracle::new_with_url(
            "secret-cmc-key".to_owned(),
            "1".to_owned(),
            pair.origin_url.clone(),
        );

        let err = oracle
            .current_price()
            .await
            .expect_err("redirect must be rejected");
        assert!(
            err.to_string()
                .contains("CoinMarketCap API returned HTTP status"),
            "unexpected error: {err:#}"
        );
        assert_eq!(pair.target_hits(), 0, "redirect target must not be queried");
        assert!(
            pair.target_requests().is_empty(),
            "X-CMC_PRO_API_KEY must never be forwarded"
        );
    }
}

#[cfg(test)]
mod extract_quote_tests {
    use super::*;
    use chrono::Utc;
    use rust_decimal_macros::dec;

    fn build_response(asset_id: &str, currency: &str, price: Decimal) -> CoinMarketCapResponse {
        let mut quote_map = HashMap::new();
        quote_map.insert(
            currency.to_string(),
            CmcQuoteCurrency {
                price,
                last_updated: Utc::now(),
            },
        );
        let mut data = HashMap::new();
        data.insert(asset_id.to_string(), CmcAsset { quote: quote_map });
        CoinMarketCapResponse { status: None, data }
    }

    #[test]
    fn test_extract_quote_empty_data() {
        let response = CoinMarketCapResponse {
            status: None,
            data: HashMap::new(),
        };
        let result = extract_quote_from_cmc(&response, "USD", "1");
        assert!(result.is_err(), "expected error for empty data map");
    }

    #[test]
    fn test_extract_quote_missing_currency() {
        let response = build_response("1", "USD", dec!(100.0));
        let result = extract_quote_from_cmc(&response, "EUR", "1");
        assert!(
            result.is_err(),
            "expected error when requesting non-existent currency"
        );
    }

    #[test]
    fn test_extract_quote_missing_asset_id() {
        let response = build_response("1", "USD", dec!(100.0));
        let result = extract_quote_from_cmc(&response, "USD", "999");
        assert!(
            result.is_err(),
            "expected error when requesting non-existent asset id"
        );
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "simpler tests")]
mod deserialize_tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::standard_rfc3339("\"2024-01-15T10:30:00.000Z\"", true)]
    #[case::no_fractional_seconds("\"2024-01-15T10:30:00Z\"", true)]
    #[case::with_offset("\"2024-01-15T10:30:00+00:00\"", true)]
    #[case::invalid_format("\"not-a-date\"", false)]
    #[case::empty_string("\"\"", false)]
    fn test_deserialize_datetime_formats(#[case] json_input: &str, #[case] should_succeed: bool) {
        let result: Result<DateTime<Utc>, _> = serde_json::from_str(&format!(
            "{{\"dt\": {json_input}}}"
        ))
        .and_then(|v: serde_json::Value| {
            deserialize_datetime(v.get("dt").unwrap().clone()).map_err(serde::de::Error::custom)
        });
        assert_eq!(
            result.is_ok(),
            should_succeed,
            "input={json_input}, result={result:?}"
        );
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    // chrono's DateTime::from_timestamp supports up to year ~262143 (8_210_298_412_799 secs)
    const CHRONO_MAX_SECS: i64 = 8_210_298_412_799;

    #[test]
    fn chrono_to_unix_timestamp_negative_clamps_to_zero() {
        let dt = DateTime::from_timestamp(-1, 0).expect("valid negative timestamp");
        let result = chrono_to_unix_timestamp(dt);
        assert_eq!(result, UnixTimestamp::from_secs(0));
    }

    proptest! {
        #[test]
        fn prop_chrono_to_unix_timestamp_non_negative(ts in 0_i64..=CHRONO_MAX_SECS) {
            if let Some(dt) = DateTime::from_timestamp(ts, 0) {
                let result = chrono_to_unix_timestamp(dt);
                let expected = u64::try_from(ts).expect("ts is non-negative");
                prop_assert_eq!(result, UnixTimestamp::from_secs(expected));
            }
        }
    }
}
