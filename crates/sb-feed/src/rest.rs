//! Read-only `POST /info` client. The feed never calls `/exchange` and never signs anything.

use std::time::Duration;

use sb_types::InfoRequest;
use sb_types::common::L2Book;
use sb_types::info::{FundingHistoryEntry, Meta, MetaAndAssetCtxs};
use serde::de::DeserializeOwned;

use crate::error::FeedError;

/// A cheaply cloneable client for the public info endpoint.
#[derive(Debug, Clone)]
pub struct RestClient {
    http: reqwest::Client,
    info_url: String,
}

impl RestClient {
    /// A client for `{base_url}/info`.
    pub fn new(base_url: &str, user_agent: &str, timeout: Duration) -> Result<Self, FeedError> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(timeout)
            .build()
            .map_err(|e| FeedError::Http(e.to_string()))?;
        Ok(Self {
            http,
            info_url: format!("{}/info", base_url.trim_end_matches('/')),
        })
    }

    /// A transport failure as `POST <url>: <error>: <cause>: ...`. reqwest's own `Display` stops
    /// at "error sending request"; the cause (DNS, refused, timeout, TLS) is in its source chain.
    fn transport(&self, e: &reqwest::Error) -> FeedError {
        let mut what = format!("POST {}", self.info_url);
        for part in error_chain(e) {
            what.push_str(": ");
            what.push_str(&part);
        }
        FeedError::Http(what)
    }

    /// Sends any info request body and returns the response body unchanged. This is what the
    /// server uses to proxy market-data requests it cannot answer from the cache.
    pub async fn info_raw(&self, body: &serde_json::Value) -> Result<serde_json::Value, FeedError> {
        self.post(body).await
    }

    /// Sends an info request body as it is and returns the upstream HTTP status and the response
    /// bytes untouched (nothing is parsed or re-serialized). Non-success statuses are returned,
    /// not turned into errors, so a proxy can pass them on; only transport failures are errors.
    pub async fn info_bytes(&self, body: Vec<u8>) -> Result<(u16, Vec<u8>), FeedError> {
        let resp = self
            .http
            .post(&self.info_url)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| self.transport(&e))?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| self.transport(&e))?;
        Ok((status, bytes.to_vec()))
    }

    /// Sends a typed info request and parses the response as `T`.
    pub async fn info<T: DeserializeOwned>(&self, request: &InfoRequest) -> Result<T, FeedError> {
        self.post(request).await
    }

    async fn post<B: serde::Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        body: &B,
    ) -> Result<T, FeedError> {
        let resp = self
            .http
            .post(&self.info_url)
            .json(body)
            .send()
            .await
            .map_err(|e| self.transport(&e))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| self.transport(&e))?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            let text: String = text.chars().take(200).collect();
            return Err(FeedError::Http(format!(
                "POST {} answered {status}: {text}",
                self.info_url
            )));
        }
        serde_json::from_slice(&bytes).map_err(|e| FeedError::Decode(e.to_string()))
    }

    /// `meta` of one perp dex (`None` = the first dex).
    pub async fn meta(&self, dex: Option<&str>) -> Result<Meta, FeedError> {
        self.info(&InfoRequest::Meta {
            dex: dex.map(str::to_string),
        })
        .await
    }

    /// `allPerpMetas`: one `meta` per perp dex, position = perp dex index.
    pub async fn all_perp_metas(&self) -> Result<Vec<Meta>, FeedError> {
        self.info(&InfoRequest::AllPerpMetas).await
    }

    /// `outcomeMeta`: HIP-4 outcome (prediction) markets, as raw JSON.
    pub async fn outcome_meta(&self) -> Result<serde_json::Value, FeedError> {
        self.post(&serde_json::json!({"type": "outcomeMeta"})).await
    }

    /// `settledOutcome`: the settle fraction of a settled HIP-4 outcome, `None` while unsettled
    /// or when the answer has none.
    pub async fn settled_outcome(
        &self,
        outcome: u64,
    ) -> Result<Option<rust_decimal::Decimal>, FeedError> {
        let v: serde_json::Value = self
            .post(&serde_json::json!({"type": "settledOutcome", "outcome": outcome}))
            .await?;
        Ok(v["settleFraction"].as_str().and_then(|f| f.parse().ok()))
    }

    /// `spotMeta`: spot pairs and tokens.
    pub async fn spot_meta(&self) -> Result<sb_types::info::SpotMeta, FeedError> {
        self.info(&InfoRequest::SpotMeta).await
    }

    /// `metaAndAssetCtxs` of one perp dex.
    pub async fn meta_and_asset_ctxs(
        &self,
        dex: Option<&str>,
    ) -> Result<MetaAndAssetCtxs, FeedError> {
        self.info(&InfoRequest::MetaAndAssetCtxs {
            dex: dex.map(str::to_string),
        })
        .await
    }

    /// `fundingHistory` rows of a coin from `start_ms`, oldest first (at most 500).
    pub async fn funding_history(
        &self,
        coin: &str,
        start_ms: u64,
        end_ms: Option<u64>,
    ) -> Result<Vec<FundingHistoryEntry>, FeedError> {
        self.info(&InfoRequest::FundingHistory {
            coin: coin.to_string(),
            start_time: start_ms,
            end_time: end_ms,
        })
        .await
    }

    /// The full-precision `l2Book` of a coin.
    pub async fn l2_book(&self, coin: &str) -> Result<L2Book, FeedError> {
        self.info(&InfoRequest::L2Book {
            coin: coin.to_string(),
            n_sig_figs: None,
            mantissa: None,
        })
        .await
    }
}

/// The messages of `e` and its sources, outermost first, without the URL reqwest appends and
/// without a message repeated by the next source.
pub(crate) fn error_chain(e: &(dyn std::error::Error + 'static)) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut next = Some(e);
    while let Some(err) = next {
        let mut msg = err.to_string();
        // reqwest writes "<kind> for url (<url>)"; the URL is already at the front.
        if let Some(i) = msg.find(" for url (") {
            msg.truncate(i);
        }
        if !msg.is_empty() && parts.last() != Some(&msg) {
            parts.push(msg);
        }
        next = err.source();
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_refused_connection_names_the_url_and_the_cause() {
        // Bind and drop a listener: the port is free, so connecting to it is refused.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let base = format!("http://127.0.0.1:{port}");
        let client = RestClient::new(&base, "test", Duration::from_secs(5)).unwrap();
        let err = client.meta(None).await.unwrap_err().to_string();
        assert!(
            err.starts_with(&format!("http: POST {base}/info: ")),
            "{err}"
        );
        assert!(err.contains("error sending request"), "{err}");
        // The cause below reqwest's own message, not just "error sending request".
        let tail = err.split("error sending request").nth(1).unwrap_or("");
        assert!(tail.len() > 2, "no cause in {err}");
        assert!(!err.contains("for url"), "URL repeated: {err}");
    }
}
