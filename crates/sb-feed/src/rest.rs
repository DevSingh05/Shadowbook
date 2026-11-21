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
            .map_err(|e| FeedError::Http(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| FeedError::Http(e.without_url().to_string()))?;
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
            .map_err(|e| FeedError::Http(e.without_url().to_string()))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| FeedError::Http(e.without_url().to_string()))?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            let text: String = text.chars().take(200).collect();
            return Err(FeedError::Http(format!("status {status}: {text}")));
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
