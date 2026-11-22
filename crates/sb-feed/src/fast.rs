//! Relays of upstream market-data channels. [`FastCtxs`] keeps `fastAssetCtxs`: every coin's `markPx` and `midPx`, across all
//! perp dexes, spot pairs and outcomes, about once a second.
//!
//! Building the same map from `/info` would mean a `metaAndAssetCtxs` (weight 20) per dex every
//! second, far past the IP's 1200-per-minute budget. A websocket subscription costs no weight,
//! so the first local subscriber starts one upstream connection that keeps the latest map; it
//! stays up (reconnecting with backoff) for the life of the process. These prices are public
//! market data that paper trading cannot move, so relaying them is exact.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use sb_types::ws::{ClientMessage, Subscription};
use serde_json::{Map, Value};
use tokio_tungstenite::tungstenite::Message;

/// One coin's fields as upstream sends them (`markPx`, `midPx`; a value may be `null`).
pub type Fields = Map<String, Value>;

/// Interval of the keep-alive ping (upstream closes a connection silent for 60 s).
const PING_EVERY: Duration = Duration::from_secs(30);
/// A connection that delivers nothing for this long is considered dead and replaced.
const STALE_AFTER: Duration = Duration::from_secs(20);

#[derive(Debug, Default)]
struct Inner {
    url: String,
    user_agent: String,
    connect_timeout: Duration,
    started: AtomicBool,
    /// The latest full map; `None` until the first snapshot arrives.
    map: Mutex<Option<HashMap<String, Fields>>>,
}

/// The relay. Cloning shares the same connection and map.
#[derive(Debug, Clone, Default)]
pub struct FastCtxs {
    inner: Arc<Inner>,
}

impl FastCtxs {
    /// A relay for the websocket at `url`; nothing connects until [`FastCtxs::start`].
    pub fn new(url: &str, user_agent: &str, connect_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                url: url.to_string(),
                user_agent: user_agent.to_string(),
                connect_timeout,
                ..Inner::default()
            }),
        }
    }

    /// Starts the upstream connection on the current runtime, once; later calls do nothing.
    pub fn start(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) || self.inner.url.is_empty() {
            return;
        }
        tokio::spawn(run(self.inner.clone()));
    }

    /// Whether [`FastCtxs::start`] can connect anywhere (false for the default relay).
    pub fn can_connect(&self) -> bool {
        !self.inner.url.is_empty()
    }

    /// A copy of the latest map, or `None` before the first snapshot.
    pub fn snapshot(&self) -> Option<HashMap<String, Fields>> {
        self.inner
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Merges one upstream payload. The first of a connection replaces the map (it is the full
    /// map); later ones overwrite only the fields they carry.
    fn apply(&self, update: HashMap<String, Fields>, full: bool) {
        apply(&self.inner, update, full);
    }

    /// Seeds the map as if upstream had sent `update` (tests).
    #[doc(hidden)]
    pub fn inject(&self, update: HashMap<String, Fields>, full: bool) {
        self.apply(update, full);
    }
}

fn apply(inner: &Inner, update: HashMap<String, Fields>, full: bool) {
    let mut map = inner.map.lock().unwrap_or_else(|e| e.into_inner());
    match map.as_mut() {
        Some(m) if !full => {
            for (coin, fields) in update {
                m.entry(coin).or_default().extend(fields);
            }
        }
        _ => *map = Some(update),
    }
}

/// The fields of `now` that differ from `sent`, per coin, and records them in `sent`.
pub fn diff(
    sent: &mut HashMap<String, Fields>,
    now: &HashMap<String, Fields>,
) -> HashMap<String, Fields> {
    let mut out = HashMap::new();
    for (coin, fields) in now {
        let had = sent.entry(coin.clone()).or_default();
        let mut changed = Fields::new();
        for (k, v) in fields {
            if had.get(k) != Some(v) {
                had.insert(k.clone(), v.clone());
                changed.insert(k.clone(), v.clone());
            }
        }
        if !changed.is_empty() {
            out.insert(coin.clone(), changed);
        }
    }
    out
}

async fn run(inner: Arc<Inner>) {
    let mut full = true;
    relay(
        &inner.url,
        &inner.user_agent,
        inner.connect_timeout,
        Subscription::FastAssetCtxs,
        |_, v, first| {
            if first {
                full = true;
            }
            let Some(data) = v.get("data").and_then(Value::as_str) else {
                return;
            };
            match sb_types::compress::decode::<HashMap<String, Fields>>(data) {
                Ok(update) => {
                    apply(&inner, update, full);
                    full = false;
                }
                Err(e) => tracing::warn!(error = %e, "undecodable fastAssetCtxs frame"),
            }
        },
    )
    .await;
}

/// The latest frame of an upstream channel that sends its full state each time (for example
/// `allDexsAssetCtxs`, every dex's contexts about every 12 s), kept verbatim for re-sending.
#[derive(Debug, Clone, Default)]
pub struct LatestFrame {
    inner: Arc<LatestInner>,
}

#[derive(Debug, Default)]
struct LatestInner {
    url: String,
    user_agent: String,
    connect_timeout: Duration,
    sub: Option<Subscription>,
    started: AtomicBool,
    /// Sequence number (from 1) and text of the latest frame.
    latest: Mutex<Option<(u64, Arc<str>)>>,
}

impl LatestFrame {
    /// A relay of `sub` on the websocket at `url`; nothing connects until [`LatestFrame::start`].
    pub fn new(url: &str, user_agent: &str, connect_timeout: Duration, sub: Subscription) -> Self {
        Self {
            inner: Arc::new(LatestInner {
                url: url.to_string(),
                user_agent: user_agent.to_string(),
                connect_timeout,
                sub: Some(sub),
                ..LatestInner::default()
            }),
        }
    }

    /// Whether [`LatestFrame::start`] can connect anywhere (false for the default relay).
    pub fn can_connect(&self) -> bool {
        !self.inner.url.is_empty() && self.inner.sub.is_some()
    }

    /// Starts the upstream connection on the current runtime, once.
    pub fn start(&self) {
        if !self.can_connect() || self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let Some(sub) = inner.sub.clone() else { return };
            relay(
                &inner.url,
                &inner.user_agent,
                inner.connect_timeout,
                sub,
                |raw, _, _| store(&inner, raw.to_string()),
            )
            .await;
        });
    }

    /// The latest frame and its sequence number, or `None` before the first.
    pub fn latest(&self) -> Option<(u64, Arc<str>)> {
        self.inner
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stores `text` as if upstream had sent it (tests).
    #[doc(hidden)]
    pub fn inject(&self, text: &str) {
        store(&self.inner, text.to_string());
    }
}

fn store(inner: &LatestInner, text: String) {
    let mut latest = inner.latest.lock().unwrap_or_else(|e| e.into_inner());
    let seq = latest.as_ref().map_or(1, |l| l.0 + 1);
    *latest = Some((seq, Arc::from(text)));
}

/// Keeps one upstream subscription to `sub` alive forever, reconnecting with backoff, and hands
/// every frame of its channel to `on_frame` as raw text and parsed (with `true` for the first
/// frame of a connection).
async fn relay(
    url: &str,
    user_agent: &str,
    connect_timeout: Duration,
    sub: Subscription,
    mut on_frame: impl FnMut(&str, &Value, bool),
) {
    let channel = serde_json::to_value(&sub)
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let text =
        serde_json::to_string(&ClientMessage::Subscribe { subscription: sub }).unwrap_or_default();
    let mut backoff = Duration::from_millis(500);
    loop {
        match session(
            url,
            user_agent,
            connect_timeout,
            &text,
            &channel,
            &mut on_frame,
        )
        .await
        {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(e) => tracing::warn!(error = %e, channel, "relay upstream connection failed"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// One upstream connection, until it fails or goes quiet.
async fn session(
    url: &str,
    user_agent: &str,
    connect_timeout: Duration,
    subscribe: &str,
    channel: &str,
    on_frame: &mut impl FnMut(&str, &Value, bool),
) -> Result<(), String> {
    let mut ws = crate::live::connect_ws(url, user_agent, connect_timeout).await?;
    ws.send(Message::text(subscribe))
        .await
        .map_err(|e| e.to_string())?;
    let mut first = true;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        tokio::select! {
            _ = ping.tick() => {
                ws.send(Message::text(r#"{"method":"ping"}"#))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            msg = tokio::time::timeout(STALE_AFTER, ws.next()) => {
                let text = match msg {
                    Err(_) => return Err("no frame for 20 s".to_string()),
                    Ok(None) => return Ok(()),
                    Ok(Some(Err(e))) => return Err(e.to_string()),
                    Ok(Some(Ok(Message::Text(t)))) => t,
                    Ok(Some(Ok(Message::Close(_)))) => return Ok(()),
                    Ok(Some(Ok(_))) => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if v.get("channel").and_then(Value::as_str) != Some(channel) {
                    continue;
                }
                on_frame(text.as_str(), &v, first);
                first = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(v: Value) -> HashMap<String, Fields> {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn deltas_merge_and_diff_reports_only_changes() {
        let f = FastCtxs::default();
        assert!(f.snapshot().is_none());
        f.inject(
            m(json!({"BTC": {"markPx": "1", "midPx": "1.5"}, "@1": {"markPx": "2", "midPx": null}})),
            true,
        );
        let mut sent = HashMap::new();
        assert_eq!(diff(&mut sent, &f.snapshot().unwrap()).len(), 2);
        f.inject(m(json!({"BTC": {"midPx": "1.6"}})), false);
        let d = diff(&mut sent, &f.snapshot().unwrap());
        assert_eq!(d, m(json!({"BTC": {"midPx": "1.6"}})));
        assert!(diff(&mut sent, &f.snapshot().unwrap()).is_empty());
        // A reconnect's snapshot replaces the map.
        f.inject(m(json!({"ETH": {"markPx": "3"}})), true);
        assert_eq!(f.snapshot().unwrap().len(), 1);
    }
}
