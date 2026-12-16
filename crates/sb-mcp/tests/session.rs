//! An agent's whole paper-trading session over MCP, against a real server replaying the bundled
//! BTC recording: the JSON-RPC handshake, market data, a resting order with its queue place,
//! cancels, a market fill, funding and reset, notes, and the errors a model must be able to read.

use std::path::PathBuf;
use std::time::Duration;

use sb_mcp::{McpConfig, Session};
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

async fn server() -> Server {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let record_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("sb-mcp")
        .join(format!("{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&record_dir).unwrap();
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
        record_dir: Some(record_dir),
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

fn session(server: &Server, seed: u8) -> Session {
    Session::new(McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [seed; 32],
        admin_token: None,
    })
    .expect("session")
}

/// Calls a tool through the JSON-RPC layer; returns the parsed answer and whether it is an error.
async fn call(s: &Session, name: &str, args: Value) -> (Value, bool) {
    let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                     "params": {"name": name, "arguments": args}});
    let reply = s.handle(&msg).await.expect("a reply");
    let result = &reply["result"];
    let text = result["content"][0]["text"].as_str().expect("text content");
    let is_error = result["isError"].as_bool().expect("isError");
    let value = serde_json::from_str(text).unwrap_or(Value::String(text.to_string()));
    (value, is_error)
}

async fn ok(s: &Session, name: &str, args: Value) -> Value {
    let (v, err) = call(s, name, args.clone()).await;
    assert!(!err, "{name} {args} failed: {v}");
    assert_eq!(v["paper"], true, "{name} answer is marked paper: {v}");
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_trades_a_whole_session() {
    let server = server().await;
    let s = session(&server, 0x42);

    let market = ok(&s, "get_market", json!({"coin": "BTC", "depth": 3})).await;
    assert_eq!(market["bids"].as_array().unwrap().len(), 3, "{market}");
    assert_eq!(market["asks"].as_array().unwrap().len(), 3);
    let best_bid: f64 = market["bids"][0]["px"].as_str().unwrap().parse().unwrap();

    let account = ok(&s, "get_account", json!({})).await;
    assert_eq!(account["address"], s.address());
    assert!(account["positions"].as_array().unwrap().is_empty());

    // A bid well below the touch rests, and the answer says where it sits in the queue.
    let px = format!("{}", (best_bid * 0.97).round());
    let placed = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px}),
    )
    .await;
    let oid = placed["response"]["response"]["data"]["statuses"][0]["resting"]["oid"]
        .as_u64()
        .unwrap_or_else(|| panic!("not resting: {placed}"));
    assert!(
        placed["queue"].is_object(),
        "queue place reported: {placed}"
    );

    let queue = ok(&s, "paper_queue_position", json!({"oid": oid})).await;
    assert_eq!(queue["orders"].as_array().unwrap().len(), 1, "{queue}");
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert_eq!(open["orders"][0]["oid"], oid);

    let cancelled = ok(&s, "cancel_all", json!({"coin": "BTC"})).await;
    assert_eq!(cancelled["cancelled"], 1, "{cancelled}");
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert!(open["orders"].as_array().unwrap().is_empty());

    // A market order fills against the mirrored book.
    ok(&s, "set_leverage", json!({"coin": "BTC", "leverage": 5})).await;
    let filled = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": 0.002}),
    )
    .await;
    let status = &filled["response"]["response"]["data"]["statuses"][0];
    assert_eq!(status["filled"]["totalSz"], "0.002", "{filled}");
    let account = ok(&s, "get_account", json!({})).await;
    assert_eq!(account["positions"][0]["szi"], "0.002", "{account}");
    assert_eq!(account["positions"][0]["leverage"]["value"], 5, "{account}");
    let fills = ok(&s, "get_user_fills", json!({"limit": 5})).await;
    assert_eq!(fills["fills"].as_array().unwrap().len(), 1, "{fills}");

    let note = ok(
        &s,
        "session_annotate",
        json!({"text": "bought the dip", "kind": "decision"}),
    )
    .await;
    assert_eq!(note["annotation"]["text"], "bought the dip", "{note}");

    let funded = ok(&s, "paper_fund_account", json!({"amount": "5000"})).await;
    assert!(funded["account"].is_object(), "{funded}");
    ok(&s, "paper_reset_account", json!({"balance": "2500"})).await;
    let account = ok(&s, "get_account", json!({})).await;
    assert!(
        account["positions"].as_array().unwrap().is_empty(),
        "{account}"
    );
    assert_eq!(
        account["marginSummary"]["accountValue"], "2500.0",
        "{account}"
    );

    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mistakes_come_back_as_readable_tool_errors() {
    let server = server().await;
    let s = session(&server, 0x43);

    let (v, err) = call(&s, "get_market", json!({"coin": "btc"})).await;
    assert!(err && v.as_str().unwrap().contains("case-sensitive"), "{v}");
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "up", "size": "1"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("buy or sell"), "{v}");
    // Hyperliquid's own rejection text reaches the model.
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": "1"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().starts_with("rejected: "), "{v}");
    let (v, err) = call(&s, "cancel_order", json!({"coin": "BTC", "oid": 999_999})).await;
    assert!(err && v.as_str().unwrap().starts_with("rejected: "), "{v}");

    // Unknown tools and methods are protocol errors.
    let reply = s
        .handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                        "params": {"name": "withdraw", "arguments": {}}}))
        .await
        .unwrap();
    assert_eq!(reply["error"]["code"], -32602);
    let reply = s
        .handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}))
        .await
        .unwrap();
    assert_eq!(reply["error"]["code"], -32601);
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speaks_mcp_over_a_byte_stream() {
    let server = server().await;
    let cfg = McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x44; 32],
        admin_token: None,
    };
    let (client, server_end) = tokio::io::duplex(1 << 16);
    let (read_half, write_half) = tokio::io::split(server_end);
    let task = tokio::spawn(sb_mcp::serve(cfg, read_half, write_half));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut lines = BufReader::new(client_read).lines();

    let send = |v: Value| format!("{v}\n");
    client_write
        .write_all(
            send(
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}}}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "shadowbook");

    // The notification gets no answer; the next line answers tools/list.
    client_write
        .write_all(
            send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).as_bytes(),
        )
        .await
        .unwrap();
    client_write.write_all(b"not json\n").await.unwrap();
    let bad: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(bad["error"]["code"], -32700);
    client_write
        .write_all(send(json!({"jsonrpc": "2.0", "id": "x", "method": "tools/list"})).as_bytes())
        .await
        .unwrap();
    let list: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(list["id"], "x");
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 12, "{names:?}");
    assert!(names.contains(&"place_order") && names.contains(&"paper_queue_position"));

    // End of input ends the server.
    client_write.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("serve returns at end of input")
        .unwrap()
        .unwrap();
    server.shutdown().await.expect("server stops");
}
