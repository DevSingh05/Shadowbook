//! The live feed against an in-process mock of the upstream websocket (and a tiny HTTP stub for
//! `/info`). No network beyond 127.0.0.1.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use sb_core::MarketEvent;
use sb_feed::live::now_ms;
use sb_feed::{Feed, FeedConfig, FeedError, FeedHandle};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

const BAD_COIN: &str = "NOTACOIN";

/// A stand-in for `wss://api.hyperliquid.xyz/ws` with the behaviours the feed has to survive.
struct Mock {
    url: String,
    connections: AtomicUsize,
    /// Every client frame: (connection number, parsed frame).
    log: Mutex<Vec<(usize, Value)>>,
    /// Bumping this drops every open connection without a close frame.
    kill: watch::Sender<u64>,
    /// Connections to drop (without a close frame) at their next tick.
    doomed: Mutex<HashSet<usize>>,
    /// Trades of every coin, generated whether or not anyone is connected.
    history: Mutex<Vec<Value>>,
    next_tid: AtomicU64,
    /// Current size of the 100.0 bid, per coin.
    sizes: Mutex<HashMap<String, u64>>,
    /// Coins for which nothing is sent until they are unsubscribed.
    silent: Mutex<HashSet<String>>,
    /// Coins whose next diff is impossible to apply.
    bad_diff: Mutex<HashSet<String>>,
    /// Push no streamed data at all (acks and snapshots only).
    quiet: AtomicBool,
    answer_pings: AtomicBool,
    /// Close with 1000/Inactive after this long without a pong or streamed frame.
    idle_timeout: Mutex<Option<Duration>>,
}

impl Mock {
    async fn start() -> Arc<Mock> {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("ws://{}", listener.local_addr().expect("addr"));
        let (kill, _) = watch::channel(0);
        let mock = Arc::new(Mock {
            url,
            connections: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
            kill,
            doomed: Mutex::new(HashSet::new()),
            history: Mutex::new(Vec::new()),
            next_tid: AtomicU64::new(1),
            sizes: Mutex::new(HashMap::new()),
            silent: Mutex::new(HashSet::new()),
            bad_diff: Mutex::new(HashSet::new()),
            quiet: AtomicBool::new(false),
            answer_pings: AtomicBool::new(true),
            idle_timeout: Mutex::new(None),
        });
        let accept = mock.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let id = accept.connections.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(serve(accept.clone(), stream, id));
            }
        });
        // The market trades on regardless of who is listening.
        let market = mock.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(15));
            loop {
                tick.tick().await;
                for coin in ["AAA", "BBB"] {
                    let tid = market.next_tid.fetch_add(1, Ordering::SeqCst);
                    market.history.lock().expect("lock").push(json!({
                        "coin": coin, "side": if tid.is_multiple_of(2) { "B" } else { "A" }, "px": "100.5", "sz": "0.1",
                        "time": now_ms() - 5,
                        "hash": format!("0x{:064x}", tid), "tid": tid,
                        "users": ["0x0000000000000000000000000000000000000001", "0x0000000000000000000000000000000000000002"]
                    }));
                }
            }
        });
        mock
    }

    fn kill_connections(&self) {
        self.kill.send_modify(|n| *n += 1);
    }

    /// Drops one connection, by number, without a close frame.
    fn kill_connection(&self, id: usize) {
        self.doomed.lock().expect("lock").insert(id);
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Frames a connection received, as `(method, subscription type, coin)`.
    fn received(&self, conn: usize) -> Vec<(String, String, String)> {
        self.log
            .lock()
            .expect("lock")
            .iter()
            .filter(|(c, _)| *c == conn)
            .map(|(_, v)| {
                let sub = &v["subscription"];
                let coin = sub
                    .get("coin")
                    .or_else(|| sub.get("c"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                (
                    v["method"].as_str().unwrap_or("").to_string(),
                    sub["type"].as_str().unwrap_or("").to_string(),
                    coin.to_string(),
                )
            })
            .collect()
    }

    fn book(&self, coin: &str, time: u64) -> Value {
        let top = *self.sizes.lock().expect("lock").get(coin).unwrap_or(&1);
        let bids: Vec<Value> = (0..20u32)
            .map(|i| json!({"px": format!("{}.0", 100 - i), "sz": if i == 0 { format!("{top}.5") } else { "1.0".into() }, "n": 2}))
            .collect();
        let asks: Vec<Value> = (0..20u32)
            .map(|i| json!({"px": format!("{}.0", 101 + i), "sz": "1.0", "n": 3}))
            .collect();
        json!({"coin": coin, "time": time, "levels": [bids, asks]})
    }

    fn ctx(coin: &str) -> Value {
        json!({"channel": "activeAssetCtx", "data": {"coin": coin, "ctx": {
            "funding": "0.0000125", "openInterest": "1000.0", "prevDayPx": "99.0", "dayNtlVlm": "5000.0",
            "premium": "0.0001", "oraclePx": "100.4", "markPx": "100.5", "midPx": "100.5",
            "impactPxs": ["100.0", "101.0"], "dayBaseVlm": "50.0"}}})
    }
}

async fn serve(mock: Arc<Mock>, stream: TcpStream, id: usize) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let mut kill = mock.kill.subscribe();
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut subs: HashSet<(String, String)> = HashSet::new();
    let mut trade_cursor: HashMap<String, usize> = HashMap::new();
    let mut last_activity = tokio::time::Instant::now();
    let mut frames_sent = 0u64;
    let mut l4_last: Option<u64> = None;
    loop {
        let mut out: Vec<Value> = Vec::new();
        tokio::select! {
            _ = kill.changed() => return, // dropped without a close frame
            msg = ws.next() => {
                let Some(Ok(Message::Text(text))) = msg else { return };
                let v: Value = serde_json::from_str(text.as_str()).expect("client sends json");
                mock.log.lock().expect("lock").push((id, v.clone()));
                let sub = v["subscription"].clone();
                let kind = sub["type"].as_str().unwrap_or("").to_string();
                let coin = sub.get("coin").or_else(|| sub.get("c")).and_then(|c| c.as_str()).unwrap_or("").to_string();
                match v["method"].as_str() {
                    Some("ping") => {
                        if mock.answer_pings.load(Ordering::SeqCst) {
                            out.push(json!({"channel": "pong"}));
                            last_activity = tokio::time::Instant::now();
                        }
                    }
                    Some("subscribe") => {
                        if coin == BAD_COIN && kind != "activeAssetCtx" {
                            return; // what mainnet does: no frame, connection gone
                        }
                        out.push(json!({"channel": "subscriptionResponse", "data": {"method": "subscribe", "subscription": sub}}));
                        let t = now_ms() - 5;
                        match kind.as_str() {
                            "l2" => out.push(json!({"channel": "l2", "data": {"s": mock.book(&coin, t)}})),
                            "l2Book" => out.push(json!({"channel": "l2Book", "data": mock.book(&coin, t)})),
                            "trades" => {
                                let history = mock.history.lock().expect("lock");
                                let mine: Vec<Value> = history.iter().filter(|t| t["coin"] == coin.as_str()).cloned().collect();
                                trade_cursor.insert(coin.clone(), history.len());
                                let from = mine.len().saturating_sub(30);
                                if !mine.is_empty() {
                                    out.push(json!({"channel": "trades", "data": mine[from..]}));
                                }
                            }
                            "activeAssetCtx" => out.push(Mock::ctx(&coin)),
                            "l4Book" => {
                                let o = |side: &str, px: &str, oid: u64| json!({"user": "0x0000000000000000000000000000000000000001", "coin": coin, "side": side, "limitPx": px, "sz": "1.0", "oid": oid, "timestamp": t, "triggerCondition": "N/A", "isTrigger": false, "triggerPx": "0.0", "isPositionTpsl": false, "reduceOnly": false, "orderType": "Limit", "tif": "Alo", "cloid": null});
                                out.push(json!({"channel": "l4Book", "data": {"Snapshot": {"coin": coin, "time": t, "height": 1,
                                    "levels": [[o("B", "100.0", 1), o("B", "100.0", 2)], [o("A", "101.0", 3)]]}}}));
                            }
                            _ => {}
                        }
                        subs.insert((kind, coin));
                    }
                    Some("unsubscribe") => {
                        subs.remove(&(kind, coin.clone()));
                        mock.silent.lock().expect("lock").remove(&coin);
                        out.push(json!({"channel": "subscriptionResponse", "data": {"method": "unsubscribe", "subscription": sub}}));
                    }
                    _ => out.push(json!({"channel": "error", "data": format!("Error parsing JSON into valid websocket request: {}", text.as_str())})),
                }
            }
            _ = tick.tick() => {
                if mock.doomed.lock().expect("lock").contains(&id) {
                    return;
                }
                let idle = *mock.idle_timeout.lock().expect("lock");
                if idle.is_some_and(|d| last_activity.elapsed() > d) {
                    let frame = CloseFrame { code: CloseCode::Normal, reason: "Inactive".into() };
                    let _ = ws.send(Message::Close(Some(frame))).await;
                    return;
                }
                if mock.quiet.load(Ordering::SeqCst) {
                    continue;
                }
                let t = now_ms() - 5;
                let silent = mock.silent.lock().expect("lock").clone();
                for (kind, coin) in subs.iter().filter(|(_, c)| !silent.contains(c)) {
                    match kind.as_str() {
                        "l2" => {
                            let size = {
                                let mut sizes = mock.sizes.lock().expect("lock");
                                let s = sizes.entry(coin.clone()).or_insert(1);
                                *s += 1;
                                *s
                            };
                            let mut diff = json!({"c": coin, "t": t, "l": [[{"p": "100.0", "s": format!("{size}.5")}], []], "r": [[], []]});
                            if mock.bad_diff.lock().expect("lock").remove(coin) {
                                diff["r"] = json!([[57], []]);
                            }
                            // Alternate the two encodings the real server uses.
                            if size.is_multiple_of(2) {
                                out.push(json!({"channel": "l2", "data": {"u": diff}}));
                            } else {
                                let packed = sb_types::compress::encode(&diff).expect("encodes");
                                out.push(json!({"channel": "l2", "data": {"c": packed}}));
                            }
                        }
                        "bbo" => out.push(json!({"channel": "bbo", "data": {"coin": coin, "time": t, "bbo": [
                            {"px": "100.0", "sz": format!("{}.5", frames_sent % 7 + 1), "n": 1}, {"px": "101.0", "sz": "1.0", "n": 3}]}})),
                        "trades" => {
                            let history = mock.history.lock().expect("lock");
                            let from = trade_cursor.insert(coin.clone(), history.len()).unwrap_or(history.len());
                            for trade in history[from..].iter().filter(|t| t["coin"] == coin.as_str()) {
                                out.push(json!({"channel": "trades", "data": [trade]}));
                            }
                        }
                        "activeAssetCtx" => out.push(Mock::ctx(coin)),
                        "l4Book" => {
                            // As order_book_server sends a block: diffs name no side, the
                            // statuses do. Each block adds a bid and cancels the previous one.
                            let n = frames_sent + 1000;
                            let status = |status: &str, oid: u64| json!({"time": "2025-12-01T00:00:00.000", "user": "0x0000000000000000000000000000000000000001", "status": status,
                                "order": {"coin": coin, "side": "B", "limitPx": "100.0", "sz": "0.5", "oid": oid, "timestamp": t}});
                            let diff = |oid: u64, raw: Value| json!({"user": "0x0000000000000000000000000000000000000001", "oid": oid, "px": "100.0", "coin": coin, "raw_book_diff": raw});
                            let mut statuses = vec![status("open", n)];
                            let mut diffs = vec![diff(n, json!({"new": {"sz": "0.5"}}))];
                            if let Some(prev) = l4_last.replace(n) {
                                statuses.push(status("canceled", prev));
                                diffs.push(diff(prev, json!("remove")));
                            }
                            out.push(json!({"channel": "l4Book", "data": {"Updates": {"time": t, "height": n, "order_statuses": statuses, "book_diffs": diffs}}}));
                        }
                        _ => {}
                    }
                }
                if !out.is_empty() {
                    last_activity = tokio::time::Instant::now();
                }
            }
        }
        for frame in out {
            frames_sent += 1;
            if ws.send(Message::text(frame.to_string())).await.is_err() {
                return;
            }
        }
    }
}

/// Serves `/info` from the fixtures: enough HTTP for one request per connection.
async fn start_info_stub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(split) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if text.len() >= split + 4 + len {
                        break text[split + 4..].to_string();
                    }
                };
                let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/info");
                let file = match request["type"].as_str() {
                    Some("allPerpMetas") => Some("allPerpMetas.response.json"),
                    Some("meta") => Some("meta.response.json"),
                    Some("metaAndAssetCtxs") => Some("metaAndAssetCtxs.response.json"),
                    Some("fundingHistory") => Some("fundingHistory.response.json"),
                    Some("l2Book") => Some("l2Book.response.json"),
                    _ => None,
                };
                // No outcomes are listed; outcome 7 settled at 0.25 (and no other did).
                let inline = match request["type"].as_str() {
                    Some("outcomeMeta") => Some(r#"{"outcomes":[],"questions":[]}"#.to_string()),
                    Some("settledOutcome") if request["outcome"] == 7 => {
                        Some(r#"{"outcome":7,"settleFraction":"0.25"}"#.to_string())
                    }
                    Some("settledOutcome") => Some("null".to_string()),
                    _ => None,
                };
                let (status, payload) = match inline
                    .or_else(|| file.and_then(|f| std::fs::read_to_string(dir.join(f)).ok()))
                {
                    Some(text) => ("200 OK", text),
                    None => (
                        "422 Unprocessable Entity",
                        "Failed to deserialize the JSON body into the target type".to_string(),
                    ),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    url
}

fn config(mock: &Mock) -> FeedConfig {
    let mut cfg = FeedConfig {
        ws_url: mock.url.clone(),
        http_url: "http://127.0.0.1:9".to_string(),
        load_meta: false,
        poll_funding: false,
        probe_unknown_coins: false,
        verify_with_l2book: false,
        tick: Duration::from_millis(5),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        suspect_window: Duration::from_millis(500),
        probe_spacing: Duration::from_millis(10),
        probe_timeout: Duration::from_secs(2),
        ..FeedConfig::default()
    };
    cfg.core.reorder_delay_ms = 20;
    cfg.core.clock_interval_ms = 50;
    cfg.core.clock_margin_ms = 50;
    cfg
}

async fn subscribe(feed: &FeedHandle, coin: &str) -> Result<(), FeedError> {
    tokio::time::timeout(Duration::from_secs(5), feed.subscribe(coin))
        .await
        .expect("subscribe answered in time")
}

/// Collects events for `d`.
async fn collect(rx: &mut mpsc::Receiver<MarketEvent>, d: Duration) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    let end = tokio::time::Instant::now() + d;
    while let Ok(Some(e)) = tokio::time::timeout_at(end, rx.recv()).await {
        out.push(e);
    }
    out
}

/// Collects events until one satisfies `pred` (inclusive). Panics after 5 s.
async fn until(
    rx: &mut mpsc::Receiver<MarketEvent>,
    what: &str,
    pred: impl Fn(&MarketEvent) -> bool,
) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(end, rx.recv()).await {
            Ok(Some(e)) => {
                let hit = pred(&e);
                out.push(e);
                if hit {
                    return out;
                }
            }
            _ => panic!("timed out waiting for {what}; got {} events", out.len()),
        }
    }
}

fn is_book(e: &MarketEvent, c: &str) -> bool {
    matches!(e, MarketEvent::Book { coin, .. } if coin == c)
}

fn is_gap(e: &MarketEvent, c: Option<&str>) -> bool {
    matches!(e, MarketEvent::Gap { coin, .. } if coin.as_deref() == c)
}

fn assert_ordered(events: &[MarketEvent]) {
    let mut last: HashMap<String, u64> = HashMap::new();
    for e in events {
        if let Some(coin) = e.coin() {
            let prev = last.insert(coin.to_string(), e.time_ms()).unwrap_or(0);
            assert!(
                e.time_ms() >= prev,
                "{coin}: time went backwards ({prev} then {})",
                e.time_ms()
            );
        }
    }
}

fn tids(events: &[MarketEvent], c: &str) -> Vec<u64> {
    events
        .iter()
        .filter_map(|e| match e {
            MarketEvent::Trade { coin, tid, .. } if coin == c => Some(*tid),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribes_on_demand_and_streams_every_kind() {
    let mock = Mock::start().await;
    let (feed, mut rx) = Feed::spawn(config(&mock)).expect("spawn");
    // Nothing is subscribed, so nothing is connected, but the clock still runs.
    let idle = collect(&mut rx, Duration::from_millis(300)).await;
    assert!(
        !idle.is_empty() && idle.iter().all(|e| matches!(e, MarketEvent::Clock { .. })),
        "{idle:?}"
    );
    assert_eq!(mock.connections(), 0);

    subscribe(&feed, "AAA").await.expect("AAA live");
    assert!(
        feed.cache().book("AAA").is_some(),
        "subscribe resolves once the book is cached"
    );
    subscribe(&feed, "BBB").await.expect("BBB live");
    subscribe(&feed, "AAA").await.expect("already live");
    let events = collect(&mut rx, Duration::from_millis(600)).await;
    assert_ordered(&events);
    for coin in ["AAA", "BBB"] {
        let n = |f: fn(&MarketEvent) -> bool| {
            events
                .iter()
                .filter(|e| e.coin() == Some(coin) && f(e))
                .count()
        };
        assert!(
            n(|e| matches!(e, MarketEvent::Book { .. })) >= 10,
            "{coin} books"
        );
        assert!(
            n(|e| matches!(e, MarketEvent::Bbo { .. })) >= 10,
            "{coin} bbos"
        );
        assert!(
            n(|e| matches!(e, MarketEvent::Trade { .. })) >= 10,
            "{coin} trades"
        );
        assert!(
            n(|e| matches!(e, MarketEvent::AssetCtx { .. })) >= 10,
            "{coin} ctxs"
        );
        let cached = feed.cache().coin(coin).expect("cache entry");
        assert_eq!(cached.book.expect("book").levels[0].len(), 20);
        assert!(cached.bbo.is_some() && cached.ctx.is_some() && !cached.trades.is_empty());
    }
    // Each trade exactly once, in order; none of the pre-subscription snapshot is replayed.
    let aaa = tids(&events, "AAA");
    assert!(aaa.windows(2).all(|w| w[1] == w[0] + 2), "{aaa:?}");
    let book = events
        .iter()
        .rev()
        .find(|e| is_book(e, "AAA"))
        .expect("book");
    let MarketEvent::Book { bids, asks, .. } = book else {
        unreachable!()
    };
    assert_eq!((bids.len(), asks.len()), (20, 20));
    assert!(
        bids.windows(2).all(|w| w[0].px > w[1].px) && asks.windows(2).all(|w| w[0].px < w[1].px)
    );

    let stats = feed.stats();
    assert!(stats.connected);
    assert_eq!(
        (stats.connects, stats.disconnects, mock.connections()),
        (1, 0, 1)
    );
    assert_eq!(stats.core.book_resyncs, 0);
    let sent = mock.received(1);
    for kind in ["l2", "trades", "bbo", "activeAssetCtx"] {
        assert!(
            sent.contains(&("subscribe".into(), kind.into(), "AAA".into())),
            "{kind} for AAA in {sent:?}"
        );
        assert!(sent.contains(&("subscribe".into(), kind.into(), "BBB".into())));
    }
    assert_eq!(feed.subscribed(), ["AAA", "BBB"]);

    // Unsubscribe: upstream is told, the cache entry goes, events stop.
    feed.unsubscribe("AAA").await.expect("unsubscribe");
    collect(&mut rx, Duration::from_millis(200)).await;
    let after = collect(&mut rx, Duration::from_millis(300)).await;
    assert!(
        after.iter().all(|e| e.coin() != Some("AAA")),
        "AAA events after unsubscribe"
    );
    assert!(after.iter().any(|e| is_book(e, "BBB")));
    assert!(feed.cache().coin("AAA").is_none());
    assert!(
        mock.received(1)
            .contains(&("unsubscribe".into(), "l2".into(), "AAA".into()))
    );
    assert_eq!(feed.subscribed(), ["BBB"]);

    feed.shutdown().await;
    assert!(matches!(
        feed.subscribe("AAA").await,
        Err(FeedError::Closed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_resubscribes_resyncs_and_backfills_trades() {
    let mock = Mock::start().await;
    let (feed, mut rx) = Feed::spawn(config(&mock)).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    subscribe(&feed, "BBB").await.expect("BBB live");
    let mut events = collect(&mut rx, Duration::from_millis(300)).await;

    mock.kill_connections();
    events.extend(until(&mut rx, "the reconnect gap", |e| is_gap(e, None)).await);
    assert!(
        feed.cache().book("AAA").is_none(),
        "a book that is no longer maintained is not served"
    );
    events.extend(until(&mut rx, "AAA book after reconnect", |e| is_book(e, "AAA")).await);
    events.extend(until(&mut rx, "BBB book after reconnect", |e| is_book(e, "BBB")).await);
    events.extend(collect(&mut rx, Duration::from_millis(400)).await);

    assert_ordered(&events);
    let gaps: Vec<&MarketEvent> = events
        .iter()
        .filter(|e| matches!(e, MarketEvent::Gap { .. }))
        .collect();
    assert_eq!(gaps.len(), 1, "one gap for the one disconnect: {gaps:?}");
    let stats = feed.stats();
    assert_eq!(
        (stats.connects, stats.disconnects, mock.connections()),
        (2, 1, 2)
    );
    // Both coins were resubscribed on the new connection and their books rebuilt.
    let sent = mock.received(2);
    for coin in ["AAA", "BBB"] {
        assert!(sent.contains(&("subscribe".into(), "l2".into(), coin.into())));
        assert!(sent.contains(&("subscribe".into(), "trades".into(), coin.into())));
        assert!(feed.cache().book(coin).is_some());
        // Trades printed while disconnected were recovered from the snapshot: the sequence
        // has no hole and no duplicate.
        let seq = tids(&events, coin);
        assert!(seq.len() > 30);
        assert!(
            seq.windows(2).all(|w| w[1] == w[0] + 2),
            "{coin} trades have a hole or duplicate: {seq:?}"
        );
    }
    assert!(stats.core.backfilled_trades >= 2, "{:?}", stats.core);
    assert_eq!(stats.core.duplicate_trades, 0);
    feed.shutdown().await;
}

/// A laptop lid closed with the socket kept alive: after wake the stream carries on as if
/// nothing was missed. The feed must notice the sleep, report a gap and resync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_sleep_is_a_gap_and_resyncs() {
    let mock = Mock::start().await;
    let (feed, mut rx) = Feed::spawn(config(&mock)).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    let mut events = collect(&mut rx, Duration::from_millis(300)).await;

    feed.simulate_suspend(60_000);
    events.extend(until(&mut rx, "the sleep gap", |e| is_gap(e, None)).await);
    events.extend(until(&mut rx, "AAA book after wake", |e| is_book(e, "AAA")).await);
    events.extend(collect(&mut rx, Duration::from_millis(200)).await);

    assert_ordered(&events);
    let gaps = gaps(&events);
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    let MarketEvent::Gap { reason, .. } = gaps[0] else {
        unreachable!()
    };
    assert!(reason.contains("asleep"), "{reason}");
    let stats = feed.stats();
    assert_eq!(
        (stats.suspends, stats.disconnects, mock.connections()),
        (1, 1, 2)
    );
    assert!(
        mock.received(2)
            .contains(&("subscribe".into(), "l2".into(), "AAA".into()))
    );
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_sleep_with_a_standby_still_reports_one_gap() {
    let mock = Mock::start().await;
    let (feed, mut rx) = redundant_feed(&mock).await;
    let mut events = collect(&mut rx, Duration::from_millis(300)).await;

    feed.simulate_suspend(60_000);
    events.extend(until(&mut rx, "the sleep gap", |e| is_gap(e, None)).await);
    events.extend(until(&mut rx, "AAA book after wake", |e| is_book(e, "AAA")).await);
    events.extend(collect(&mut rx, Duration::from_millis(300)).await);

    assert_ordered(&events);
    assert_eq!(gaps(&events).len(), 1, "{:?}", gaps(&events));
    let stats = feed.stats();
    let standby = stats.standby.as_deref().expect("standby stats");
    assert_eq!((stats.suspends, standby.suspends), (1, 1));
    feed.shutdown().await;
}

/// A feed with a standby connection, both connections subscribed to AAA and BBB and streaming.
/// Connection 1 is the primary; connection 2 the standby, which follows the primary's coins.
async fn redundant_feed(mock: &Mock) -> (FeedHandle, mpsc::Receiver<MarketEvent>) {
    let cfg = FeedConfig {
        standby: true,
        ..config(mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    subscribe(&feed, "BBB").await.expect("BBB live");
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while ["AAA", "BBB"].iter().any(|c| {
        !mock
            .received(2)
            .contains(&("subscribe".into(), "l2".into(), (*c).into()))
    }) {
        assert!(
            tokio::time::Instant::now() < end,
            "standby never subscribed"
        );
        collect(&mut rx, Duration::from_millis(20)).await;
    }
    (feed, rx)
}

fn gaps(events: &[MarketEvent]) -> Vec<&MarketEvent> {
    events
        .iter()
        .filter(|e| matches!(e, MarketEvent::Gap { .. }))
        .collect()
}

fn assert_contiguous_trades(events: &[MarketEvent]) {
    for coin in ["AAA", "BBB"] {
        let seq = tids(events, coin);
        assert!(seq.len() > 20, "{coin}: {} trades", seq.len());
        assert!(
            seq.windows(2).all(|w| w[1] == w[0] + 2),
            "{coin} trades have a hole or duplicate: {seq:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_either_of_two_connections_costs_nothing() {
    let mock = Mock::start().await;
    let (feed, mut rx) = redundant_feed(&mock).await;
    let mut events = collect(&mut rx, Duration::from_millis(300)).await;

    // The primary drops mid-stream: the standby carries on alone.
    mock.kill_connection(1);
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while feed.stats().disconnects == 0 {
        assert!(
            tokio::time::Instant::now() < end,
            "the primary never noticed"
        );
        events.extend(collect(&mut rx, Duration::from_millis(2)).await);
    }
    // Before the primary is back, reads are answered from the standby's link of the cache.
    for coin in ["AAA", "BBB"] {
        assert!(feed.cache().book(coin).is_some(), "{coin} still served");
        let age = now_ms() - feed.cache().coin(coin).expect("cached").updated_local_ms;
        assert!(age < 100, "{coin} still fresh, last update {age} ms ago");
    }
    assert!(feed.connected());
    // The primary reconnects (connection 3) and resyncs; then the standby drops.
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while !["AAA", "BBB"].iter().all(|c| {
        mock.received(3)
            .contains(&("subscribe".into(), "l2".into(), (*c).into()))
    }) {
        assert!(tokio::time::Instant::now() < end, "primary never came back");
        events.extend(collect(&mut rx, Duration::from_millis(20)).await);
    }
    events.extend(collect(&mut rx, Duration::from_millis(300)).await);
    mock.kill_connection(2);
    let after_second = events.len();
    events.extend(collect(&mut rx, Duration::from_millis(500)).await);

    assert!(
        gaps(&events).is_empty(),
        "no gap reached the engine: {:?}",
        gaps(&events)
    );
    assert!(
        events[after_second..].iter().any(|e| is_book(e, "AAA")),
        "books keep coming after the second drop"
    );
    assert_ordered(&events);
    assert_contiguous_trades(&events);
    let stats = feed.stats();
    let standby = stats.standby.as_deref().expect("standby stats");
    assert_eq!((stats.disconnects, standby.disconnects), (1, 1));
    assert!(stats.suppressed_gaps >= 2, "{stats:?}");
    assert!(stats.duplicates_dropped > 0);
    assert_eq!(stats.core.gaps, 0);
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_both_connections_still_reports_the_gap() {
    let mock = Mock::start().await;
    let (feed, mut rx) = redundant_feed(&mock).await;
    let mut events = collect(&mut rx, Duration::from_millis(300)).await;

    mock.kill_connections();
    events.extend(until(&mut rx, "the gap", |e| is_gap(e, None)).await);
    events.extend(until(&mut rx, "AAA book after reconnect", |e| is_book(e, "AAA")).await);
    events.extend(until(&mut rx, "BBB book after reconnect", |e| is_book(e, "BBB")).await);
    events.extend(collect(&mut rx, Duration::from_millis(400)).await);

    assert_ordered(&events);
    let gaps = gaps(&events);
    assert_eq!(
        gaps.len(),
        1,
        "one gap, as with a single connection: {gaps:?}"
    );
    assert!(is_gap(gaps[0], None));
    assert_contiguous_trades(&events);
    assert_eq!(feed.stats().core.gaps, 1);
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn order_level_source_subscribes_l4book_and_streams_orders() {
    let mock = Mock::start().await;
    let cfg = FeedConfig {
        ws_url: "ws://127.0.0.1:9".into(), // the public feed is never needed for the book
        order_level_url: Some(mock.url.clone()),
        ..config(&mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    // A block's cancel of a resting order goes out on its own, ahead of the block's trades.
    let mut events = until(&mut rx, "a cancel", |e| {
        matches!(e, MarketEvent::OrderDiffs { diffs, .. }
            if diffs.len() == 1 && matches!(diffs[0].change, sb_core::OrderChange::Reduce { filled: false, .. }))
    })
    .await;
    events.extend(until(&mut rx, "a book", |e| is_book(e, "AAA")).await);
    assert_eq!(
        mock.received(1),
        vec![("subscribe".into(), "l4Book".into(), "AAA".into())],
        "one l4Book subscription and nothing else"
    );
    let Some(MarketEvent::OrderBook { bids, asks, .. }) = events
        .iter()
        .find(|e| matches!(e, MarketEvent::OrderBook { .. }))
    else {
        panic!("no order book: {events:?}");
    };
    assert_eq!((bids.len(), asks.len()), (2, 1));
    // Sides come from the statuses; the book is the snapshot plus one live 0.5 bid.
    let Some(MarketEvent::Book { bids, .. }) = events.iter().rev().find(|e| is_book(e, "AAA"))
    else {
        unreachable!()
    };
    assert_eq!(bids[0].sz.to_string(), "2.5");
    assert_eq!(bids[0].n, 3);
    assert!(feed.cache().book("AAA").is_some());
    assert_eq!(feed.stats().core.l4_unknown_orders, 0);
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_drops_back_off_and_recover() {
    let mock = Mock::start().await;
    let (feed, mut rx) = Feed::spawn(config(&mock)).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    for round in 0..3 {
        mock.kill_connections();
        until(&mut rx, "gap", |e| is_gap(e, None)).await;
        until(&mut rx, "book", |e| is_book(e, "AAA")).await;
        assert_eq!(feed.stats().connects, round + 2);
    }
    feed.shutdown().await;

    // Nothing listening: attempts are spaced by the doubling backoff (50, 100, 200, 200 ms),
    // not hammered every tick.
    let dead = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = dead.local_addr().expect("addr").port();
    drop(dead);
    let cfg = FeedConfig {
        ws_url: format!("ws://127.0.0.1:{port}"),
        ..config(&mock)
    };
    let (feed, _rx) = Feed::spawn(cfg).expect("spawn");
    feed.request_subscribe("AAA").expect("queued");
    tokio::time::sleep(Duration::from_millis(700)).await;
    let failures = feed.stats().connect_failures;
    assert!(
        (3..=6).contains(&failures),
        "{failures} connect attempts in 700 ms"
    );
    assert!(!feed.stats().connected);
    assert!(feed.stats().last_error.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_keeps_a_silent_connection_open() {
    let mock = Mock::start().await;
    // The server's idle rule, scaled down: close after 400 ms without a pong or streamed frame.
    *mock.idle_timeout.lock().expect("lock") = Some(Duration::from_millis(400));
    mock.quiet.store(true, Ordering::SeqCst);
    let cfg = FeedConfig {
        ping_interval: Duration::from_millis(100),
        ..config(&mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    let events = collect(&mut rx, Duration::from_millis(1500)).await;
    let stats = feed.stats();
    assert_eq!(
        (stats.connects, stats.disconnects),
        (1, 0),
        "pings kept the connection open"
    );
    assert!(stats.pings >= 10 && stats.pongs >= 10, "{stats:?}");
    assert!(!events.iter().any(|e| matches!(e, MarketEvent::Gap { .. })));
    assert!(
        mock.received(1)
            .iter()
            .filter(|(m, _, _)| m == "ping")
            .count()
            >= 10
    );
    feed.shutdown().await;

    // Without pings in time the same server hangs up (1000 Inactive) and the feed reconnects.
    let cfg = FeedConfig {
        ping_interval: Duration::from_secs(30),
        ..config(&mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    let events = until(&mut rx, "idle close", |e| is_gap(e, None)).await;
    let MarketEvent::Gap { reason, .. } = events.last().expect("gap") else {
        unreachable!()
    };
    assert!(reason.contains("Inactive"), "{reason}");
    until(&mut rx, "book after idle close", |e| is_book(e, "AAA")).await;
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswered_ping_forces_a_reconnect() {
    let mock = Mock::start().await;
    mock.answer_pings.store(false, Ordering::SeqCst);
    let cfg = FeedConfig {
        ping_interval: Duration::from_millis(100),
        pong_timeout: Duration::from_millis(200),
        ..config(&mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    let events = until(&mut rx, "pong timeout", |e| is_gap(e, None)).await;
    let MarketEvent::Gap { reason, .. } = events.last().expect("gap") else {
        unreachable!()
    };
    assert!(reason.contains("pong"), "{reason}");
    mock.answer_pings.store(true, Ordering::SeqCst);
    until(&mut rx, "book after reconnect", |e| is_book(e, "AAA")).await;
    assert!(feed.stats().disconnects >= 1);
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_coin_is_probed_and_never_touches_the_main_connection() {
    let mock = Mock::start().await;
    let cfg = FeedConfig {
        probe_unknown_coins: true,
        ..config(&mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    // Meta is unavailable, so every coin is probed first. A good one passes and goes live.
    subscribe(&feed, "AAA").await.expect("AAA live");
    assert_eq!(mock.connections(), 2, "one probe, one main connection");
    let bad = subscribe(&feed, BAD_COIN).await;
    assert!(
        matches!(bad, Err(FeedError::Rejected(ref c)) if c == BAD_COIN),
        "{bad:?}"
    );
    let events = until(&mut rx, "gap for the rejected coin", |e| {
        is_gap(e, Some(BAD_COIN))
    })
    .await;
    assert!(
        !events.iter().any(|e| is_gap(e, None)),
        "the main connection was never lost"
    );
    // Asking again probes again; it never reaches the main connection.
    assert!(matches!(
        subscribe(&feed, BAD_COIN).await,
        Err(FeedError::Rejected(_))
    ));
    let after = collect(&mut rx, Duration::from_millis(300)).await;
    assert!(after.iter().any(|e| is_book(e, "AAA")));
    let stats = feed.stats();
    assert_eq!((stats.connects, stats.disconnects), (1, 0));
    assert_eq!(stats.probes, 3);
    assert_eq!(stats.rejected, [BAD_COIN, BAD_COIN]);
    assert_eq!(feed.subscribed(), ["AAA"]);
    let main = mock.received(2);
    assert!(main.iter().all(|(_, _, coin)| coin != BAD_COIN), "{main:?}");
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_coin_on_the_main_connection_costs_one_reconnect_only() {
    // Every wait below is on an event, the mock's log or the feed's counters, never on a fixed
    // span of wall time, so a slow or loaded machine only makes it slower (issue #40).
    let mock = Mock::start().await;
    let mut cfg = config(&mock);
    // Whether the bad coin is suspected must not depend on how soon a busy machine notices the
    // dropped connection: it is the only unconfirmed coin, so a wide window changes nothing else.
    cfg.suspect_window = Duration::from_secs(30);
    // Probing of unknown coins is off, so the bad name goes straight to the main connection.
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    subscribe(&feed, "BBB").await.expect("BBB live");
    let before = mock.received(1);

    let bad = subscribe(&feed, BAD_COIN).await;
    assert!(matches!(bad, Err(FeedError::Rejected(_))), "{bad:?}");
    let mut events = Vec::new();
    while !(events.iter().any(|e| is_gap(e, None))
        && events.iter().any(|e| is_gap(e, Some(BAD_COIN))))
    {
        events.extend(
            until(&mut rx, "the connection loss and the rejection", |e| {
                is_gap(e, None) || is_gap(e, Some(BAD_COIN))
            })
            .await,
        );
    }
    // The main connection is back and has asked again for everything it had before the bad
    // coin; the probe connection was opened too.
    let wanted: Vec<_> = before.iter().filter(|(m, _, _)| m == "subscribe").collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let main_conn = loop {
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        let stats = feed.stats();
        let main = (2..=mock.connections()).find(|&c| {
            let got = mock.received(c);
            wanted.iter().all(|w| got.contains(w))
        });
        if let Some(main) = main
            && stats.connected
            && stats.connects == 2
            && mock.connections() >= 3
            && !stats.rejected.is_empty()
        {
            break main;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the feed never resubscribed: {stats:?}\nper connection: {:#?}",
            (1..=mock.connections())
                .map(|c| (c, mock.received(c)))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    // Data for both coins after every resubscription reached the mock: the new connection
    // took them all and is still up.
    events.extend(
        until(&mut rx, "a BBB book on the new connection", |e| {
            is_book(e, "BBB")
        })
        .await,
    );
    events.extend(
        until(&mut rx, "an AAA book on the new connection", |e| {
            is_book(e, "AAA")
        })
        .await,
    );
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert_eq!(
        events.iter().filter(|e| is_gap(e, None)).count(),
        1,
        "exactly one connection loss"
    );
    let stats = feed.stats();
    assert_eq!((stats.connects, stats.disconnects), (2, 1), "{stats:?}");
    assert_eq!(stats.rejected, [BAD_COIN]);
    // Connection 1 died of the bad coin; the reconnected main one must not have been asked for
    // it; the probe was, and for nothing else.
    let probe_conn = if main_conn == 2 { 3 } else { 2 };
    let (main, probe) = (mock.received(main_conn), mock.received(probe_conn));
    assert!(main.iter().all(|(_, _, c)| c != BAD_COIN), "{main:?}");
    assert_eq!(
        probe,
        [(
            "subscribe".to_string(),
            "l2".to_string(),
            BAD_COIN.to_string()
        )]
    );
    assert_eq!(feed.subscribed(), ["AAA", "BBB"]);
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_diff_resyncs_the_book_without_reconnecting() {
    let mock = Mock::start().await;
    let (feed, mut rx) = Feed::spawn(config(&mock)).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    subscribe(&feed, "BBB").await.expect("BBB live");
    collect(&mut rx, Duration::from_millis(200)).await;

    mock.bad_diff
        .lock()
        .expect("lock")
        .insert("AAA".to_string());
    let events = until(&mut rx, "gap for AAA", |e| is_gap(e, Some("AAA"))).await;
    let MarketEvent::Gap { reason, .. } = events.last().expect("gap") else {
        unreachable!()
    };
    assert!(reason.contains("did not apply"), "{reason}");
    let mut after = until(&mut rx, "fresh AAA book", |e| is_book(e, "AAA")).await;
    after.extend(collect(&mut rx, Duration::from_millis(300)).await);
    assert_ordered(&after);
    assert!(
        after.iter().filter(|e| is_book(e, "AAA")).count() >= 5,
        "books resumed"
    );
    assert!(
        !after.iter().any(|e| matches!(e, MarketEvent::Gap { .. })),
        "one gap only"
    );
    let stats = feed.stats();
    assert_eq!((stats.connects, stats.disconnects), (1, 0));
    assert_eq!(stats.core.book_resyncs, 1);
    assert_eq!(stats.resubscribes, 1);
    let sent = mock.received(1);
    let l2 = |m: &str| {
        sent.iter()
            .filter(|(method, kind, coin)| method == m && kind == "l2" && coin == "AAA")
            .count()
    };
    assert_eq!(
        (l2("subscribe"), l2("unsubscribe")),
        (2, 1),
        "only AAA's l2 channel was resubscribed"
    );
    assert!(feed.cache().book("AAA").is_some());
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_coin_is_detected_and_resubscribed() {
    let mock = Mock::start().await;
    let mut cfg = config(&mock);
    cfg.core.stale_after_ms = 300;
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    subscribe(&feed, "BBB").await.expect("BBB live");
    collect(&mut rx, Duration::from_millis(200)).await;

    mock.silent.lock().expect("lock").insert("BBB".to_string());
    let events = until(&mut rx, "stale gap for BBB", |e| is_gap(e, Some("BBB"))).await;
    let MarketEvent::Gap { reason, .. } = events.last().expect("gap") else {
        unreachable!()
    };
    assert!(reason.contains("stale"), "{reason}");
    assert!(
        events.iter().any(|e| is_book(e, "AAA")),
        "AAA kept flowing meanwhile"
    );
    // The mock resumes a coin once it is unsubscribed, as a healthy resubscribe would.
    until(&mut rx, "BBB book after resubscribe", |e| is_book(e, "BBB")).await;
    let stats = feed.stats();
    assert_eq!((stats.connects, stats.disconnects), (1, 0));
    assert_eq!(stats.core.stale_coins, 1);
    let sent = mock.received(1);
    assert!(sent.contains(&("unsubscribe".into(), "trades".into(), "BBB".into())));
    assert!(!sent.contains(&("unsubscribe".into(), "trades".into(), "AAA".into())));
    feed.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meta_is_loaded_over_rest_and_decides_which_coins_are_probed() {
    let mock = Mock::start().await;
    let http = start_info_stub().await;
    let cfg = FeedConfig {
        http_url: http,
        load_meta: true,
        probe_unknown_coins: true,
        ..config(&mock)
    };
    let (feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    let events = until(&mut rx, "meta", |e| matches!(e, MarketEvent::Meta { .. })).await;
    let MarketEvent::Meta { assets, .. } = events.last().expect("meta") else {
        unreachable!()
    };
    // 6 first-dex assets, 7 xyz assets, 2 on each of 8 dexes and 1 on abcd (issue #33).
    assert_eq!(assets.len(), 30);
    assert_eq!(
        assets
            .iter()
            .find(|a| a.coin == "xyz:XYZ100")
            .map(|a| a.asset_id),
        Some(110_000)
    );
    assert_eq!(feed.cache().assets().len(), 30);
    assert_eq!(feed.cache().metas().len(), 11);

    // The typed REST client the server will proxy with.
    let rest = feed.rest();
    assert_eq!(rest.meta(None).await.expect("meta").universe.len(), 6);
    assert_eq!(
        rest.meta_and_asset_ctxs(None).await.expect("ctxs").1.len(),
        6
    );
    assert_eq!(
        rest.funding_history("BTC", 0, None)
            .await
            .expect("funding")
            .last()
            .expect("row")
            .time,
        1_795_212_000_074
    );
    assert_eq!(rest.l2_book("BTC").await.expect("book").coin, "BTC");
    let raw = rest
        .info_raw(&json!({"type": "allPerpMetas"}))
        .await
        .expect("raw");
    assert_eq!(raw.as_array().map(Vec::len), Some(11));
    assert!(
        matches!(rest.info_raw(&json!({"type": "nope"})).await, Err(FeedError::Http(m)) if m.contains("422"))
    );

    // A perp listed in meta is trusted: no probe connection. (The mock only trades AAA/BBB,
    // which is fine: BTC still gets a book.)
    subscribe(&feed, "BTC").await.expect("BTC live");
    assert_eq!((mock.connections(), feed.stats().probes), (1, 0));
    // A name meta does not know is probed first.
    subscribe(&feed, "AAA").await.expect("AAA live");
    assert_eq!((mock.connections(), feed.stats().probes), (2, 1));
    feed.shutdown().await;
}

/// A server restarted from a snapshot names the outcomes it still lists or holds; one missing
/// from the first `outcomeMeta` settled while it was down and is paid out now. One without a
/// published settlement yet is asked again, not forgotten.
#[tokio::test]
async fn outcomes_that_settled_while_down_are_reported_after_a_restart() {
    let mock = Mock::start().await;
    let http = start_info_stub().await;
    let cfg = FeedConfig {
        http_url: http,
        load_meta: true,
        meta_refresh: Duration::from_millis(300),
        known_outcomes: vec![7, 8],
        ..config(&mock)
    };
    let (_feed, mut rx) = Feed::spawn(cfg).expect("spawn");
    let events = until(&mut rx, "settlement", |e| {
        matches!(e, MarketEvent::OutcomeSettled { .. })
    })
    .await;
    let MarketEvent::OutcomeSettled {
        outcome,
        settle_fraction,
        ..
    } = events.last().expect("settled")
    else {
        unreachable!()
    };
    assert_eq!((*outcome, settle_fraction.to_string()), (7, "0.25".into()));
    // Outcome 8 has no settlement yet: nothing for it, and 7 is not reported twice.
    let later = collect(&mut rx, Duration::from_millis(1000)).await;
    assert!(
        !later
            .iter()
            .any(|e| matches!(e, MarketEvent::OutcomeSettled { .. })),
        "{later:?}"
    );
}

/// What `shadowbook record` does, against the mock: two coins, a file per coin per second (an
/// hour in real use), a dropped connection in the middle. The recording must replay exactly
/// what the feed released, the disconnect as a gap, and any sub-range of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_rolls_over_keeps_the_disconnect_as_a_gap_and_replays_any_range() {
    use sb_feed::archive::{self, ArchiveConfig, ArchiveWriter};
    use sb_feed::replay::SteppedReplay;

    let mock = Mock::start().await;
    let (feed, mut rx) = Feed::spawn(config(&mock)).expect("spawn");
    subscribe(&feed, "AAA").await.expect("AAA live");
    subscribe(&feed, "BBB").await.expect("BBB live");
    // Keep a copy of everything the feed releases on its way to the recorder.
    let released = Arc::new(Mutex::new(Vec::new()));
    let (tx, mut tee) = mpsc::channel(1024);
    let copy = released.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            copy.lock().expect("lock").push(event.clone());
            if tx.send(event).await.is_err() {
                break;
            }
        }
    });

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-live-recording-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let mut writer = ArchiveWriter::open(ArchiveConfig {
        rollover_ms: 1000,
        flush_every: Duration::from_millis(50),
        ..ArchiveConfig::new(&dir)
    })
    .expect("a new recording");
    let stop = async {
        tokio::time::sleep(Duration::from_millis(1300)).await;
        mock.kill_connections();
        tokio::time::sleep(Duration::from_millis(2300)).await;
    };
    archive::record(&feed, &mut tee, &mut writer, stop)
        .await
        .expect("recorded until stopped");
    writer.finish().expect("files closed");
    assert_eq!(feed.stats().disconnects, 1);

    // One file per coin per period, all of them indexed.
    let summary = archive::summarize(&dir).expect("readable");
    let stream = |name: &str| {
        summary
            .streams
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no {name} in {summary:?}"))
    };
    for coin in ["AAA", "BBB"] {
        let s = stream(coin);
        assert!(s.files >= 3, "{coin}: {} files", s.files);
        assert_eq!((s.unindexed, s.unfinished), (0, 0));
        for seg in &s.segments {
            assert!(seg.first_ms >= seg.bucket_ms && seg.last_ms < seg.bucket_ms + 1000);
            assert!(dir.join(&seg.file).is_file());
        }
    }
    // The disconnect is a recorded gap, listed with its reason.
    assert_eq!(stream("feed").gap_count, 1, "{:?}", stream("feed").gaps);

    // Replayed, the recording is what the feed released, in time order.
    let mut expected = released.lock().expect("lock").clone();
    expected.retain(|e| !matches!(e, MarketEvent::Meta { .. }));
    expected.sort_by_key(MarketEvent::time_ms);
    let mut replay = SteppedReplay::open(&dir).expect("opens");
    let mut replayed = Vec::new();
    let mut gap_at = None;
    while let Some(event) = replay.release().expect("readable") {
        if is_gap(&event, None) {
            gap_at = Some(replayed.len());
            // The existing feed-gap behaviour: no book is served across it.
            assert!(replay.visible().book("AAA").is_none());
            assert!(replay.visible().book("BBB").is_none());
        }
        replayed.push(event);
    }
    assert_eq!(replayed.len(), expected.len());
    assert_eq!(replayed, expected);
    let gap_at = gap_at.expect("the disconnect replays as a gap");
    assert!(replayed[gap_at..].iter().any(|e| is_book(e, "AAA")));
    assert_ordered(&replayed);
    for coin in ["AAA", "BBB"] {
        let seq = tids(&replayed, coin);
        assert_eq!(seq.len() as u64, stream(coin).trades);
        assert!(seq.len() > 100, "{coin}: {} trades", seq.len());
        assert!(
            seq.windows(2).all(|w| w[1] == w[0] + 2),
            "{coin} trades have a hole or duplicate across files: {seq:?}"
        );
    }

    // A range that starts and ends inside files, across the disconnect.
    let first = stream("AAA").segments[1].bucket_ms;
    let (from, until) = (first + 250, first + 1750);
    let window: Vec<MarketEvent> = expected
        .iter()
        .filter(|e| (from..until).contains(&e.time_ms()))
        .cloned()
        .collect();
    assert!(window.len() > 100 && window.len() < expected.len());
    let mut ranged = SteppedReplay::window(&dir, Some(from), Some(until)).expect("opens");
    let mut got = Vec::new();
    while let Some(event) = ranged.release().expect("readable") {
        got.push(event);
    }
    assert_eq!(got, window);
}
