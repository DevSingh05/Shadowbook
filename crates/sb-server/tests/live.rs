//! Live mode against an in-process stand-in for mainnet (127.0.0.1 only): coins are subscribed
//! on first use, market data is proxied byte for byte, and orders are refused once a coin's
//! data is stale.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use common::*;
use sb_server::{Server, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};

/// The body the stand-in gives for `spotMeta`: odd spacing and key order that a re-serializing
/// proxy would not preserve.
const RAW_SPOT_META: &str = "{ \"universe\" : [],\n  \"tokens\":[ ] ,\"zeta\":1,\"alpha\":2.50 }";

struct Upstream {
    /// When set, nothing but pongs is sent any more.
    silent: AtomicBool,
    info_requests: AtomicUsize,
    subscribed: std::sync::Mutex<Vec<String>>,
}

async fn upstream_info(State(up): State<Arc<Upstream>>, body: String) -> impl IntoResponse {
    up.info_requests.fetch_add(1, Ordering::SeqCst);
    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let json_type = [("content-type", "application/json")];
    match request["type"].as_str() {
        Some("allPerpMetas") => (
            axum::http::StatusCode::OK,
            json_type,
            fixture("allPerpMetas.response.json").to_string(),
        ),
        Some("spotMeta") => (
            axum::http::StatusCode::OK,
            json_type,
            RAW_SPOT_META.to_string(),
        ),
        Some("allMids") => (
            axum::http::StatusCode::OK,
            json_type,
            r#"{"BTC":"100.5"}"#.to_string(),
        ),
        _ => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            json_type,
            "null".to_string(),
        ),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn book(coin: &str) -> Value {
    json!({"coin": coin, "time": now_ms() - 100, "levels": [
        [{"px": "100.0", "sz": "50.0", "n": 3}, {"px": "99.0", "sz": "50.0", "n": 2}],
        [{"px": "101.0", "sz": "50.0", "n": 4}, {"px": "102.0", "sz": "50.0", "n": 1}]]})
}

async fn upstream_ws(
    State(up): State<Arc<Upstream>>,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    upgrade.on_upgrade(move |socket| serve_ws(socket, up))
}

async fn serve_ws(mut socket: WebSocket, up: Arc<Upstream>) {
    let mut coins: Vec<String> = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            msg = socket.recv() => {
                let Some(Ok(Message::Text(text))) = msg else { return };
                let v: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                match v["method"].as_str() {
                    Some("ping") => {
                        let _ = socket.send(Message::Text(r#"{"channel":"pong"}"#.into())).await;
                    }
                    Some("subscribe") => {
                        let sub = &v["subscription"];
                        let ack = json!({"channel": "subscriptionResponse",
                            "data": {"method": "subscribe", "subscription": sub}});
                        let _ = socket.send(Message::Text(ack.to_string().into())).await;
                        if sub["type"] == "l2" {
                            let coin = sub["c"].as_str().unwrap_or_default().to_string();
                            up.subscribed.lock().unwrap().push(coin.clone());
                            let snapshot = json!({"channel": "l2", "data": {"s": book(&coin)}});
                            let _ = socket.send(Message::Text(snapshot.to_string().into())).await;
                            coins.push(coin);
                        }
                    }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                if up.silent.load(Ordering::SeqCst) {
                    continue;
                }
                // Keep the coins alive with top-of-book frames.
                for coin in &coins {
                    let bbo = json!({"channel": "bbo", "data": {"coin": coin, "time": now_ms() - 100,
                        "bbo": [{"px": "100.0", "sz": "50.0", "n": 3}, {"px": "101.0", "sz": "50.0", "n": 4}]}});
                    if socket.send(Message::Text(bbo.to_string().into())).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

async fn start_upstream() -> (Arc<Upstream>, std::net::SocketAddr) {
    let up = Arc::new(Upstream {
        silent: AtomicBool::new(false),
        info_requests: AtomicUsize::new(0),
        subscribed: std::sync::Mutex::new(Vec::new()),
    });
    let app = axum::Router::new()
        .route("/info", post(upstream_info))
        .route("/ws", get(upstream_ws))
        .with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (up, addr)
}

#[tokio::test]
async fn live_mode_subscribes_on_first_use_proxies_raw_and_refuses_stale_coins() {
    let (up, addr) = start_upstream().await;
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream_http: format!("http://{addr}"),
        upstream_ws: format!("ws://{addr}/ws"),
        latency_ms: Some(20),
        latency_jitter_ms: Some(0),
        stale_after_ms: 1500,
        max_coins: 2,
        // The mock counts subscriptions; the standby connection is tested in sb-feed.
        feed_standby: false,
        request_timeout_ms: 8000,
        ..ServerConfig::default()
    };
    let server = Server::start(cfg).await.expect("server starts");
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let health = t.get("/shadowbook/health").await;
    assert_eq!(health["feed"]["mode"], "live");
    // No coin is needed yet, so no connection is open: idle, not a fault.
    assert_eq!(health["feed"]["connected"], false);
    assert_eq!(health["feed"]["state"], "idle");
    assert!(
        up.subscribed.lock().unwrap().is_empty(),
        "nothing is subscribed before first use"
    );

    // Proxied market data is passed on byte for byte, not re-serialized.
    let r = t
        .http
        .post(format!("{}/info", t.base))
        .json(&json!({"type": "spotMeta"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers().get("content-type").unwrap(), "application/json");
    assert_eq!(r.text().await.unwrap(), RAW_SPOT_META);
    // ... and an upstream failure keeps its status and body.
    let (status, body) = t
        .post(
            "/info",
            &json!({"type": "candleSnapshot", "req": {
        "coin": "NOPE", "interval": "1h", "startTime": 1}}),
        )
        .await;
    assert_eq!((status, body), (500, Value::Null));
    // Static market data is cached: a second request does not go upstream again.
    let before = up.info_requests.load(Ordering::SeqCst);
    t.info(json!({"type": "spotMeta"})).await;
    assert_eq!(up.info_requests.load(Ordering::SeqCst), before);

    // The first order subscribes the coin, waits for its first book and fills against it.
    let w = Wallet::new(40, Source::Testnet);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "105", "1", "Ioc")])))
        .await;
    let filled = &statuses(&r)[0]["filled"];
    assert_eq!(filled["avgPx"], "101.0", "{r}");
    assert_eq!(*up.subscribed.lock().unwrap(), vec!["BTC".to_string()]);
    let health = t.get("/shadowbook/health").await;
    assert_eq!(health["feed"]["coins"][0]["coin"], "BTC");
    assert_eq!(health["feed"]["coins"][0]["fresh"], true);
    assert_eq!(health["feed"]["state"], "connected");
    // A market-data request subscribes on first use too.
    let eth = t.info(json!({"type": "l2Book", "coin": "ETH"})).await;
    assert_eq!(eth["levels"][1][0]["px"], "101.0");
    assert!(up.subscribed.lock().unwrap().contains(&"ETH".to_string()));

    // The coin limit (two here) refuses a third coin instead of subscribing it upstream.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(110_000, true, "105", "1", "Ioc")])))
        .await;
    assert_eq!(r["status"], "err");
    assert!(
        r["response"]
            .as_str()
            .unwrap()
            .contains("limit of 2 subscribed coins"),
        "{r}"
    );
    assert_eq!(up.subscribed.lock().unwrap().len(), 2);

    // Upstream goes quiet: after `stale_after_ms` orders are refused instead of filled on the
    // old book, and nothing changes in the account.
    up.silent.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "105", "1", "Ioc")])))
        .await;
    assert_eq!(r["status"], "err", "{r}");
    let message = r["response"].as_str().unwrap();
    assert!(message.contains("no live market data for BTC"), "{message}");
    assert!(message.contains("not accepted"), "{message}");
    let fills = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    assert_eq!(fills.as_array().unwrap().len(), 1);
    let health = t.get("/shadowbook/health").await;
    assert_eq!(health["feed"]["coins"][0]["fresh"], false);
    // A websocket subscription to the quiet coin is still taken (mainnet keeps a quiet book's
    // subscription too); it is not answered "Invalid subscription".
    let mut ws = t.ws().await;
    ws.send(json!({"method": "subscribe", "subscription": {"type": "bbo", "coin": "BTC"}}))
        .await;
    let first = ws.next().await;
    assert_eq!(first["channel"], "subscriptionResponse", "{first}");

    // Data flows again: orders are accepted again.
    up.silent.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "105", "1", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    t.server.shutdown().await.unwrap();
}
