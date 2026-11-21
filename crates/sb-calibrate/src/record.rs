//! `record`: one coin's public market data plus the public orders and fills of a few makers.
//!
//! Lines use the `fixtures/ws/*.all.jsonl` format (`{"recv_ms": <f64>, "msg": <frame>}`), so
//! `sb_feed::replay` can turn the market frames back into the engine's events. User frames are
//! filtered to the recorded coin before writing (a market maker's `orderUpdates` cover every coin
//! it quotes). One extra line per selection, channel `sbCalibrate`, lists the followed wallets.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

pub struct RecordConfig {
    pub coin: String,
    pub out: PathBuf,
    pub duration_secs: u64,
    pub warmup_secs: u64,
    pub max_users: usize,
    pub skip_top: usize,
    pub ws_url: String,
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn sub(s: Value) -> String {
    json!({"method": "subscribe", "subscription": s}).to_string()
}

fn market_subs(coin: &str) -> Vec<String> {
    vec![
        sub(json!({"type": "l2", "c": coin})),
        sub(json!({"type": "l2Book", "coin": coin})),
        sub(json!({"type": "bbo", "coin": coin})),
        sub(json!({"type": "trades", "coin": coin})),
        sub(json!({"type": "activeAssetCtx", "coin": coin})),
    ]
}

fn user_subs(user: &str) -> Vec<String> {
    vec![
        sub(json!({"type": "orderUpdates", "user": user})),
        sub(json!({"type": "userFills", "user": user})),
    ]
}

/// The passive (maker) address of a `trades` row: `users` is `[buyer, seller]` and the taker is
/// the buyer when `side == "B"`.
pub fn maker_of(row: &Value) -> Option<String> {
    let users = row.get("users")?.as_array()?;
    let idx = if row.get("side")?.as_str()? == "B" {
        1
    } else {
        0
    };
    let maker = users.get(idx)?.as_str()?.to_string();
    let taker = users.get(1 - idx)?.as_str()?;
    (maker != taker).then_some(maker)
}

/// Keeps only the recorded coin in a user frame. `None` when nothing is left or the frame is a
/// `userFills` snapshot (history from before the recording).
pub fn filter_user_frame(msg: &Value, coin: &str) -> Option<Value> {
    let channel = msg.get("channel")?.as_str()?;
    let data = msg.get("data")?;
    match channel {
        "orderUpdates" => {
            let rows: Vec<Value> = data
                .as_array()?
                .iter()
                .filter(|u| u.pointer("/order/coin").and_then(Value::as_str) == Some(coin))
                .cloned()
                .collect();
            (!rows.is_empty()).then(|| json!({"channel": channel, "data": rows}))
        }
        "userFills" => {
            if data.get("isSnapshot").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let fills: Vec<Value> = data
                .get("fills")?
                .as_array()?
                .iter()
                .filter(|f| f.get("coin").and_then(Value::as_str) == Some(coin))
                .cloned()
                .collect();
            (!fills.is_empty()).then(
                || json!({"channel": channel, "data": {"user": data.get("user"), "fills": fills}}),
            )
        }
        _ => None,
    }
}

struct Writer {
    out: BufWriter<File>,
    lines: u64,
}

impl Writer {
    fn line(&mut self, recv_ms: f64, msg: &Value) -> anyhow::Result<()> {
        writeln!(self.out, "{}", json!({"recv_ms": recv_ms, "msg": msg}))?;
        self.lines += 1;
        Ok(())
    }
}

pub async fn run(cfg: RecordConfig) -> anyhow::Result<()> {
    if let Some(dir) = cfg.out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = File::create(&cfg.out).with_context(|| format!("create {}", cfg.out.display()))?;
    let mut w = Writer {
        out: BufWriter::new(file),
        lines: 0,
    };
    let start = Instant::now();
    let deadline = start + Duration::from_secs(cfg.duration_secs);
    let warmup_end = start + Duration::from_secs(cfg.warmup_secs);
    let mut maker_counts: HashMap<String, u64> = HashMap::new();
    let mut users: Vec<String> = Vec::new();
    let mut reconnects = 0u32;
    let (mut n_orders, mut n_fills) = (0u64, 0u64);

    while Instant::now() < deadline {
        let (ws, _) = match tokio_tungstenite::connect_async(cfg.ws_url.as_str()).await {
            Ok(c) => c,
            Err(e) => {
                reconnects += 1;
                eprintln!("connect failed ({e}); retry in 5 s");
                if reconnects > 20 {
                    anyhow::bail!("too many reconnects");
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let (mut tx, mut rx) = ws.split();
        for s in market_subs(&cfg.coin) {
            tx.send(Message::text(s)).await?;
        }
        for u in &users {
            for s in user_subs(u) {
                tx.send(Message::text(s)).await?;
            }
        }
        let mut ping = tokio::time::interval(Duration::from_secs(30));
        let mut flush = tokio::time::interval(Duration::from_secs(5));
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(left) => break,
                _ = ping.tick() => {
                    tx.send(Message::text(r#"{"method":"ping"}"#)).await?;
                }
                _ = flush.tick() => {
                    w.out.flush()?;
                    if users.is_empty() && Instant::now() >= warmup_end {
                        let mut ranked: Vec<_> = maker_counts.iter().collect();
                        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                        let picked = || ranked.iter().skip(cfg.skip_top).take(cfg.max_users);
                        users = picked().map(|(u, _)| (*u).clone()).collect();
                        let counts: Vec<u64> = picked().map(|(_, c)| **c).collect();
                        w.line(now_ms(), &json!({"channel": "sbCalibrate", "data": {
                            "coin": cfg.coin, "makers": users, "maker_trade_counts": counts,
                            "skip_top": cfg.skip_top,
                            "distinct_makers_seen": maker_counts.len()}}))?;
                        eprintln!("{}: following {} makers (of {} seen)", cfg.coin, users.len(), maker_counts.len());
                        for u in &users {
                            for s in user_subs(u) {
                                tx.send(Message::text(s)).await?;
                            }
                        }
                    }
                }
                msg = rx.next() => {
                    let text = match msg {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(_))) | None => { eprintln!("connection closed"); break; }
                        Some(Ok(_)) => continue,
                        Some(Err(e)) => { eprintln!("ws error: {e}"); break; }
                    };
                    let recv = now_ms();
                    let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                    let channel = v.get("channel").and_then(Value::as_str).unwrap_or("");
                    match channel {
                        "pong" => {}
                        "orderUpdates" | "userFills" => {
                            if let Some(f) = filter_user_frame(&v, &cfg.coin) {
                                if channel == "orderUpdates" {
                                    n_orders += f["data"].as_array().map_or(0, |a| a.len() as u64);
                                } else {
                                    n_fills += f["data"]["fills"].as_array().map_or(0, |a| a.len() as u64);
                                }
                                w.line(recv, &f)?;
                            }
                        }
                        _ => {
                            if channel == "trades" && users.is_empty()
                                && let Some(rows) = v["data"].as_array()
                            {
                                for r in rows {
                                    if let Some(m) = maker_of(r) {
                                        *maker_counts.entry(m).or_default() += 1;
                                    }
                                }
                            }
                            if channel == "subscriptionResponse"
                                && v.pointer("/data/subscription/user").is_some()
                            {
                                // Acks of user subscriptions name a wallet; keep them out of the file.
                                continue;
                            }
                            w.line(recv, &v)?;
                        }
                    }
                }
            }
        }
        if Instant::now() < deadline {
            reconnects += 1;
            if reconnects > 20 {
                anyhow::bail!("too many reconnects");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    w.out.flush()?;
    let distinct: BTreeSet<&String> = users.iter().collect();
    eprintln!(
        "{}: {} lines, {} order updates, {} fills, {} makers, {} reconnects",
        cfg.coin,
        w.lines,
        n_orders,
        n_fills,
        distinct.len(),
        reconnects
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maker_is_the_passive_side() {
        let buy = json!({"side": "B", "users": ["0xtaker", "0xmaker"]});
        let sell = json!({"side": "A", "users": ["0xmaker", "0xtaker"]});
        assert_eq!(maker_of(&buy).as_deref(), Some("0xmaker"));
        assert_eq!(maker_of(&sell).as_deref(), Some("0xmaker"));
        assert_eq!(
            maker_of(&json!({"side": "B", "users": ["0xa", "0xa"]})),
            None
        );
    }

    #[test]
    fn user_frames_are_filtered_to_the_coin() {
        let ou = json!({"channel": "orderUpdates", "data": [
            {"order": {"coin": "BTC", "oid": 1}, "status": "open"},
            {"order": {"coin": "ETH", "oid": 2}, "status": "open"}]});
        let f = filter_user_frame(&ou, "BTC").expect("kept");
        assert_eq!(f["data"].as_array().map(Vec::len), Some(1));
        assert!(filter_user_frame(&ou, "SOL").is_none());
        let snap = json!({"channel": "userFills", "data": {"isSnapshot": true, "user": "0x", "fills": [{"coin": "BTC"}]}});
        assert!(filter_user_frame(&snap, "BTC").is_none());
    }
}
