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
        limits: Default::default(),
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
    let best_bid: f64 = market["bids"][0][0].as_str().unwrap().parse().unwrap();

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
    ok(
        &s,
        "paper_reset_account",
        json!({"balance": "2500", "confirm": true}),
    )
    .await;
    let account = ok(&s, "get_account", json!({})).await;
    assert!(
        account["positions"].as_array().unwrap().is_empty(),
        "{account}"
    );
    assert_eq!(
        account["marginSummary"]["accountValue"], "2500",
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
        .handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "sampling/createMessage"}))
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
        limits: Default::default(),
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
    assert_eq!(names.len(), 54, "{names:?}");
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

fn statuses(v: &Value) -> &Vec<Value> {
    v["response"]["response"]["data"]["statuses"]
        .as_array()
        .unwrap_or_else(|| panic!("no statuses in {v}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn brackets_modify_close_and_protect_a_position() {
    let server = server().await;
    let s = session(&server, 0x45);
    let market = ok(&s, "get_market", json!({"coin": "BTC"})).await;
    let bid: f64 = market["bids"][0][0].as_str().unwrap().parse().unwrap();
    let px = |f: f64| format!("{}", (bid * f).round());

    // A bracket: the parent rests, both legs wait for it.
    let placed = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.97),
               "take_profit": px(1.2), "stop_loss": px(0.9),
               "cloid": "0x0123456789abcdef0123456789abcdef"}),
    )
    .await;
    let st = statuses(&placed);
    assert_eq!(st.len(), 3, "{placed}");
    let parent = st[0]["resting"]["oid"].as_u64().expect("parent rests");
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert_eq!(
        open["orders"][0]["children"].as_array().unwrap().len(),
        2,
        "{open}"
    );
    assert_eq!(
        open["orders"][0]["cloid"],
        "0x0123456789abcdef0123456789abcdef"
    );

    // Modify is cancel-and-replace: a new oid at the new price, same side, legs moved along.
    let moved = ok(
        &s,
        "modify_order",
        json!({"oid": parent, "price": px(0.96)}),
    )
    .await;
    let new_oid = moved["oid"]
        .as_u64()
        .unwrap_or_else(|| panic!("new oid: {moved}"));
    assert_ne!(new_oid, parent);
    assert!(moved["queue"].is_object(), "{moved}");
    let old = ok(&s, "get_order_status", json!({"oid": parent})).await;
    assert_eq!(old["order"]["status"], "canceled", "{old}");
    let status = ok(&s, "get_order_status", json!({"oid": new_oid})).await;
    let order = &status["order"];
    assert_eq!(order["side"], "buy", "{status}");
    assert_eq!(
        order["cloid"], "0x0123456789abcdef0123456789abcdef",
        "{status}"
    );
    assert_eq!(
        order["px"].as_str().unwrap().parse::<f64>().unwrap(),
        px(0.96).parse::<f64>().unwrap()
    );
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert_eq!(
        open["orders"][0]["children"].as_array().unwrap().len(),
        2,
        "legs moved: {open}"
    );
    let (v, err) = call(&s, "modify_order", json!({"oid": 424_242})).await;
    assert!(err && v.as_str().unwrap().contains("no open order"), "{v}");
    ok(&s, "cancel_all", json!({})).await;

    // Open a position, protect it, close half, then the rest.
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    let protect = ok(
        &s,
        "set_position_tpsl",
        json!({"coin": "BTC", "take_profit": px(1.3), "stop_loss": px(0.8)}),
    )
    .await;
    assert!(
        statuses(&protect)
            .iter()
            .all(|s| s["resting"]["oid"].is_u64()),
        "{protect}"
    );
    let half = ok(
        &s,
        "close_position",
        json!({"coin": "BTC", "fraction": 0.5}),
    )
    .await;
    assert_eq!(half["closed"], "0.001", "{half}");
    let account = ok(&s, "get_account", json!({})).await;
    assert_eq!(account["positions"][0]["szi"], "0.001", "{account}");
    ok(&s, "close_position", json!({"coin": "BTC"})).await;
    let (v, err) = call(&s, "close_position", json!({"coin": "BTC"})).await;
    assert!(
        err && v.as_str().unwrap().contains("no open BTC position"),
        "{v}"
    );
    let (v, err) = call(
        &s,
        "set_position_tpsl",
        json!({"coin": "BTC", "stop_loss": "1"}),
    )
    .await;
    assert!(err, "{v}");

    // Isolated margin on an isolated position.
    ok(
        &s,
        "set_leverage",
        json!({"coin": "BTC", "leverage": 10, "cross": false}),
    )
    .await;
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "sell", "size": "0.002"}),
    )
    .await;
    let before = ok(&s, "get_account", json!({})).await;
    ok(
        &s,
        "update_isolated_margin",
        json!({"coin": "BTC", "amount": "25"}),
    )
    .await;
    let after = ok(&s, "get_account", json!({})).await;
    let margin = |a: &Value| {
        a["positions"][0]["marginUsed"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    assert!(
        (margin(&after) - margin(&before) - 25.0).abs() < 0.01,
        "{before} {after}"
    );

    ok(&s, "schedule_cancel", json!({"seconds": 60})).await;
    ok(&s, "schedule_cancel", json!({})).await;
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_limits_refuse_orders_before_they_are_sent() {
    let server = server().await;
    let s = Session::new(McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x46; 32],
        admin_token: None,
        limits: sb_mcp::RiskLimits {
            max_order_notional: Some("50".parse().unwrap()),
            coins: Some(vec!["BTC".into()]),
            ..Default::default()
        },
    })
    .unwrap();
    let limits = ok(&s, "get_risk_limits", json!({})).await;
    assert_eq!(limits["limits"]["max_order_notional"], "50", "{limits}");
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.01"}),
    )
    .await;
    assert!(
        err && v.as_str().unwrap().contains("max_order_notional"),
        "{v}"
    );
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "ETH", "side": "buy", "size": "0.01", "price": "1000"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("allowed coins"), "{v}");
    // Nothing reached the exchange.
    let fills = ok(&s, "get_user_fills", json!({})).await;
    assert!(fills["fills"].as_array().unwrap().is_empty());
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert!(open["orders"].as_array().unwrap().is_empty());
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previews_estimates_and_market_reads() {
    let server = server().await;
    let s = session(&server, 0x47);

    let est = ok(
        &s,
        "estimate_fill",
        json!({"coin": "BTC", "side": "buy", "size": "0.5"}),
    )
    .await;
    assert!(
        est["avgPx"].is_string() && est["slippageBps"].is_string(),
        "{est}"
    );
    let mid: f64 = est["mid"].as_str().unwrap().parse().unwrap();
    assert!(
        est["avgPx"].as_str().unwrap().parse::<f64>().unwrap() > mid,
        "{est}"
    );

    // Preview sends nothing, and agrees with what the real order then does.
    let pv = ok(
        &s,
        "preview_order",
        json!({"coin": "BTC", "side": "buy", "size_usd": 200}),
    )
    .await;
    assert_eq!(pv["sent"], false);
    assert!(pv["kind"].as_str().unwrap().starts_with("taker"), "{pv}");
    assert!(pv["estFee"].is_string(), "{pv}");
    assert!(
        ok(&s, "get_user_fills", json!({})).await["fills"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let size = pv["order"]["s"].as_str().unwrap().to_string();
    let placed = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size_usd": 200}),
    )
    .await;
    assert_eq!(
        statuses(&placed)[0]["filled"]["totalSz"],
        size.as_str(),
        "{placed}"
    );
    let maker = ok(
        &s,
        "preview_order",
        json!({"coin": "BTC", "side": "sell", "size": "0.001", "price": format!("{}", (mid * 1.2).round())}),
    )
    .await;
    assert!(
        maker["kind"].as_str().unwrap().starts_with("maker"),
        "{maker}"
    );

    // A bracket leg on the wrong side is refused with a reason.
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": format!("{}", (mid * 0.97).round()),
               "stop_loss": format!("{}", (mid * 0.99).round())}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("must be below"), "{v}");

    // A standalone stop on the position, cancelled by cloid.
    let stop = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "sell", "size": size, "trigger_px": format!("{}", (mid * 0.9).round()),
               "reduce_only": true, "cloid": "0x000000000000000000000000000000aa"}),
    )
    .await;
    let stop_oid = statuses(&stop)[0]["resting"]["oid"]
        .as_u64()
        .expect("stop rests");
    let st = ok(&s, "get_order_status", json!({"oid": stop_oid})).await;
    assert_eq!(st["order"]["type"], "Stop Market", "{st}");
    ok(
        &s,
        "cancel_order",
        json!({"coin": "BTC", "cloid": "0x000000000000000000000000000000aa"}),
    )
    .await;

    // wait_for sees a cancel, and times out on a price that is not reached.
    let rest = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": format!("{}", (mid * 0.95).round())}),
    )
    .await;
    let oid = statuses(&rest)[0]["resting"]["oid"].as_u64().unwrap();
    ok(&s, "cancel_order", json!({"coin": "BTC", "oid": oid})).await;
    let w = ok(&s, "wait_for", json!({"oid": oid, "timeout_secs": 5})).await;
    assert_eq!(w["status"], "canceled", "{w}");
    let w = ok(
        &s,
        "wait_for",
        json!({"coin": "BTC", "price": format!("{}", (mid * 2.0).round()), "timeout_secs": 1}),
    )
    .await;
    assert_eq!(w["event"], "timeout", "{w}");

    let markets = ok(
        &s,
        "list_markets",
        json!({"limit": 3, "sort_by": "open_interest"}),
    )
    .await;
    assert!(
        !markets["markets"].as_array().unwrap().is_empty(),
        "{markets}"
    );
    let trades = ok(&s, "get_recent_trades", json!({"coin": "BTC", "limit": 5})).await;
    assert_eq!(trades["trades"]["columns"][0], "time", "{trades}");
    let times: Vec<u64> = trades["trades"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t[0].as_u64().unwrap())
        .collect();
    assert!(
        !times.is_empty() && times.windows(2).all(|w| w[0] >= w[1]),
        "newest first: {trades}"
    );

    let perf = ok(&s, "get_performance", json!({})).await;
    assert_eq!(perf["fills"], 1, "{perf}");
    assert!(
        perf["fees"].as_str().unwrap().parse::<f64>().unwrap() > 0.0,
        "{perf}"
    );

    let (v, err) = call(&s, "close_all", json!({})).await;
    assert!(err && v.as_str().unwrap().contains("confirm"), "{v}");
    let all = ok(&s, "close_all", json!({"confirm": true})).await;
    assert_eq!(all["closed"].as_array().unwrap().len(), 1, "{all}");
    let account = ok(&s, "get_account", json!({})).await;
    assert!(
        account["positions"].as_array().unwrap().is_empty(),
        "{account}"
    );
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_operator_limit_and_the_kill_switch() {
    let server = server().await;
    let s = Session::new(McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x48; 32],
        admin_token: None,
        limits: sb_mcp::RiskLimits {
            max_position_notional: Some("400".parse().unwrap()),
            max_leverage: Some(3),
            max_open_orders: Some(2),
            price_band_bps: Some(100),
            ..Default::default()
        },
    })
    .unwrap();
    let mid: f64 = ok(&s, "get_market", json!({"coin": "BTC"})).await["midPx"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let px = |f: f64| format!("{}", (mid * f).round());
    let blocked = |v: &Value, what: &str| {
        assert!(
            v.as_str().is_some_and(|t| t.contains(what)),
            "expected {what}: {v}"
        );
    };

    let (v, _) = call(&s, "set_leverage", json!({"coin": "BTC", "leverage": 5})).await;
    blocked(&v, "max_leverage");
    ok(&s, "set_leverage", json!({"coin": "BTC", "leverage": 3})).await;
    // A limit far through the mid, not a passive one far away.
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px(1.05)}),
    )
    .await;
    blocked(&v, "price_band_bps");
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.9)}),
    )
    .await;
    // Position cap; a tight slippage keeps market orders inside the price band.
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size_usd": 600, "slippage": 0.005}),
    )
    .await;
    blocked(&v, "max_position_notional");
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size_usd": 200, "slippage": 0.005}),
    )
    .await;
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.9),
                                               "take_profit": px(1.1)}),
    )
    .await;
    blocked(&v, "max_open_orders");

    // Halt: new risk refused, reducing still allowed, and the halt sticks.
    let halt = ok(&s, "halt_trading", json!({})).await;
    assert_eq!(halt["cancelled"], 1, "{halt}");
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.9)}),
    )
    .await;
    blocked(&v, "halted");
    ok(
        &s,
        "close_position",
        json!({"coin": "BTC", "slippage": 0.005}),
    )
    .await;
    let limits = ok(&s, "get_risk_limits", json!({})).await;
    assert_eq!(limits["limits"]["halted"], true);
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trailing_stop_protects_the_whole_position() {
    let server = server().await;
    let s = session(&server, 0x47);
    let (v, err) = call(
        &s,
        "place_trailing_stop",
        json!({"coin": "BTC", "percent": 1}),
    )
    .await;
    assert!(err, "no position yet: {v}");
    let (v, err) = call(
        &s,
        "place_trailing_stop",
        json!({"coin": "BTC", "percent": 1, "distance": 100}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("exactly one"), "{v}");

    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    let placed = ok(
        &s,
        "place_trailing_stop",
        json!({"coin": "BTC", "percent": "1.5"}),
    )
    .await;
    assert_eq!(placed["side"], "sell", "{placed}");
    assert_eq!(placed["size"], "0.002");
    assert_eq!(placed["reduce_only"], true);
    assert_eq!(placed["retracement"], json!({"pct": "1.5%"}));
    let oid = placed["oid"].as_u64().expect("oid");
    let open = ok(&s, "get_open_orders", json!({})).await;
    let order = open["orders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["oid"].as_u64() == Some(oid))
        .unwrap_or_else(|| panic!("listed: {open}"));
    assert_eq!(order["type"], "Stop Market", "{order}");
    ok(&s, "cancel_order", json!({"coin": "BTC", "oid": oid})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_twap_starts_and_cancels() {
    let server = server().await;
    let s = session(&server, 0x48);
    let (v, err) = call(
        &s,
        "place_twap",
        json!({"coin": "BTC", "side": "buy", "size_usd": 500, "minutes": 1}),
    )
    .await;
    assert!(
        err && v
            .as_str()
            .unwrap()
            .contains("Invalid TWAP duration: 1 min(s)"),
        "{v}"
    );
    let placed = ok(
        &s,
        "place_twap",
        json!({"coin": "BTC", "side": "buy", "size_usd": 500, "minutes": 30}),
    )
    .await;
    let id = placed["twap_id"].as_u64().expect("twap id");
    assert_eq!(placed["minutes"], 30);
    ok(&s, "cancel_twap", json!({"coin": "BTC", "twap_id": id})).await;
    let (v, err) = call(&s, "cancel_twap", json!({"coin": "BTC", "twap_id": id})).await;
    assert!(
        err && v.as_str().unwrap().contains("already canceled"),
        "{v}"
    );
}

/// A replay server whose info captures also hold a real `outcomeMeta` (trimmed) and the mids of
/// its sides, both captured from mainnet on 2026-12-16.
async fn outcome_server() -> Server {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("sb-mcp-info")
        .join(format!("{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(repo().join("fixtures/info")).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, dir.join(path.file_name().unwrap())).unwrap();
    }
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::fs::copy(
        here.join("outcomeMeta.json"),
        dir.join("outcomeMeta.response.json"),
    )
    .unwrap();
    std::fs::write(
        dir.join("outcomeMeta.request.json"),
        r#"{"type": "outcomeMeta"}"#,
    )
    .unwrap();
    let mut mids: Value =
        serde_json::from_slice(&std::fs::read(dir.join("allMids.response.json")).unwrap()).unwrap();
    let extra: Value =
        serde_json::from_slice(&std::fs::read(here.join("outcomeMids.json")).unwrap()).unwrap();
    for (k, v) in extra.as_object().unwrap() {
        mids[k] = v.clone();
    }
    std::fs::write(
        dir.join("allMids.response.json"),
        serde_json::to_vec(&mids).unwrap(),
    )
    .unwrap();
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        replay: Some(ReplayConfig {
            recording: repo().join("fixtures/ws/BTC.all.jsonl"),
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(dir),
        }),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outcomes_are_listed_as_questions_and_checked_before_sending() {
    let server = outcome_server().await;
    let s = session(&server, 0x49);

    let btc = ok(
        &s,
        "list_outcomes",
        json!({"underlying": "BTC", "limit": 50}),
    )
    .await;
    let rows = btc["outcomes"].as_array().unwrap();
    let daily = rows
        .iter()
        .find(|r| r["outcome"] == 74061)
        .unwrap_or_else(|| panic!("{btc}"));
    assert_eq!(
        daily["question"],
        "Will BTC be at or above 44736 at 2026-12-17 06:00 UTC?"
    );
    assert_eq!(daily["impliedProbability"], "6.8%", "{daily}");
    assert_eq!(daily["sides"][0]["coin"], "#740610");
    assert_eq!(daily["sides"][1]["mid"], "0.93175");
    assert!(
        rows.iter()
            .all(|r| r["underlying"].as_str().is_some_and(|u| u.contains("BTC")))
    );
    let nba = ok(&s, "list_outcomes", json!({"query": "pelicans"})).await;
    assert_eq!(nba["matched"], 1, "{nba}");
    assert_eq!(nba["outcomes"][0]["sides"][0]["name"], "NOP");
    let some = ok(&s, "list_outcomes", json!({"limit": 3})).await;
    assert_eq!(some["shown"], 3, "{some}");

    // Outcome sides are checked before anything is sent.
    let refused = |v: &Value, what: &str| {
        assert!(
            v.as_str().is_some_and(|t| t.contains(what)),
            "expected {what}: {v}"
        );
    };
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "#740610", "side": "buy", "size": "10.5", "price": "0.05"}),
    )
    .await;
    assert!(err);
    refused(&v, "whole");
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "#740610", "side": "buy", "size": "10", "price": "1.2"}),
    )
    .await;
    refused(&v, "below 1");
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "#740610", "side": "buy", "size": "10", "price": "0.068255"}),
    )
    .await;
    refused(&v, "nearest is 0.06826");
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "#740610", "side": "sell", "size": "10", "price": "0.07", "reduce_only": true}),
    )
    .await;
    refused(&v, "without reduce_only");
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "#740610", "side": "buy", "size": "200", "price": "0.06", "stop_loss": "0.03"}),
    )
    .await;
    refused(&v, "stop_loss is not available");
    let (v, _) = call(
        &s,
        "set_leverage",
        json!({"coin": "#740610", "leverage": 2}),
    )
    .await;
    refused(&v, "no leverage");
    let (v, err) = call(&s, "close_position", json!({"coin": "#740610"})).await;
    assert!(err);
    refused(&v, "no #740610 shares held");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn challenge_status_reads_the_operator_rules_and_transfers_reach_spot() {
    let server = server().await;
    let s = session(&server, 0x4a);
    let none = ok(&s, "challenge_status", json!({})).await;
    assert!(none["rules"].is_null(), "{none}");
    assert_eq!(none["note"], "no challenge is set on this account");

    // Only the operator sets rules, over the admin API; arguments to the tool change nothing.
    let url = format!(
        "http://{}/shadowbook/accounts/{}/rules",
        server.local_addr(),
        s.address()
    );
    let http = reqwest::Client::new();
    let r = http
        .post(&url)
        .json(&json!({"maxDailyLoss": "500", "maxDrawdown": "1000"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let set = ok(
        &s,
        "challenge_status",
        json!({"maxDailyLoss": "999999", "rules": {}}),
    )
    .await;
    assert_eq!(set["rules"]["maxDailyLoss"], "500.0", "{set}");
    assert_eq!(set["rules"]["maxDrawdown"], "1000.0", "{set}");
    assert_eq!(set["status"]["locked"], false, "{set}");
    assert!(set["status"]["equity"].is_string(), "{set}");
    let tools = sb_mcp::tool_list();
    let status = tools
        .iter()
        .find(|t| t["name"] == "challenge_status")
        .unwrap();
    // Its only argument is the one every tool has.
    assert_eq!(
        status["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["verbose"]
    );
    assert_eq!(status["annotations"]["readOnlyHint"], true);
    assert!(
        !tools
            .iter()
            .any(|t| t["name"].as_str().unwrap().contains("rule")),
        "no tool sets rules"
    );

    let moved = ok(&s, "transfer_usdc", json!({"amount": "100", "to": "spot"})).await;
    assert_eq!(moved["to"], "spot", "{moved}");
    let account = ok(&s, "get_account", json!({})).await;
    let usdc = account["spotBalances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["coin"] == "USDC")
        .unwrap_or_else(|| panic!("{account}"));
    assert_eq!(
        usdc["total"].as_str().unwrap().parse::<f64>().unwrap(),
        100.0,
        "{account}"
    );
    let (v, err) = call(&s, "transfer_usdc", json!({"amount": "5", "to": "moon"})).await;
    assert!(
        err && v
            .as_str()
            .unwrap()
            .contains("not spot, perp or a builder dex"),
        "{v}"
    );
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaderboard_ranks_accounts_and_marks_this_one() {
    let server = server().await;
    let a = session(&server, 0x4b);
    let b = session(&server, 0x4c);
    // Both accounts exist; the operator funds b, which is not profit.
    ok(&a, "get_account", json!({})).await;
    ok(&b, "get_account", json!({})).await;
    let url = format!(
        "http://{}/shadowbook/accounts/{}/fund",
        server.local_addr(),
        b.address()
    );
    let r = reqwest::Client::new()
        .post(&url)
        .json(&json!({"amount": "1000"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());

    let board = ok(
        &a,
        "leaderboard",
        json!({"sort": "accountValue", "limit": 1}),
    )
    .await;
    assert_eq!(board["accounts"], 2, "{board}");
    assert_eq!(board["top"].as_array().unwrap().len(), 1);
    assert_eq!(board["top"][0]["rank"], 1);
    // Only this account's row is marked, and it is not in the top 1.
    assert!(board["top"][0].get("you").is_none(), "{board}");
    assert_eq!(board["you"]["rank"], 2, "{board}");
    assert_eq!(board["you"]["you"], true);
    assert_eq!(board["you"]["pnl"], "0.0");
    let mine = ok(&b, "leaderboard", json!({"window": "day"})).await;
    // In the top already, so not repeated under "you".
    assert!(mine.get("you").is_none(), "{mine}");
    let me = mine["top"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["you"] == true)
        .expect("marked");
    assert_eq!(me["pnl"], "0", "{mine}");
    assert_eq!(mine["window"], "day");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_journal_puts_each_note_next_to_the_trade_it_explains() {
    let server = server().await;
    let s = session(&server, 0x4d);
    // An empty note is refused: it would link to the next order and explain nothing.
    let (v, err) = call(&s, "session_annotate", json!({"text": " "})).await;
    assert!(err && v.as_str().unwrap().contains("is empty"), "{v}");
    // A note before the order links to the next order placed.
    let note = ok(
        &s,
        "session_annotate",
        json!({"text": "breakout above the range", "tags": ["breakout"]}),
    )
    .await;
    assert_eq!(note["linksTo"], "the next order you place", "{note}");
    let filled = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    assert!(
        filled["journal"].as_str().unwrap().contains("linked 1"),
        "{filled}"
    );
    let oid = statuses(&filled)[0]["filled"]["oid"].as_u64().unwrap();
    ok(
        &s,
        "session_annotate",
        json!({"text": "no second entry: spread too wide", "link": false}),
    )
    .await;
    // A resting order explained after the fact, by oid, then canceled.
    let mid: f64 = ok(&s, "get_market", json!({"coin": "BTC"})).await["midPx"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let rest = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": format!("{}", (mid * 0.9).round())}),
    )
    .await;
    let rest_oid = statuses(&rest)[0]["resting"]["oid"].as_u64().unwrap();
    ok(
        &s,
        "session_annotate",
        json!({"text": "bid for a flush", "oid": rest_oid}),
    )
    .await;
    ok(&s, "cancel_order", json!({"coin": "BTC", "oid": rest_oid})).await;
    ok(&s, "close_position", json!({"coin": "BTC"})).await;

    let j = ok(&s, "get_journal", json!({})).await;
    assert_eq!(j["summary"]["trades"], 2, "{j}");
    assert_eq!(j["summary"]["withNotes"], 1, "{j}");
    let entry = j["trades"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["oid"] == oid)
        .unwrap_or_else(|| panic!("{j}"));
    assert_eq!(entry["notes"][0]["text"], "breakout above the range", "{j}");
    assert_eq!(entry["notes"][0]["tags"][0], "breakout");
    assert_eq!(entry["size"], "0.002");
    assert_eq!(entry["liquidity"], "taker");
    // The close came first in the list (newest first) and has no note.
    assert_eq!(j["trades"][0]["dir"], "Close Long", "{j}");
    assert!(j["trades"][0].get("notes").is_none(), "{j}");
    let other: Vec<&str> = j["otherNotes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        other,
        ["no second entry: spread too wide", "bid for a flush"],
        "{j}"
    );

    // Fills come with totals; order history has the fills and the cancel.
    let fills = ok(
        &s,
        "get_user_fills",
        json!({"coin": "BTC", "hours": 1, "limit": 1}),
    )
    .await;
    assert_eq!(fills["matched"], 2, "{fills}");
    assert_eq!(fills["fills"].as_array().unwrap().len(), 1);
    let fees: f64 = fills["totals"]["fees"].as_str().unwrap().parse().unwrap();
    let pnl: f64 = fills["totals"]["closedPnl"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let net: f64 = fills["totals"]["net"].as_str().unwrap().parse().unwrap();
    assert!(fees > 0.0 && (pnl - fees - net).abs() < 1e-9, "{fills}");
    let none = ok(&s, "get_user_fills", json!({"coin": "ETH"})).await;
    assert_eq!(none["matched"], 0);
    let hist = ok(&s, "get_order_history", json!({})).await;
    assert_eq!(hist["matched"], 3, "{hist}");
    let canceled = ok(&s, "get_order_history", json!({"status": "canceled"})).await;
    assert_eq!(canceled["orders"][0]["oid"], rest_oid, "{canceled}");
    assert_eq!(canceled["orders"][0]["side"], "buy");
    let funding = ok(&s, "get_my_funding", json!({})).await;
    assert!(
        funding["byCoin"].is_array() && funding["totalUsdc"].is_string(),
        "{funding}"
    );

    // The performance report carries the win/loss numbers and the curve.
    let perf = ok(&s, "get_performance", json!({})).await;
    assert!(perf["largestLoss"].is_string(), "{perf}");
    assert!(perf["curve"]["maxDrawdown"].is_number(), "{perf}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indicators_book_summary_and_equity_curve() {
    let server = server().await;
    let s = session(&server, 0x4e);
    let ind = ok(
        &s,
        "get_indicators",
        json!({"coin": "BTC", "interval": "1m"}),
    )
    .await;
    assert!(ind["closedCandles"].as_u64().unwrap() >= 2, "{ind}");
    assert!(ind["lastClose"].is_number(), "{ind}");
    assert!(ind["read"].is_array(), "{ind}");
    let (v, err) = call(
        &s,
        "get_indicators",
        json!({"coin": "BTC", "interval": "7m"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("interval"), "{v}");

    let book = ok(
        &s,
        "get_book_summary",
        json!({"coin": "BTC", "bands_bps": [5, 1000]}),
    )
    .await;
    let bid: f64 = book["bestBid"].as_str().unwrap().parse().unwrap();
    let ask: f64 = book["bestAsk"].as_str().unwrap().parse().unwrap();
    let micro: f64 = book["microprice"].as_str().unwrap().parse().unwrap();
    assert!(bid < ask && bid <= micro && micro <= ask, "{book}");
    let bands = book["bands"].as_array().unwrap();
    assert_eq!(bands.len(), 2);
    let usd = |b: &Value, k: &str| b[k].as_str().unwrap().parse::<f64>().unwrap();
    assert!(
        usd(&bands[1], "bidUsd") >= usd(&bands[0], "bidUsd"),
        "{book}"
    );
    let imb: f64 = bands[0]["imbalance"].as_str().unwrap().parse().unwrap();
    assert!((-1.0..=1.0).contains(&imb), "{book}");
    // 20 visible levels do not reach 10% from the mid.
    assert_eq!(bands[1]["visibleBookShorter"], true, "{book}");
    let (v, err) = call(
        &s,
        "get_book_summary",
        json!({"coin": "BTC", "bands_bps": [0]}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("bands_bps"), "{v}");

    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    let curve = ok(&s, "get_portfolio_history", json!({"window": "allTime"})).await;
    assert!(curve["samples"].as_u64().unwrap() >= 1, "{curve}");
    assert_eq!(curve["columns"], json!(["t", "accountValue", "pnl"]));
    assert!(curve["stats"]["maxDrawdown"].is_number(), "{curve}");
    let (v, err) = call(&s, "get_portfolio_history", json!({"window": "year"})).await;
    assert!(err && v.as_str().unwrap().contains("window"), "{v}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sub_account_is_created_funded_and_traded_on_its_own() {
    let server = server().await;
    let s = session(&server, 0x4f);
    let (v, err) = call(&s, "use_account", json!({"account": "scalper"})).await;
    assert!(
        err && v.as_str().unwrap().contains("create_sub_account"),
        "{v}"
    );
    let made = ok(&s, "create_sub_account", json!({"name": "scalper"})).await;
    let sub = made["address"].as_str().unwrap().to_lowercase();
    let moved = ok(
        &s,
        "sub_account_transfer",
        json!({"sub_account": "Scalper", "amount": "1000", "to": "sub"}),
    )
    .await;
    assert_eq!(moved["to"], "scalper", "{moved}");
    let listed = ok(&s, "list_sub_accounts", json!({})).await;
    assert_eq!(
        listed["subAccounts"][0]["address"],
        sub.as_str(),
        "{listed}"
    );
    assert_eq!(
        listed["subAccounts"][0]["accountValue"], "1000.0",
        "{listed}"
    );
    assert_eq!(listed["activeAccount"], "master");

    let used = ok(&s, "use_account", json!({"account": "scalper"})).await;
    assert_eq!(used["address"], sub.as_str());
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    let acct = ok(&s, "get_account", json!({})).await;
    assert_eq!(acct["address"], sub.as_str(), "{acct}");
    assert_eq!(acct["positions"][0]["szi"], "0.002", "{acct}");
    let fills = ok(&s, "get_user_fills", json!({})).await;
    assert_eq!(fills["matched"], 1, "{fills}");
    // The sub-account's perp USDC can go to its spot balance too.
    ok(&s, "transfer_usdc", json!({"amount": "10", "to": "spot"})).await;
    let listed = ok(&s, "list_sub_accounts", json!({})).await;
    assert_eq!(listed["subAccounts"][0]["active"], true, "{listed}");
    assert_eq!(
        listed["subAccounts"][0]["spotUsdc"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap(),
        10.0,
        "{listed}"
    );

    ok(&s, "use_account", json!({"account": "master"})).await;
    let master = ok(&s, "get_account", json!({})).await;
    assert_eq!(master["address"], s.address());
    assert!(
        master["positions"].as_array().unwrap().is_empty(),
        "{master}"
    );
    let (v, err) = call(
        &s,
        "sub_account_transfer",
        json!({"sub_account": "nope", "amount": "1", "to": "sub"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("scalper"), "{v}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_and_prompts_and_guardrails_that_say_what_fits() {
    let server = server().await;
    let s = Session::new(McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x50; 32],
        admin_token: None,
        limits: sb_mcp::RiskLimits {
            max_order_notional: Some("100".parse().unwrap()),
            max_position_notional: Some("150".parse().unwrap()),
            ..Default::default()
        },
    })
    .unwrap();
    let rpc = |id: u64, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let init = s
        .handle(&rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        ))
        .await
        .unwrap();
    assert!(
        init["result"]["capabilities"]["resources"].is_object(),
        "{init}"
    );
    assert!(init["result"]["capabilities"]["prompts"].is_object());
    let list = s
        .handle(&rpc(2, "resources/list", json!({})))
        .await
        .unwrap();
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        [
            "shadowbook://rules",
            "shadowbook://account",
            "shadowbook://journal",
            "shadowbook://orders",
            "shadowbook://fills"
        ]
    );
    let rules = s
        .handle(&rpc(
            3,
            "resources/read",
            json!({"uri": "shadowbook://rules"}),
        ))
        .await
        .unwrap();
    let text = rules["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("max order notional (USDC): 100"), "{text}");
    // No --coins limit must not read as "no coin is allowed".
    assert!(text.contains("allowed coins: any"), "{text}");
    let account = s
        .handle(&rpc(
            4,
            "resources/read",
            json!({"uri": "shadowbook://account"}),
        ))
        .await
        .unwrap();
    let account: Value =
        serde_json::from_str(account["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(account["address"], s.address());
    let missing = s
        .handle(&rpc(
            5,
            "resources/read",
            json!({"uri": "shadowbook://nope"}),
        ))
        .await
        .unwrap();
    assert_eq!(missing["error"]["code"], -32002);
    let prompts = s.handle(&rpc(6, "prompts/list", json!({}))).await.unwrap();
    assert_eq!(prompts["result"]["prompts"].as_array().unwrap().len(), 2);
    let plan = s
        .handle(&rpc(
            7,
            "prompts/get",
            json!({"name": "trade_plan", "arguments": {"coin": "ETH"}}),
        ))
        .await
        .unwrap();
    let text = plan["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("paper trade in ETH"), "{plan}");
    let bad = s
        .handle(&rpc(8, "prompts/get", json!({"name": "trade_plan"})))
        .await
        .unwrap();
    assert_eq!(bad["error"]["code"], -32602);

    // A refused order says the largest size that would pass, and that size passes.
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.01", "slippage": 0.005}),
    )
    .await;
    let msg = v.as_str().unwrap();
    assert!(err && msg.contains("largest allowed size is"), "{v}");
    let fits = msg
        .split("largest allowed size is ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_string();
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": fits, "slippage": 0.005}),
    )
    .await;
    let (v, _) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": fits, "slippage": 0.005}),
    )
    .await;
    assert!(
        v.as_str().unwrap().contains("max_position_notional")
            && v.as_str().unwrap().contains("this order may be at most"),
        "{v}"
    );
    server.shutdown().await.expect("server stops");
}

/// A replay of `recording` with the repository's `/info` captures (spot and builder-dex metas),
/// once `coin`'s book is in.
async fn server_on(recording: PathBuf, coin: &str) -> Server {
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        replay: Some(ReplayConfig {
            recording,
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(repo().join("fixtures/info")),
        }),
        ..ServerConfig::default()
    };
    let server = Server::start(cfg).await.expect("server starts");
    for _ in 0..3000 {
        if server.state().rt.feed_ended() && server.state().market.cache().book(coin).is_some() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the replay did not finish");
}

/// The HYPE/USDC spot book (`@107`): best bid 71.8, best ask 71.844.
fn spot_recording() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-mcp-spot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("HYPE.jsonl");
    let levels = json!([
        [{"px": "71.8", "sz": "100.0", "n": 3}, {"px": "71.79", "sz": "50.0", "n": 1}],
        [{"px": "71.844", "sz": "100.0", "n": 2}, {"px": "71.85", "sz": "100.0", "n": 4}]
    ]);
    let lines = [
        json!({"recv_ms": 1795215807884.0, "msg": {"channel": "subscriptionResponse", "data": {
            "method": "subscribe", "subscription": {"type": "l2", "c": "@107"}}}}),
        json!({"recv_ms": 1795215807885.0, "msg": {"channel": "l2", "data": {"s": {
            "coin": "@107", "time": 1795215807265_u64, "levels": levels}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, text).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_is_one_action_with_an_answer_per_order() {
    let server = server().await;
    let s = session(&server, 0x51);
    let mid: f64 = ok(&s, "get_market", json!({"coin": "BTC"})).await["midPx"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let px = |f: f64| format!("{}", (mid * f).round());
    // Two resting bids and a post-only bid through the ask, which the exchange rejects.
    let batch = ok(
        &s,
        "place_orders",
        json!({"orders": [
            {"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.97)},
            {"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.96)},
            {"coin": "BTC", "side": "buy", "size": "0.001", "price": px(1.03), "tif": "Alo"},
        ]}),
    )
    .await;
    assert_eq!(batch["sent"], 3, "{batch}");
    assert_eq!(batch["rejected"], 1, "{batch}");
    let results: Vec<&str> = batch["orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["result"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["resting", "resting", "rejected"], "{batch}");
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert_eq!(open["orders"].as_array().unwrap().len(), 2, "{open}");

    // A bracket is refused, and so is a batch with one bad order: nothing is sent.
    let (v, err) = call(
        &s,
        "place_orders",
        json!({"orders": [{"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.95), "stop_loss": px(0.9)}]}),
    )
    .await;
    assert!(
        err && v.as_str().unwrap().contains("use place_order"),
        "{v}"
    );
    let (v, err) = call(
        &s,
        "place_orders",
        json!({"orders": [
            {"coin": "BTC", "side": "buy", "size": "0.001", "price": px(0.95)},
            {"coin": "BTC", "side": "up", "size": "0.001", "price": px(0.95)},
        ]}),
    )
    .await;
    assert!(err && v.as_str().unwrap().starts_with("order 1:"), "{v}");
    let open = ok(&s, "get_open_orders", json!({})).await;
    assert_eq!(open["orders"].as_array().unwrap().len(), 2, "{open}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_counts_every_order_against_the_open_order_cap() {
    let server = server().await;
    let s = Session::new(McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x52; 32],
        admin_token: None,
        limits: sb_mcp::RiskLimits {
            max_open_orders: Some(2),
            ..Default::default()
        },
    })
    .unwrap();
    let mid: f64 = ok(&s, "get_market", json!({"coin": "BTC"})).await["midPx"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let order = |f: f64| json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": format!("{}", (mid * f).round())});
    let (v, err) = call(
        &s,
        "place_orders",
        json!({"orders": [order(0.97), order(0.96), order(0.95)]}),
    )
    .await;
    assert!(
        err && v.as_str().unwrap().contains("max_open_orders"),
        "{v}"
    );
    ok(
        &s,
        "place_orders",
        json!({"orders": [order(0.97), order(0.96)]}),
    )
    .await;
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vault_is_created_joined_traded_and_measured() {
    let server = server().await;
    let leader = session(&server, 0x53);
    let follower = session(&server, 0x54);
    let made = ok(
        &leader,
        "create_vault",
        json!({"name": "Momentum", "description": "BTC momentum on paper", "initial_usd": 500}),
    )
    .await;
    let vault = made["vault"].as_str().unwrap().to_lowercase();
    let listed = ok(&leader, "list_vaults", json!({})).await;
    assert_eq!(listed["leading"][0]["name"], "Momentum", "{listed}");

    ok(&follower, "get_account", json!({})).await;
    let dep = ok(
        &follower,
        "vault_transfer",
        json!({"vault": vault, "direction": "deposit", "amount": "300"}),
    )
    .await;
    assert_eq!(dep["usd"], "300", "{dep}");
    // Deposits are locked for a day: the exchange's own reason comes back.
    let (v, err) = call(
        &follower,
        "vault_transfer",
        json!({"vault": vault, "direction": "withdraw", "amount": "100"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().starts_with("rejected:"), "{v}");

    let info = ok(&leader, "get_vault", json!({"vault": "momentum"})).await;
    assert_eq!(info["youLead"], true, "{info}");
    assert_eq!(info["accountValue"], "800.0", "{info}");
    assert_eq!(info["followers"].as_array().unwrap().len(), 2, "{info}");
    assert!(info["performance"].is_object(), "{info}");
    let theirs = ok(&follower, "get_vault", json!({"vault": vault})).await;
    assert_eq!(theirs["youLead"], false);
    assert_eq!(theirs["yourStake"]["vaultEquity"], "300.0", "{theirs}");

    // The leader trades the vault through use_account.
    let used = ok(&leader, "use_account", json!({"account": "Momentum"})).await;
    assert_eq!(used["address"], vault.as_str());
    ok(
        &leader,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    let acct = ok(&leader, "get_account", json!({})).await;
    assert_eq!(acct["address"], vault.as_str());
    assert_eq!(acct["positions"][0]["szi"], "0.002", "{acct}");
    ok(&leader, "use_account", json!({"account": "master"})).await;
    let mine = ok(&leader, "get_account", json!({})).await;
    assert!(mine["positions"].as_array().unwrap().is_empty(), "{mine}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spot_pairs_are_listed_bought_and_sold() {
    let server = server_on(spot_recording(), "@107").await;
    let s = session(&server, 0x55);
    let spot = ok(&s, "list_markets", json!({"market": "spot", "limit": 500})).await;
    let hype = spot["markets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["coin"] == "@107")
        .unwrap_or_else(|| panic!("{spot}"));
    assert_eq!(hype["pair"], "HYPE/USDC");
    let (v, err) = call(&s, "get_market", json!({"coin": "HYPE/USDC"})).await;
    assert!(err && v.as_str().unwrap().contains("trades as @107"), "{v}");
    let m = ok(&s, "get_market", json!({"coin": "@107"})).await;
    assert_eq!(m["base"], "HYPE", "{m}");
    assert_eq!(m["szDecimals"], 2);
    assert_eq!(m["midPx"], "71.822", "{m}");

    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "@107", "side": "buy", "size": "1", "stop_loss": "60"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("spot pair"), "{v}");
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "@107", "side": "buy", "size": "1"}),
    )
    .await;
    assert!(err && v.as_str().unwrap().contains("transfer_usdc"), "{v}");
    ok(&s, "transfer_usdc", json!({"amount": "500", "to": "spot"})).await;
    let bought = ok(
        &s,
        "place_order",
        json!({"coin": "@107", "side": "buy", "size": "2.5"}),
    )
    .await;
    assert_eq!(statuses(&bought)[0]["filled"]["totalSz"], "2.5", "{bought}");
    let acct = ok(&s, "get_account", json!({})).await;
    let held = acct["spotBalances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["coin"] == "HYPE")
        .unwrap_or_else(|| panic!("{acct}"));
    // The buy's fee is paid in HYPE: 2.5 x 0.07% = 0.00175.
    assert_eq!(held["total"], "2.49825", "{acct}");
    // Closing sells what fits the 2-decimal size step; the dust is left.
    let closed = ok(&s, "close_position", json!({"coin": "@107"})).await;
    assert_eq!(closed["closed"], "2.49", "{closed}");
    let (v, err) = call(&s, "close_position", json!({"coin": "@107"})).await;
    assert!(err && v.as_str().unwrap().contains("rounds to 0"), "{v}");
    let (v, err) = call(&s, "set_leverage", json!({"coin": "@107", "leverage": 2})).await;
    assert!(err && v.as_str().unwrap().contains("spot pair"), "{v}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builder_dex_perp_is_funded_and_traded_on_its_own_dex() {
    let server = server_on(
        repo().join("fixtures/ws/xyz_XYZ100.all.jsonl"),
        "xyz:XYZ100",
    )
    .await;
    let s = session(&server, 0x56);
    let dexes = ok(&s, "list_markets", json!({"market": "dexes"})).await;
    assert!(
        dexes["dexes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["dex"] == "xyz"),
        "{dexes}"
    );
    let xyz = ok(&s, "list_markets", json!({"market": "xyz", "limit": 300})).await;
    assert!(
        xyz["markets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["coin"] == "xyz:XYZ100"),
        "{xyz}"
    );
    let m = ok(&s, "get_market", json!({"coin": "xyz:XYZ100"})).await;
    assert_eq!(m["dex"], "xyz", "{m}");
    assert_eq!(m["szDecimals"], 4);

    // Without collateral on the dex the exchange refuses for margin.
    let (v, err) = call(
        &s,
        "place_order",
        json!({"coin": "xyz:XYZ100", "side": "buy", "size": "0.01"}),
    )
    .await;
    assert!(
        err && v.as_str().unwrap().contains("Insufficient margin"),
        "{v}"
    );
    let moved = ok(&s, "transfer_usdc", json!({"amount": "1000", "to": "xyz"})).await;
    assert_eq!(moved["token"], "USDC", "{moved}");
    let (v, err) = call(&s, "transfer_usdc", json!({"amount": "1", "to": "nodex"})).await;
    assert!(
        err && v
            .as_str()
            .unwrap()
            .contains("not spot, perp or a builder dex"),
        "{v}"
    );
    ok(
        &s,
        "place_order",
        json!({"coin": "xyz:XYZ100", "side": "buy", "size": "0.01"}),
    )
    .await;
    let acct = ok(&s, "get_account", json!({})).await;
    assert!(acct["positions"].as_array().unwrap().is_empty(), "{acct}");
    assert_eq!(acct["marginSummary"]["accountValue"], "9000", "{acct}");
    let dex = &acct["builderDexes"][0];
    assert_eq!(dex["dex"], "xyz", "{acct}");
    assert_eq!(dex["positions"][0]["coin"], "xyz:XYZ100", "{acct}");
    assert_eq!(dex["positions"][0]["szi"], "0.01");
    let closed = ok(&s, "close_position", json!({"coin": "xyz:XYZ100"})).await;
    assert_eq!(closed["closed"], "0.01", "{closed}");
    // Back to the main perp account.
    ok(
        &s,
        "transfer_usdc",
        json!({"amount": "100", "from": "xyz", "to": "perp"}),
    )
    .await;
    let acct = ok(&s, "get_account", json!({})).await;
    assert_eq!(acct["marginSummary"]["accountValue"], "9100", "{acct}");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_server_time_and_order_flow() {
    let server = server().await;
    let s = session(&server, 0x57);
    let rl = ok(&s, "get_rate_limit", json!({})).await;
    assert_eq!(rl["requestsCap"], 10000, "{rl}");
    let before = rl["requestsUsed"].as_u64().unwrap();
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.002"}),
    )
    .await;
    let rl = ok(&s, "get_rate_limit", json!({})).await;
    assert!(rl["requestsUsed"].as_u64().unwrap() > before, "{rl}");
    assert!(
        rl["requestsCap"].as_u64().unwrap() > 10000,
        "volume adds budget: {rl}"
    );

    let t = ok(&s, "get_server_time", json!({})).await;
    assert_eq!(t["mode"], "replay", "{t}");
    assert!(t["exchangeMs"].as_u64().unwrap() > 0, "{t}");

    let flow = ok(
        &s,
        "get_order_flow",
        json!({"coin": "BTC", "window_secs": 3600, "buckets": 4}),
    )
    .await;
    let n = flow["trades"].as_u64().unwrap();
    assert!(n > 0, "{flow}");
    let num = |v: &Value| v.as_str().unwrap().parse::<f64>().unwrap();
    let buy = num(&flow["aggressiveBuy"]["size"]);
    let sell = num(&flow["aggressiveSell"]["size"]);
    assert!((buy - sell - num(&flow["delta"])).abs() < 1e-9, "{flow}");
    assert_eq!(
        flow["aggressiveBuy"]["trades"].as_u64().unwrap()
            + flow["aggressiveSell"]["trades"].as_u64().unwrap(),
        n
    );
    assert_eq!(flow["cvdPath"]["columns"], json!(["start", "delta", "cvd"]));
    let path = flow["cvdPath"]["rows"].as_array().unwrap();
    assert_eq!(path.len(), 4);
    assert!(
        (num(&path[3][2]) - num(&flow["delta"])).abs() < 1e-9,
        "{flow}"
    );
    // The tape is kept: a second call sees at least as many trades.
    let again = ok(
        &s,
        "get_order_flow",
        json!({"coin": "BTC", "window_secs": 3600}),
    )
    .await;
    assert!(again["trades"].as_u64().unwrap() >= n, "{again}");
    let (v, err) = call(&s, "get_order_flow", json!({"coin": "btc"})).await;
    assert!(err && v.as_str().unwrap().contains("case-sensitive"), "{v}");
    server.shutdown().await.expect("server stops");
}

/// Every client on the machine shares the server's per-IP limit. When another bot has spent it,
/// a tool waits for the bucket to refill instead of failing with a bare `HTTP 429: null`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spent_rate_limit_is_waited_out() {
    let server = server().await;
    let s = session(&server, 0x51);
    let http = reqwest::Client::new();
    let url = format!("http://{}/info", server.local_addr());
    // userRole weighs 60: twenty of them spend the whole 1200 budget.
    let mut limited = false;
    for _ in 0..25 {
        let r = http
            .post(&url)
            .json(&json!({"type": "userRole", "user": s.address()}))
            .send()
            .await
            .unwrap();
        limited |= r.status().as_u16() == 429;
    }
    assert!(limited, "the budget was spent");
    let market = ok(&s, "get_market", json!({"coin": "BTC"})).await;
    assert_eq!(market["coin"], "BTC");
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_are_compact_unless_verbose() {
    let server = server().await;
    let s = session(&server, 0x61);
    let market = ok(&s, "get_market", json!({"coin": "BTC"})).await;
    let bid: f64 = market["bids"][0][0].as_str().unwrap().parse().unwrap();
    let px = format!("{}", (bid * 0.97).round());
    ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001", "price": px}),
    )
    .await;

    let compact = ok(&s, "get_open_orders", json!({})).await;
    let o = &compact["orders"][0];
    assert_eq!(o["side"], "buy", "{compact}");
    assert_eq!(
        o["px"].as_str().unwrap().parse::<f64>().unwrap(),
        px.parse::<f64>().unwrap()
    );
    for gone in [
        "triggerPx",
        "isTrigger",
        "children",
        "cloid",
        "reduceOnly",
        "limitPx",
    ] {
        assert!(o.get(gone).is_none(), "{gone}: {compact}");
    }
    let full = ok(&s, "get_open_orders", json!({"verbose": true})).await;
    let f = &full["orders"][0];
    assert_eq!(f["side"], "B", "{full}");
    assert_eq!(f["triggerPx"], "0.0");
    assert_eq!(f["isTrigger"], false);
    assert!(full.to_string().len() > compact.to_string().len() + 100);

    // A fixed explanation moves from every reply into the tool's description.
    let fills = ok(&s, "get_user_fills", json!({})).await;
    assert!(fills.get("note").is_none(), "{fills}");
    let fills = ok(&s, "get_user_fills", json!({"verbose": true})).await;
    assert!(fills["note"].is_string(), "{fills}");
    let tools = sb_mcp::tool_list();
    let desc = tools
        .iter()
        .find(|t| t["name"] == "get_user_fills")
        .unwrap()["description"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(desc.contains("totals cover every matched fill"), "{desc}");
    assert!(
        tools
            .iter()
            .all(|t| t["inputSchema"]["properties"]["verbose"]["type"] == "boolean")
    );
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_market_bracket_is_checked_against_the_mid_not_the_slippage_limit() {
    let server = server().await;
    let s = session(&server, 0x62);
    let market = ok(&s, "get_market", json!({"coin": "BTC"})).await;
    let bid: f64 = market["bids"][0][0].as_str().unwrap().parse().unwrap();
    let px = |f: f64| format!("{}", (bid * f).round());
    // A 4% target is above the fill but below the 5% slippage limit the order is sent with.
    let r = ok(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "buy", "size": "0.001",
               "take_profit": px(1.04), "stop_loss": px(0.98)}),
    )
    .await;
    let statuses = &r["response"]["response"]["data"]["statuses"];
    assert!(statuses[0]["filled"].is_object(), "{r}");
    let (msg, err) = call(
        &s,
        "place_order",
        json!({"coin": "BTC", "side": "sell", "size": "0.001", "take_profit": px(1.01)}),
    )
    .await;
    assert!(err, "{msg}");
    assert!(
        msg.as_str().unwrap().contains("must be below the mid"),
        "{msg}"
    );
    server.shutdown().await.expect("server stops");
}
