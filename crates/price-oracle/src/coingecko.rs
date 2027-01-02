//! CoinGecko oracle integration.
//!
//! API reference: https://docs.coingecko.com/reference/simple-price
//! Coin ids can be retrieved from https://docs.coingecko.com/reference/coins-list
//! Demo API key behaviour is documented at https://docs.coingecko.com/v3.0.1/reference/introduction

use eyre::{Context as _, bail, eyre};
use irys_types::UnixTimestamp;
use irys_types::storage_pricing::{
    Amount,
    phantoms::{IrysPrice, Usd},
};
use reqwest::Client;
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone)]
pub struct CoinGeckoOracle {
    client: Client,
    api_key: String,
    api_key_header: HeaderName,
    coin_id: String,
    url: Arc<String>,
}

impl CoinGeckoOracle {
    #[must_use]
    pub fn new(api_key: String, coin_id: String, use_demo_api: bool) -> Self {
        let base_url = if use_demo_api {
            "https://api.coingecko.com/api/v3"
        } else {
            "https://pro-api.coingecko.com/api/v3"
        };
        let url = format!("{base_url}/simple/price");
        Self::new_with_url(api_key, coin_id, use_demo_api, url)
    }

    fn new_with_url(api_key: String, coin_id: String, use_demo_api: bool, url: String) -> Self {
        let client = crate::build_http_client();
        let api_key_header = if use_demo_api {
            HeaderName::from_static("x-cg-demo-api-key")
        } else {
            HeaderName::from_static("x-cg-pro-api-key")
        };

        Self {
            client,
            api_key,
            api_key_header,
            coin_id,
            url: Arc::new(url),
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn current_price(&self) -> eyre::Result<CoinGeckoQuote> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            self.api_key_header.clone(),
            HeaderValue::from_str(&self.api_key).context("invalid API key header value")?,
        );

        let resp = self
            .client
            .get(&*self.url)
            .headers(headers)
            .query(&[
                ("ids", self.coin_id.clone()),
                ("vs_currencies", "usd".to_string()),
                ("include_last_updated_at", "true".to_string()),
            ])
            .send()
            .await
            .context("failed to call CoinGecko API")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = crate::read_capped_body(resp)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            bail!(
                "CoinGecko API returned HTTP status {} {} {}",
                self.url,
                status,
                body
            );
        }

        let bytes = crate::read_capped_body(resp)
            .await
            .context("failed to read CoinGecko response body")?;
        let body: HashMap<String, SimplePriceData> =
            serde_json::from_slice(&bytes).context("failed to parse CoinGecko JSON body")?;

        let entry = body
            .get(&self.coin_id)
            .ok_or_else(|| eyre!("coin id {} missing in CoinGecko response", self.coin_id))?;

        let amount = Amount::<(IrysPrice, Usd)>::token(entry.usd)
            .context("failed to convert price to Amount")?;
        crate::reject_zero_price(amount)?;

        let last_updated = entry
            .last_updated_at
            .ok_or_else(|| eyre!("updated_at field missing"))?;
        let last_updated = UnixTimestamp::from_secs(last_updated);
        crate::reject_future_timestamp(last_updated)?;

        Ok(CoinGeckoQuote {
            amount,
            last_updated,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CoinGeckoQuote {
    /// Latest price converted into an `Amount`.
    pub amount: Amount<(IrysPrice, Usd)>,
    /// Timestamp reported by CoinGecko (seconds since UNIX epoch).
    pub last_updated: UnixTimestamp,
}

#[derive(Debug, Deserialize)]
struct SimplePriceData {
    #[serde(with = "rust_decimal::serde::float")]
    usd: Decimal,
    #[serde(default)]
    last_updated_at: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use std::collections::HashMap;

    #[test]
    fn parse_sample_response() {
        let sample = r#"{
  "bitcoin": {
    "usd": 67187.3358936566,
    "last_updated_at": 1711356300
  }
}"#;
        let parsed: HashMap<String, SimplePriceData> =
            serde_json::from_str(sample).expect("valid sample");
        let entry = parsed.get("bitcoin").unwrap();
        assert_eq!(entry.usd, dec!(67187.3358936566));
        assert_eq!(entry.last_updated_at, Some(1711356300));
        let amount = Amount::<(IrysPrice, Usd)>::token(entry.usd).unwrap();
        assert_eq!(amount.token_to_decimal().unwrap(), dec!(67187.3358936566));
    }

    #[rstest]
    #[case::found_pro("302 Found", false)]
    #[case::found_demo("302 Found", true)]
    #[case::temporary_redirect_pro("307 Temporary Redirect", false)]
    #[case::temporary_redirect_demo("307 Temporary Redirect", true)]
    #[tokio::test]
    async fn current_price_rejects_redirects_without_leaking_api_key(
        #[case] status_line: &'static str,
        #[case] use_demo_api: bool,
    ) {
        let now = UnixTimestamp::now().expect("system clock").as_secs();
        let forged_quote = format!(r#"{{"irys":{{"usd":999.0,"last_updated_at":{now}}}}}"#);
        let pair = crate::test_http::RedirectPair::spawn(status_line, forged_quote).await;
        let oracle = CoinGeckoOracle::new_with_url(
            "secret-coingecko-key".to_owned(),
            "irys".to_owned(),
            use_demo_api,
            pair.origin_url.clone(),
        );

        let err = oracle
            .current_price()
            .await
            .expect_err("redirect must be rejected");
        assert!(
            err.to_string()
                .contains("CoinGecko API returned HTTP status"),
            "unexpected error: {err:#}"
        );
        assert_eq!(pair.target_hits(), 0, "redirect target must not be queried");
        assert!(
            pair.target_requests().is_empty(),
            "API-key header must never be forwarded"
        );
    }
}
