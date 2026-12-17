//! An agent trades a HIP-4 outcome side through the MCP tools against the live mainnet feed:
//! list_outcomes, transfer_usdc, a market buy in whole shares, a resting limit and its cancel,
//! then close_position sells the shares. Needs the network, so it is opt-in:
//! `cargo test -p shadowbook-mcp --test outcomes_live -- --ignored --nocapture`.

use sb_mcp::{McpConfig, Session};
use sb_server::{Server, ServerConfig};
use serde_json::{Value, json};

async fn ok(s: &Session, name: &str, args: Value) -> Value {
    match s.call_tool(name, &args).await {
        Ok(v) => v,
        Err(e) => panic!("{name} {args} failed: {e}"),
    }
}

fn num(v: &Value) -> f64 {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("not a number: {v}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live mainnet data; run with --ignored"]
async fn an_agent_trades_an_outcome_side_against_the_live_book() {
    let server = Server::start(ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        replay: None,
        ..ServerConfig::default()
    })
    .await
    .expect("server starts");
    let s = Session::new(McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x5a; 32],
        admin_token: None,
        limits: Default::default(),
    })
    .unwrap();

    let all = ok(&s, "list_outcomes", json!({"limit": 500})).await;
    eprintln!("{} outcomes", all["matched"]);
    // A side with a mid in the middle of the range and a tight two-sided book.
    let mut picked = None;
    for row in all["outcomes"].as_array().unwrap() {
        let Some(mid) = row["sides"][0]["mid"].as_str() else {
            continue;
        };
        let mid: f64 = mid.parse().unwrap();
        if !(0.2..=0.8).contains(&mid) {
            continue;
        }
        let coin = row["sides"][0]["coin"].as_str().unwrap().to_string();
        let m = ok(&s, "get_market", json!({"coin": coin})).await;
        let (Some(bid), Some(ask)) = (m["bids"][0]["px"].as_str(), m["asks"][0]["px"].as_str())
        else {
            continue;
        };
        let (bid, ask): (f64, f64) = (bid.parse().unwrap(), ask.parse().unwrap());
        if ask - bid < 0.05 {
            eprintln!("{}: {coin} bid {bid} ask {ask}", row["question"]);
            picked = Some((coin, bid));
            break;
        }
    }
    let (coin, bid) = picked.expect("a liquid outcome side");

    // Without spot USDC the buy is refused, with a hint.
    let err = s
        .call_tool(
            "place_order",
            &json!({"coin": coin, "side": "buy", "size_usd": 15}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("transfer_usdc"), "{err}");
    ok(&s, "transfer_usdc", json!({"amount": "100", "to": "spot"})).await;

    let bought = ok(
        &s,
        "place_order",
        json!({"coin": coin, "side": "buy", "size_usd": 15, "slippage": 0.1}),
    )
    .await;
    eprintln!("bought: {bought}");
    let filled = &bought["response"]["response"]["data"]["statuses"][0]["filled"];
    let shares = num(&filled["totalSz"]);
    assert!(shares >= 1.0 && shares.fract() == 0.0, "{bought}");
    let account = ok(&s, "get_account", json!({})).await;
    let held = account["spotBalances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["tradeAs"] == coin.as_str())
        .unwrap_or_else(|| panic!("{account}"));
    assert_eq!(num(&held["total"]), shares, "{account}");

    // A resting bid well under the touch, then cancelled.
    let px = format!("{:.5}", (bid * 0.5).max(0.001));
    let px = px.trim_end_matches('0').to_string();
    // At least 10 USDC of value, the minimum order.
    let size = (11.0 / px.parse::<f64>().unwrap()).ceil().to_string();
    let rest = ok(
        &s,
        "place_order",
        json!({"coin": coin, "side": "buy", "size": size, "price": px}),
    )
    .await;
    assert!(
        rest["response"]["response"]["data"]["statuses"][0]["resting"]["oid"].is_u64(),
        "{rest}"
    );
    let cancelled = ok(&s, "cancel_all", json!({"coin": coin})).await;
    assert_eq!(cancelled["cancelled"], 1, "{cancelled}");

    let closed = ok(&s, "close_position", json!({"coin": coin})).await;
    eprintln!("closed: {closed}");
    assert_eq!(num(&closed["closed"]), shares, "{closed}");
    let account = ok(&s, "get_account", json!({})).await;
    assert!(
        !account["spotBalances"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["tradeAs"] == coin.as_str()),
        "{account}"
    );
    server.shutdown().await.expect("server stops");
}
