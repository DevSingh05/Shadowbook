//! Shared harness: a server on a random port in replay mode, an HTTP client, a signing wallet
//! and the structural JSON comparison used against `fixtures/info`.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

pub fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn fixture(name: &str) -> Value {
    let path = repo().join("fixtures/info").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

/// The default test configuration: replay of the BTC recording as fast as possible (the book
/// then stays at the recording's last state), a random port, and a short modelled latency so
/// the suite stays quick.
pub fn config() -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        latency_ms: Some(20),
        latency_jitter_ms: Some(0),
        replay: Some(ReplayConfig {
            recording: repo().join("fixtures/ws/BTC.all.jsonl"),
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: None,
        }),
        ..ServerConfig::default()
    }
}

pub struct TestServer {
    pub server: Server,
    pub base: String,
    pub http: reqwest::Client,
}

pub async fn start_with(cfg: ServerConfig) -> TestServer {
    let server = Server::start(cfg).await.expect("server starts");
    let base = format!("http://{}", server.local_addr());
    let t = TestServer {
        server,
        base,
        http: reqwest::Client::new(),
    };
    // Wait until the whole recording has been replayed: from then on the book is static, so
    // prices in the tests are deterministic.
    for _ in 0..3000 {
        if t.server.state().rt.feed_ended() && t.server.state().market.cache().book("BTC").is_some()
        {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the replay did not finish");
}

pub async fn start() -> TestServer {
    start_with(config()).await
}

impl TestServer {
    pub async fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .json(body)
            .send()
            .await
            .expect("request");
        let status = r.status().as_u16();
        let text = r.text().await.expect("body");
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    pub async fn info(&self, body: Value) -> Value {
        let (status, value) = self.post("/info", &body).await;
        assert_eq!(status, 200, "info {body} -> {value}");
        value
    }

    pub async fn exchange(&self, body: &Value) -> Value {
        let (status, value) = self.post("/exchange", body).await;
        assert_eq!(status, 200, "exchange {body} -> {value}");
        value
    }

    pub async fn get(&self, path: &str) -> Value {
        let r = self
            .http
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("request");
        assert!(r.status().is_success(), "GET {path}: {}", r.status());
        r.json().await.expect("json")
    }

    pub async fn ws(&self) -> Ws {
        let url = format!("ws://{}/ws", self.server.local_addr());
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("ws connect");
        Ws { socket }
    }
}

pub struct Ws {
    pub socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

impl Ws {
    pub async fn send(&mut self, v: Value) {
        self.send_text(&v.to_string()).await;
    }

    pub async fn send_text(&mut self, text: &str) {
        self.socket
            .send(Message::Text(text.into()))
            .await
            .expect("ws send");
    }

    /// The next text frame as raw text.
    pub async fn next_text(&mut self) -> String {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(10), self.socket.next())
                .await
                .expect("a websocket frame within 10 s")
                .expect("stream open")
                .expect("frame");
            if let Message::Text(t) = msg {
                return t.to_string();
            }
        }
    }

    pub async fn next(&mut self) -> Value {
        serde_json::from_str(&self.next_text().await).expect("frame is JSON")
    }

    /// Skips frames until one is on `channel`.
    pub async fn next_on(&mut self, channel: &str) -> Value {
        loop {
            let v = self.next().await;
            if v["channel"] == channel {
                return v;
            }
        }
    }
}

static NONCE: AtomicU64 = AtomicU64::new(0);

/// A fresh wall-clock nonce, unique across the test binary.
pub fn nonce() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    now + NONCE.fetch_add(1, Ordering::Relaxed)
}

pub struct Wallet {
    pub key: [u8; 32],
    pub address: String,
    pub source: Source,
}

impl Wallet {
    /// A deterministic throwaway key; `seed` only has to differ between wallets.
    pub fn new(seed: u8, source: Source) -> Self {
        let mut key = [seed; 32];
        key[0] = 0x11;
        let address = sb_signing::address_from_private_key(&key)
            .unwrap()
            .to_string();
        Self {
            key,
            address,
            source,
        }
    }

    /// The `/exchange` body for an L1 action, signed the way the SDKs do.
    pub fn l1(&self, action: Value) -> Value {
        self.l1_with(action, nonce(), None)
    }

    pub fn l1_with(&self, action: Value, nonce: u64, expires_after: Option<u64>) -> Value {
        let sig =
            sb_signing::sign_l1_action(&self.key, &action, nonce, None, expires_after, self.source)
                .expect("sign");
        // The Python SDK always sends both optional keys, as nulls when unset.
        json!({
            "action": action,
            "nonce": nonce,
            "signature": sig.to_value(),
            "vaultAddress": null,
            "expiresAfter": expires_after,
        })
    }

    /// The `/exchange` body for an L1 action signed for `vault` (a sub-account or vault): the
    /// address is hashed into the signature and sent as `vaultAddress`.
    pub fn l1_vault(&self, action: Value, vault: &str) -> Value {
        let n = nonce();
        let address: sb_signing::Address = vault.parse().expect("vault address");
        let sig =
            sb_signing::sign_l1_action(&self.key, &action, n, Some(&address), None, self.source)
                .expect("sign");
        json!({
            "action": action,
            "nonce": n,
            "signature": sig.to_value(),
            "vaultAddress": vault,
            "expiresAfter": null,
        })
    }

    /// The `/exchange` body for a user-signed action. `action` must hold `signatureChainId`
    /// and `hyperliquidChain`.
    pub fn user_signed(&self, action: Value, nonce: u64) -> Value {
        let sig = sb_signing::sign_user_signed_action(&self.key, &action).expect("sign");
        json!({"action": action, "nonce": nonce, "signature": sig.to_value()})
    }
}

pub fn limit(asset: u32, buy: bool, px: &str, sz: &str, tif: &str) -> Value {
    json!({"a": asset, "b": buy, "p": px, "s": sz, "r": false, "t": {"limit": {"tif": tif}}})
}

pub fn order_action(orders: Vec<Value>) -> Value {
    json!({"type": "order", "orders": orders, "grouping": "na"})
}

pub fn statuses(response: &Value) -> &Vec<Value> {
    assert_eq!(response["status"], "ok", "{response}");
    response["response"]["data"]["statuses"]
        .as_array()
        .unwrap_or_else(|| panic!("no statuses in {response}"))
}

/// Keys whose value may be `null` on one side and a value on the other.
const NULLABLE: &[&str] = &["liquidationPx", "cloid", "tif", "twapId", "referredBy"];

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Checks that `ours` has the same shape as `theirs`: the same keys in the same order and the
/// same JSON type at every position. Every element of an array of ours must match some element
/// of the fixture's array (rows of a fixture can differ in their optional keys).
pub fn same_shape(ours: &Value, theirs: &Value, path: &str) -> Result<(), String> {
    match (ours, theirs) {
        (Value::Object(a), Value::Object(b)) => {
            let ka: Vec<&String> = a.keys().collect();
            let kb: Vec<&String> = b.keys().collect();
            if ka != kb {
                return Err(format!("{path}: keys {ka:?} != fixture keys {kb:?}"));
            }
            for (k, va) in a {
                let vb = &b[k];
                if (va.is_null() || vb.is_null()) && NULLABLE.contains(&k.as_str()) {
                    continue;
                }
                same_shape(va, vb, &format!("{path}.{k}"))?;
            }
            Ok(())
        }
        (Value::Array(a), Value::Array(b)) => {
            for (i, va) in a.iter().enumerate() {
                let Some(first) = b.first() else {
                    return Err(format!("{path}[{i}]: the fixture array is empty"));
                };
                if !b.iter().any(|vb| same_shape(va, vb, "").is_ok()) {
                    return same_shape(va, first, &format!("{path}[{i}]"));
                }
            }
            Ok(())
        }
        (a, b) if kind(a) == kind(b) => Ok(()),
        (a, b) => Err(format!("{path}: {} != fixture {}", kind(a), kind(b))),
    }
}

pub fn assert_shape(ours: &Value, fixture_name: &str) {
    let theirs = fixture(fixture_name);
    if let Err(e) = same_shape(ours, &theirs, "$") {
        panic!("{fixture_name}: {e}\nours: {ours}");
    }
}
