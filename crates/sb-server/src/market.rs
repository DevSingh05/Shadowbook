//! Where market data comes from: the live mainnet feed, or a recording plus captured `/info`
//! responses when replaying.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use sb_core::AssetMeta;
use sb_feed::{FeedHandle, MarketCache};
use serde_json::Value;

use crate::candles::Tape;

/// A response from upstream (or from the fixtures standing in for it): status and body bytes,
/// passed on to the client unchanged.
#[derive(Clone, Debug)]
pub struct Upstream {
    /// HTTP status.
    pub status: u16,
    /// Body bytes exactly as received.
    pub body: Bytes,
}

impl Upstream {
    /// The `500` + `null` answer mainnet gives for a well-typed request it cannot serve.
    pub fn null_500() -> Self {
        Self {
            status: 500,
            body: Bytes::from_static(b"null"),
        }
    }
}

/// Captured `/info` request/response pairs used as the upstream of a replay.
#[derive(Debug, Default)]
pub struct Fixtures {
    by_request: Vec<(Value, Bytes)>,
    by_name: HashMap<String, Bytes>,
}

impl Fixtures {
    /// Loads every `<name>.request.json` / `<name>.response.json` pair of a directory. Bodies
    /// are re-serialized compactly (the captures are pretty-printed), keeping key order.
    pub fn load(dir: &Path) -> std::io::Result<Self> {
        let mut out = Self::default();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".response.json"))
            else {
                continue;
            };
            if name.starts_with('_') {
                continue;
            }
            let Ok(response) = serde_json::from_slice::<Value>(&std::fs::read(&path)?) else {
                continue;
            };
            let body = Bytes::from(serde_json::to_vec(&response).unwrap_or_default());
            let request_path = dir.join(format!("{name}.request.json"));
            if let Ok(bytes) = std::fs::read(&request_path)
                && let Ok(request) = serde_json::from_slice::<Value>(&bytes)
            {
                out.by_request.push((request, body.clone()));
            }
            out.by_name.insert(name.to_string(), body);
        }
        Ok(out)
    }

    /// The body captured under `name` (`meta`, `spotMeta`, `userFees__empty`, ...).
    pub fn named(&self, name: &str) -> Option<Bytes> {
        self.by_name.get(name).cloned()
    }

    /// The body captured for exactly this request (key order is ignored).
    pub fn exact(&self, request: &Value) -> Option<Bytes> {
        self.by_request
            .iter()
            .find(|(r, _)| r == request)
            .map(|(_, b)| b.clone())
    }

    fn lookup(&self, request: &Value) -> Option<Bytes> {
        // An explicit `null` means the same as an absent key (`"mantissa": null`).
        let mut request = request.clone();
        if let Some(obj) = request.as_object_mut() {
            obj.retain(|_, v| !v.is_null());
        }
        let request = &request;
        if let Some(b) = self.exact(request) {
            return Some(b);
        }
        // A parameterless request, or one that only names the first dex, falls back to the
        // capture named after its type.
        let obj = request.as_object()?;
        let ty = obj.get("type")?.as_str()?;
        let only_default_dex = obj
            .iter()
            .all(|(k, v)| k == "type" || (k == "dex" && (v.is_null() || v.as_str() == Some(""))));
        if only_default_dex {
            self.named(ty)
        } else {
            None
        }
    }
}

enum Kind {
    Live(FeedHandle),
    Replay(Fixtures, Arc<Tape>),
}

/// Why a coin cannot be traded right now.
#[derive(Debug, thiserror::Error)]
pub enum MarketError {
    /// Upstream does not know the coin.
    #[error("unknown coin {0}")]
    UnknownCoin(String),
    /// No book arrived in time, the feed is disconnected, or the coin's data is stale.
    #[error("no live market data for {coin}: {reason}")]
    Unavailable {
        /// The coin.
        coin: String,
        /// What is wrong.
        reason: String,
    },
    /// The coin is subscribed upstream, but its book has not arrived yet, is being resynced or
    /// is old, or the feed is reconnecting. Orders are refused; a websocket subscription is
    /// still taken, and its data flows once the book is current.
    #[error("no live market data for {coin}: {reason}")]
    Stale {
        /// The coin.
        coin: String,
        /// What is wrong.
        reason: String,
    },
}

/// The market-data side of the server.
pub struct Market {
    kind: Kind,
    cache: MarketCache,
    stale_after: Duration,
    timeout: Duration,
    max_coins: usize,
    memo: Mutex<HashMap<Vec<u8>, (Instant, Upstream)>>,
    fast: sb_feed::FastCtxs,
    all_dexs_ctxs: sb_feed::LatestFrame,
}

impl Market {
    /// Market data from the live feed.
    pub fn live(
        feed: FeedHandle,
        stale_after: Duration,
        timeout: Duration,
        max_coins: usize,
    ) -> Self {
        Self {
            max_coins,
            cache: feed.cache().clone(),
            fast: feed.fast_asset_ctxs().clone(),
            all_dexs_ctxs: feed.all_dexs_asset_ctxs().clone(),
            kind: Kind::Live(feed),
            stale_after,
            timeout,
            memo: Mutex::new(HashMap::new()),
        }
    }

    /// Market data from a replay: `cache` is filled by the replay task, `fixtures` answer what
    /// would otherwise be proxied.
    pub fn replay(cache: MarketCache, fixtures: Fixtures, timeout: Duration) -> Self {
        Self {
            kind: Kind::Replay(fixtures, Arc::default()),
            max_coins: usize::MAX,
            cache,
            stale_after: Duration::MAX,
            timeout,
            memo: Mutex::new(HashMap::new()),
            fast: sb_feed::FastCtxs::default(),
            all_dexs_ctxs: sb_feed::LatestFrame::default(),
        }
    }

    /// Upstream's `fastAssetCtxs` relay. In a replay it never connects, so it stays empty unless
    /// a test injects data.
    pub fn fast_asset_ctxs(&self) -> &sb_feed::FastCtxs {
        &self.fast
    }

    /// Upstream's `allDexsAssetCtxs` frames, relayed verbatim. Empty in a replay unless a test
    /// injects one.
    pub fn all_dexs_asset_ctxs(&self) -> &sb_feed::LatestFrame {
        &self.all_dexs_ctxs
    }

    /// True when running against a recording.
    pub fn is_replay(&self) -> bool {
        matches!(self.kind, Kind::Replay(..))
    }

    /// In a replay, the trades and funding settlements released to the engine so far, which
    /// answer `candleSnapshot` and `fundingHistory`. `None` live, where those are proxied.
    pub fn tape(&self) -> Option<&Arc<Tape>> {
        match &self.kind {
            Kind::Replay(_, tape) => Some(tape),
            Kind::Live(_) => None,
        }
    }

    /// The feed's cache of latest upstream state.
    pub fn cache(&self) -> &MarketCache {
        &self.cache
    }

    /// The replay fixtures, when replaying.
    pub fn fixtures(&self) -> Option<&Fixtures> {
        match &self.kind {
            Kind::Replay(f, _) => Some(f),
            Kind::Live(_) => None,
        }
    }

    /// The perp asset called `coin`, if the loaded meta has it.
    pub fn perp(&self, coin: &str) -> Option<AssetMeta> {
        self.asset(coin).filter(|a| !a.is_spot())
    }

    /// The perp or spot asset called `coin`, if the loaded metadata has it.
    pub fn asset(&self, coin: &str) -> Option<AssetMeta> {
        self.cache.assets().iter().find(|a| a.coin == coin).cloned()
    }

    /// The collateral token index of a perp dex (`""` = the first dex): `meta.collateralToken`.
    pub fn dex_collateral(&self, dex: &str) -> Option<u32> {
        let metas = self.cache.metas();
        if dex.is_empty() {
            return metas.first().map(|m| m.collateral_token);
        }
        metas
            .iter()
            .skip(1)
            .find(|m| {
                m.universe
                    .first()
                    .and_then(|a| a.name.split_once(':'))
                    .is_some_and(|(d, _)| d == dex)
            })
            .map(|m| m.collateral_token)
    }

    /// Names of the builder perp dexes (everything but the first dex), from the loaded meta.
    pub fn dex_names(&self) -> Vec<String> {
        self.cache
            .metas()
            .iter()
            .skip(1)
            .filter_map(|m| m.universe.first())
            .filter_map(|a| a.name.split_once(':').map(|(d, _)| d.to_string()))
            .collect()
    }

    /// True when `dex` names the first dex (`None` or `""`) or a known builder dex.
    pub fn dex_known(&self, dex: Option<&str>) -> bool {
        match dex {
            None | Some("") => true,
            Some(d) => self.dex_names().iter().any(|n| n == d),
        }
    }

    /// Makes sure `coin` is subscribed and has a current book, waiting for the first one.
    pub async fn ensure_coin(&self, coin: &str) -> Result<(), MarketError> {
        let unavailable = |reason: String| MarketError::Unavailable {
            coin: coin.to_string(),
            reason,
        };
        match &self.kind {
            Kind::Live(feed) => {
                let subscribed = feed.subscribed();
                if subscribed.len() >= self.max_coins && !subscribed.iter().any(|c| c == coin) {
                    return Err(unavailable(format!(
                        "the limit of {} subscribed coins is reached",
                        self.max_coins
                    )));
                }
                let stale = |reason: String| MarketError::Stale {
                    coin: coin.to_string(),
                    reason,
                };
                match tokio::time::timeout(self.timeout, feed.subscribe(coin)).await {
                    Err(_) => {
                        return Err(stale("timed out waiting for the first book".into()));
                    }
                    Ok(Err(sb_feed::FeedError::Rejected(_))) => {
                        return Err(MarketError::UnknownCoin(coin.to_string()));
                    }
                    Ok(Err(e)) => return Err(unavailable(e.to_string())),
                    Ok(Ok(())) => {}
                }
                self.fresh(coin).map_err(stale)
            }
            Kind::Replay(..) => {
                let deadline = Instant::now() + self.timeout.min(Duration::from_secs(5));
                loop {
                    if self.cache.book(coin).is_some() {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        return Err(unavailable("the recording has no book for it".into()));
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    /// Checks that the feed is connected and `coin` had a frame recently. Always passes in a
    /// replay, where the recording is the whole world.
    pub fn fresh(&self, coin: &str) -> Result<(), String> {
        let Kind::Live(feed) = &self.kind else {
            return Ok(());
        };
        if !feed.connected() {
            return Err("the upstream feed is disconnected".into());
        }
        let Some(c) = self.cache.coin(coin) else {
            return Err("no data received yet".into());
        };
        if c.book.is_none() {
            return Err("the book is being resynchronised".into());
        }
        let age = sb_feed::live::now_ms().saturating_sub(c.updated_local_ms);
        if u128::from(age) > self.stale_after.as_millis() {
            return Err(format!("last update was {age} ms ago"));
        }
        Ok(())
    }

    /// Answers a market-data request from upstream (bytes unchanged), or from the fixtures in a
    /// replay. Successful answers are remembered for `ttl`.
    pub async fn upstream(&self, request: &Value, ttl: Duration) -> Upstream {
        let key = serde_json::to_vec(request).unwrap_or_default();
        if !ttl.is_zero()
            && let Some((at, hit)) = self.memo_lock().get(&key)
            && at.elapsed() < ttl
        {
            return hit.clone();
        }
        let answer = match &self.kind {
            Kind::Replay(fixtures, _) => match fixtures.lookup(request) {
                Some(body) => Upstream { status: 200, body },
                None => Upstream::null_500(),
            },
            Kind::Live(feed) => match feed.rest().info_bytes(key.clone()).await {
                Ok((status, body)) => Upstream {
                    status,
                    body: Bytes::from(body),
                },
                Err(e) => {
                    tracing::warn!(error = %e, "upstream info request failed");
                    return Upstream {
                        status: 502,
                        body: Bytes::from_static(b"null"),
                    };
                }
            },
        };
        if answer.status == 200 && !ttl.is_zero() {
            let mut memo = self.memo_lock();
            if memo.len() > 512 {
                memo.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
            }
            memo.insert(key, (Instant::now(), answer.clone()));
        }
        answer
    }

    fn memo_lock(&self) -> std::sync::MutexGuard<'_, HashMap<Vec<u8>, (Instant, Upstream)>> {
        self.memo.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Feed status for the admin API.
    pub fn status(&self) -> Value {
        match &self.kind {
            Kind::Replay(..) => serde_json::json!({
                "mode": "replay",
                "coins": self.cache.coins(),
            }),
            Kind::Live(feed) => {
                let s = feed.stats();
                let now = sb_feed::live::now_ms();
                let coins: Vec<Value> = feed
                    .subscribed()
                    .into_iter()
                    .map(|c| {
                        let age = self
                            .cache
                            .coin(&c)
                            .map(|x| now.saturating_sub(x.updated_local_ms));
                        serde_json::json!({"coin": c, "ageMs": age, "fresh": self.fresh(&c).is_ok()})
                    })
                    .collect();
                let connection = |role: &str, s: &sb_feed::FeedStats| {
                    serde_json::json!({
                        "role": role,
                        "connected": s.connected,
                        "connects": s.connects,
                        "disconnects": s.disconnects,
                        "connectFailures": s.connect_failures,
                        "lastError": s.last_error,
                    })
                };
                // The upstream websocket opens on the first coin a request needs, so before
                // that `connected` is false without anything being wrong: `state` says which.
                let state = if feed.connected() {
                    "connected"
                } else if coins.is_empty() {
                    "idle"
                } else {
                    "disconnected"
                };
                let mut connections = vec![connection("primary", &s)];
                connections.extend(s.standby.as_deref().map(|b| connection("standby", b)));
                serde_json::json!({
                    "mode": "live",
                    "connected": feed.connected(),
                    "state": state,
                    "connections": connections,
                    "suppressedGaps": s.suppressed_gaps,
                    "duplicatesDropped": s.duplicates_dropped,
                    "connects": s.connects,
                    "disconnects": s.disconnects,
                    "connectFailures": s.connect_failures,
                    "resubscribes": s.resubscribes,
                    "rejected": s.rejected,
                    "lastError": s.last_error,
                    "events": s.core.events,
                    "gaps": s.core.gaps,
                    "coins": coins,
                })
            }
        }
    }

    /// Stops the live feed.
    pub async fn shutdown(&self) {
        if let Kind::Live(feed) = &self.kind {
            feed.shutdown().await;
        }
    }
}

/// The fixtures directory that belongs to a recording: `<recording dir>/../info`.
pub fn default_fixtures_dir(recording: &Path) -> PathBuf {
    recording
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("info"))
        .unwrap_or_else(|| PathBuf::from("info"))
}
