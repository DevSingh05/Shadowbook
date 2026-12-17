//! The public trade tape of a coin, kept from Shadowbook's websocket `trades` channel so
//! `get_order_flow` can measure who was aggressive over a window longer than the handful of
//! trades `recentTrades` returns.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// Trades kept per coin at most.
const MAX_TRADES: usize = 50_000;
/// Trades older than this (trade time) are dropped.
const KEEP_MS: u64 = 4 * 3_600_000;

/// One public trade; `buy` is the aggressor's side.
#[derive(Clone, Debug)]
pub struct Trade {
    pub time: u64,
    pub tid: u64,
    pub buy: bool,
    pub px: Decimal,
    pub sz: Decimal,
}

/// The tape of one coin.
#[derive(Debug, Default)]
pub struct Tape {
    /// Wall time the subscription started, ms.
    pub started_ms: u64,
    /// Oldest first.
    pub trades: VecDeque<Trade>,
    /// The last connection error, if the stream is down.
    pub error: Option<String>,
}

impl Tape {
    /// Adds trades not seen yet (by tid), keeping time order and the size bounds.
    pub fn add(&mut self, mut new: Vec<Trade>) {
        new.retain(|t| !self.trades.iter().rev().take(2000).any(|s| s.tid == t.tid));
        if new.is_empty() {
            return;
        }
        self.trades.extend(new);
        self.trades
            .make_contiguous()
            .sort_by_key(|t| (t.time, t.tid));
        let newest = self.trades.back().map_or(0, |t| t.time);
        while self.trades.len() > MAX_TRADES
            || self
                .trades
                .front()
                .is_some_and(|t| t.time + KEEP_MS < newest)
        {
            self.trades.pop_front();
        }
    }
}

/// Tapes by coin, shared with the subscription tasks.
pub type Tapes = Arc<Mutex<HashMap<String, Tape>>>;

/// A `trades` row (`side` `B` is an aggressive buy) as a [`Trade`].
pub fn parse(row: &Value) -> Option<Trade> {
    Some(Trade {
        time: row["time"].as_u64()?,
        tid: row["tid"].as_u64()?,
        buy: row["side"].as_str()? == "B",
        px: row["px"].as_str()?.parse().ok()?,
        sz: row["sz"].as_str()?.parse().ok()?,
    })
}

/// Starts keeping `coin`'s tape from `ws_url` unless it is kept already. Returns `true` when
/// this call started it. The task ends when the session (the last strong `Tapes`) is gone.
pub fn ensure(tapes: &Tapes, ws_url: &str, coin: &str, now_ms: u64) -> bool {
    {
        let Ok(mut map) = tapes.lock() else {
            return false;
        };
        if map.contains_key(coin) {
            return false;
        }
        map.insert(
            coin.to_string(),
            Tape {
                started_ms: now_ms,
                ..Tape::default()
            },
        );
    }
    let weak = Arc::downgrade(tapes);
    let (url, coin) = (ws_url.to_string(), coin.to_string());
    tokio::spawn(async move { follow(weak, url, coin).await });
    true
}

async fn follow(tapes: Weak<Mutex<HashMap<String, Tape>>>, url: String, coin: String) {
    let set_error = |e: Option<String>| {
        if let Some(t) = tapes.upgrade()
            && let Ok(mut map) = t.lock()
            && let Some(tape) = map.get_mut(&coin)
        {
            tape.error = e;
        }
    };
    loop {
        if tapes.strong_count() == 0 {
            return;
        }
        match tokio_tungstenite::connect_async(url.as_str()).await {
            Ok((mut ws, _)) => {
                let sub = json!({"method": "subscribe",
                                 "subscription": {"type": "trades", "coin": coin}});
                if ws
                    .send(Message::Text(sub.to_string().into()))
                    .await
                    .is_err()
                {
                    continue;
                }
                set_error(None);
                while let Some(msg) = ws.next().await {
                    let Some(tapes) = tapes.upgrade() else {
                        return;
                    };
                    let Ok(Message::Text(text)) = msg else {
                        if msg.is_err() {
                            break;
                        }
                        continue;
                    };
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if frame["channel"] != "trades" {
                        continue;
                    }
                    let rows: Vec<Trade> = frame["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|r| r["coin"] == coin.as_str())
                        .filter_map(parse)
                        .collect();
                    if let Ok(mut map) = tapes.lock()
                        && let Some(tape) = map.get_mut(&coin)
                    {
                        tape.add(rows);
                    }
                }
                set_error(Some("the trades stream closed; reconnecting".into()));
            }
            Err(e) => set_error(Some(format!("cannot open the trades stream: {e}"))),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
