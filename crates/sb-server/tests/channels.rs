//! Websocket channels added for the TypeScript SDK's subscription set: TWAP state (empty for an
//! account with no TWAPs; streaming is tested in `twap.rs`), every dex's account state, asset
//! contexts and order history.

mod common;

use common::*;
use sb_signing::Source;
use serde_json::json;

#[tokio::test]
async fn twap_and_all_dex_state_channels_answer_like_mainnet() {
    let t = start().await;
    let w = Wallet::new(161, Source::Testnet);
    let mut ws = t.ws().await;
    let subs = [
        json!({"type": "twapStates", "user": w.address}),
        json!({"type": "userTwapHistory", "user": w.address}),
        json!({"type": "userTwapSliceFills", "user": w.address}),
    ];
    for sub in &subs {
        ws.send(json!({"method": "subscribe", "subscription": sub}))
            .await;
    }
    // Acks and snapshots, in whatever order the frames interleave.
    let mut acks = Vec::new();
    let mut got = std::collections::BTreeMap::new();
    while acks.len() < 3 || got.len() < 3 {
        let f = ws.next().await;
        let ch = f["channel"].as_str().unwrap().to_string();
        if ch == "subscriptionResponse" {
            acks.push(f["data"]["subscription"].clone());
        } else {
            got.entry(ch).or_insert(f["data"].clone());
        }
    }
    assert!(acks.contains(&json!({"type": "twapStates", "dex": "", "user": w.address})));
    assert_eq!(
        got["twapStates"],
        json!({"dex": "", "user": w.address, "states": []})
    );
    assert_eq!(
        got["userTwapHistory"],
        json!({"isSnapshot": true, "user": w.address, "history": []})
    );
    assert_eq!(
        got["userTwapSliceFills"],
        json!({"isSnapshot": true, "user": w.address, "twapSliceFills": []})
    );

    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "allDexsClearinghouseState", "user": w.address}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let a = ws.next_on("allDexsClearinghouseState").await;
    let states = a["data"]["clearinghouseStates"].as_array().unwrap();
    assert_eq!(states[0][0], "");
    assert_eq!(
        states[0][1]["marginSummary"]["accountValue"], "10000.0",
        "{a}"
    );
    let names: Vec<&str> = states[1..].iter().map(|s| s[0].as_str().unwrap()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "builder dexes alphabetically");
}

#[tokio::test]
async fn user_historical_orders_streams_status_changes() {
    let t = start().await;
    let w = Wallet::new(162, Source::Testnet);
    let mut ws = t.ws().await;
    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "userHistoricalOrders", "user": w.address}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let snap = ws.next_on("userHistoricalOrders").await;
    assert_eq!(
        snap["data"],
        json!({"isSnapshot": true, "user": w.address, "orderHistory": []})
    );
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    let oid = statuses(&r)[0]["resting"]["oid"].as_u64().unwrap();
    let u = ws.next_on("userHistoricalOrders").await;
    assert!(u["data"].get("isSnapshot").is_none(), "{u}");
    let row = &u["data"]["orderHistory"][0];
    assert_eq!(row["order"]["oid"], oid);
    assert_eq!(row["status"], "open");
    t.exchange(&w.l1(json!({"type": "cancel", "cancels": [{"a": 0, "o": oid}]})))
        .await;
    let u = ws.next_on("userHistoricalOrders").await;
    assert_eq!(u["data"]["orderHistory"][0]["status"], "canceled", "{u}");
}

#[tokio::test]
async fn refused_market_channels_get_an_error_frame() {
    let t = start().await;
    let mut ws = t.ws().await;
    for ty in ["allDexsAssetCtxs", "fastAssetCtxs", "outcomeMetaUpdates"] {
        ws.send(json!({"method": "subscribe", "subscription": {"type": ty}}))
            .await;
        let e = ws.next_on("error").await;
        assert_eq!(
            e["data"],
            format!("Invalid subscription {{\"type\":\"{ty}\"}}"),
            "{e}"
        );
    }
}

#[tokio::test]
async fn fast_asset_ctxs_sends_the_full_map_then_only_changes() {
    let t = start().await;
    let fast = t.server.state().market.fast_asset_ctxs().clone();
    let map = |v: serde_json::Value| -> std::collections::HashMap<String, sb_feed::fast::Fields> {
        serde_json::from_value(v).unwrap()
    };
    fast.inject(
        map(json!({"BTC": {"markPx": "100.0", "midPx": "100.5"}, "@107": {"markPx": "2", "midPx": null}})),
        true,
    );
    let mut ws = t.ws().await;
    ws.send(json!({"method": "subscribe", "subscription": {"type": "fastAssetCtxs"}}))
        .await;
    let ack = ws.next_on("subscriptionResponse").await;
    assert_eq!(
        ack["data"]["subscription"],
        json!({"type": "fastAssetCtxs"})
    );
    let decode = |f: &serde_json::Value| -> serde_json::Value {
        sb_types::compress::decode(f["data"].as_str().expect("data is a string")).unwrap()
    };
    let first = ws.next_on("fastAssetCtxs").await;
    assert_eq!(
        decode(&first),
        json!({"BTC": {"markPx": "100.0", "midPx": "100.5"}, "@107": {"markPx": "2", "midPx": null}})
    );
    fast.inject(map(json!({"BTC": {"midPx": "101.0"}})), false);
    let next = ws.next_on("fastAssetCtxs").await;
    assert_eq!(decode(&next), json!({"BTC": {"midPx": "101.0"}}));
}

#[tokio::test]
async fn all_dexs_asset_ctxs_relays_each_upstream_frame_verbatim() {
    let t = start().await;
    let relay = t.server.state().market.all_dexs_asset_ctxs().clone();
    let one = r#"{"channel":"allDexsAssetCtxs","data":{"ctxs":[["",[{"funding":"0.0000125","markPx":"100.0"}]],["xyz",[]]]}}"#;
    relay.inject(one);
    let mut ws = t.ws().await;
    ws.send(json!({"method": "subscribe", "subscription": {"type": "allDexsAssetCtxs"}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    assert_eq!(
        ws.next_text().await,
        one,
        "the latest frame is sent at once, verbatim"
    );
    let two = one.replace("100.0", "101.0");
    relay.inject(&two);
    assert_eq!(ws.next_text().await, two);
}
