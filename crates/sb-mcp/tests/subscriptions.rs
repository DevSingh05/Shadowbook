//! Resource subscriptions over a byte stream, as a client sees them on stdio: subscribe, trade,
//! and `notifications/resources/updated` arrives for the resources the trade changed.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use sb_mcp::McpConfig;
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};

type Reader = Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

async fn server() -> Server {
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        latency_ms: Some(20),
        latency_jitter_ms: Some(0),
        replay: Some(ReplayConfig {
            recording: repo().join("fixtures/ws/BTC.all.jsonl"),
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: None,
        }),
        record_dir: None,
        ..ServerConfig::default()
    };
    let server = Server::start(cfg).await.expect("server starts");
    for _ in 0..3000 {
        if server.state().rt.feed_ended() && server.state().market.cache().book("BTC").is_some() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the replay did not finish");
}

struct Client {
    lines: Reader,
    write: WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
    /// Notifications read while waiting for a reply.
    seen: Vec<String>,
}

impl Client {
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let msg = self.read(Duration::from_secs(10)).await.expect("a reply");
            if msg["id"] == id {
                return msg;
            }
        }
    }

    async fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self
            .request("tools/call", json!({"name": name, "arguments": args}))
            .await;
        assert_eq!(r["result"]["isError"], false, "{name}: {r}");
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    /// The next message, recording notifications; `None` after `wait` of silence.
    async fn read(&mut self, wait: Duration) -> Option<Value> {
        let line = tokio::time::timeout(wait, self.lines.next_line())
            .await
            .ok()?
            .unwrap()
            .expect("the server is still talking");
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg["method"] == "notifications/resources/updated" {
            assert!(msg.get("id").is_none());
            self.seen
                .push(msg["params"]["uri"].as_str().unwrap().to_string());
        }
        Some(msg)
    }

    /// Every resource notified until `wait` passes with nothing new.
    async fn updates(&mut self, wait: Duration) -> BTreeSet<String> {
        while self.read(wait).await.is_some() {}
        std::mem::take(&mut self.seen).into_iter().collect()
    }
}

fn set(uris: &[&str]) -> BTreeSet<String> {
    uris.iter().map(|u| format!("shadowbook://{u}")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fills_and_order_changes_are_pushed_to_subscribers() {
    let server = server().await;
    let cfg = McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x5a; 32],
        admin_token: None,
        limits: Default::default(),
    };
    let (client, server_end) = tokio::io::duplex(1 << 20);
    let (read_half, write_half) = tokio::io::split(server_end);
    let task = tokio::spawn(sb_mcp::serve(cfg, read_half, write_half));
    let (client_read, write) = tokio::io::split(client);
    let mut c = Client {
        lines: BufReader::new(client_read).lines(),
        write,
        next_id: 0,
        seen: Vec::new(),
    };
    let quiet = Duration::from_millis(700);

    let init = c
        .request(
            "initialize",
            json!({"protocolVersion": "2025-11-25", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}),
        )
        .await;
    assert_eq!(
        init["result"]["capabilities"]["resources"]["subscribe"],
        true
    );
    let list = c.request("resources/list", json!({})).await;
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    for u in ["shadowbook://orders", "shadowbook://fills"] {
        assert!(uris.contains(&u), "{uris:?}");
    }
    let bad = c
        .request("resources/subscribe", json!({"uri": "shadowbook://nope"}))
        .await;
    assert_eq!(bad["error"]["code"], -32002);

    for u in ["account", "fills", "orders", "journal"] {
        let r = c
            .request(
                "resources/subscribe",
                json!({"uri": format!("shadowbook://{u}")}),
            )
            .await;
        assert_eq!(r["result"], json!({}), "{r}");
    }
    // Give the websocket a moment to subscribe before the first trade.
    assert!(c.updates(quiet).await.is_empty());

    // A market buy fills: every subscribed resource changed.
    c.tool(
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001"}),
    )
    .await;
    assert_eq!(
        c.updates(quiet).await,
        set(&["account", "fills", "journal", "orders"])
    );

    // A resting order changes only the orders; so does its cancel.
    let mid: f64 = c.tool("get_market", json!({"coin": "BTC"})).await["markPx"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let px = ((mid * 0.97) as u64).to_string();
    c.tool(
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px}),
    )
    .await;
    assert_eq!(c.updates(quiet).await, set(&["orders"]));
    let read = c
        .request("resources/read", json!({"uri": "shadowbook://orders"}))
        .await;
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains(&px), "{text}");
    c.tool("cancel_all", json!({})).await;
    assert_eq!(c.updates(quiet).await, set(&["orders"]));

    // Switching to a sub-account: every subscriber now shows another account.
    c.tool("create_sub_account", json!({"name": "scalper"}))
        .await;
    c.updates(quiet).await;
    c.tool("use_account", json!({"account": "scalper"})).await;
    assert_eq!(
        c.updates(quiet).await,
        set(&["account", "fills", "journal", "orders"])
    );

    // Unsubscribed resources stay quiet.
    for u in ["journal", "orders", "account"] {
        c.request(
            "resources/unsubscribe",
            json!({"uri": format!("shadowbook://{u}")}),
        )
        .await;
    }
    c.tool(
        "sub_account_transfer",
        json!({"sub_account": "scalper", "amount": 500, "to": "sub"}),
    )
    .await;
    c.tool(
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001"}),
    )
    .await;
    assert_eq!(c.updates(quiet).await, set(&["fills"]));
    c.request(
        "resources/unsubscribe",
        json!({"uri": "shadowbook://fills"}),
    )
    .await;
    c.tool(
        "place_order",
        json!({"coin": "BTC", "side": "sell", "size": "0.001"}),
    )
    .await;
    assert!(c.updates(quiet).await.is_empty());

    drop(c);
    task.await.unwrap().unwrap();
    server.shutdown().await.expect("server stops");
}
