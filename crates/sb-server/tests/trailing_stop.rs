//! `trailingStop`: a stop-market order whose trigger follows the best mark price since
//! activation and never moves back (Hyperliquid order-types docs).

mod common;

use common::*;
use rust_decimal::Decimal;
use sb_signing::Source;
use serde_json::{Value, json};

fn dec(v: &Value) -> Decimal {
    v.as_str()
        .unwrap_or_else(|| panic!("not a string: {v}"))
        .parse()
        .unwrap()
}

async fn mark(t: &TestServer, px: &str) {
    let (status, body) = t
        .post("/shadowbook/mark", &json!({"coin": "BTC", "markPx": px}))
        .await;
    assert_eq!(status, 200, "{body}");
}

/// The open trigger order `oid` from `frontendOpenOrders`, if still open.
async fn open_order(t: &TestServer, user: &str, oid: u64) -> Option<Value> {
    let orders = t
        .info(json!({"type": "frontendOpenOrders", "user": user}))
        .await;
    orders
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["oid"].as_u64() == Some(oid))
        .cloned()
}

async fn btc_position(t: &TestServer, user: &str) -> Decimal {
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    cs["assetPositions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["position"]["coin"] == "BTC")
        .map_or(Decimal::ZERO, |p| dec(&p["position"]["szi"]))
}

async fn open_long(t: &TestServer, w: &Wallet) {
    let mids = t.info(json!({"type": "allMids"})).await;
    let mid: f64 = mids["BTC"].as_str().unwrap().parse().unwrap();
    let px = format!("{}", (mid * 1.05).round());
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, &px, "0.01", "Ioc")])))
        .await;
    assert!(statuses(&r)[0].get("filled").is_some(), "{r}");
}

fn trailing(retracement: Value, activation: Value) -> Value {
    json!({
        "type": "trailingStop", "asset": 0, "isBuy": false, "sz": "0.01", "reduceOnly": true,
        "retracement": retracement, "activationPx": activation,
    })
}

#[tokio::test]
async fn trailing_stop_follows_the_high_and_fires_on_the_retracement() {
    let t = start().await;
    let w = Wallet::new(91, Source::Testnet);
    open_long(&t, &w).await;
    mark(&t, "50000").await;

    let r = t
        .exchange(&w.l1(trailing(json!({"pct": "1%"}), Value::Null)))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(r["response"]["type"], "trailingStop", "{r}");
    let oid = r["response"]["data"]["oid"].as_u64().expect("oid");

    let o = open_order(&t, &w.address, oid).await.expect("open");
    assert_eq!(o["orderType"], "Stop Market", "{o}");
    assert_eq!(o["isTrigger"], true);
    assert_eq!(dec(&o["triggerPx"]), Decimal::from(49_500), "{o}");

    // A new high moves the trigger up with it.
    mark(&t, "52000").await;
    let o = open_order(&t, &w.address, oid).await.expect("open");
    assert_eq!(dec(&o["triggerPx"]), Decimal::from(51_480), "{o}");
    assert_eq!(o["triggerCondition"], "Price below 51480");

    // A dip that stays above the trigger leaves it where it is: it never moves back.
    mark(&t, "51600").await;
    let o = open_order(&t, &w.address, oid).await.expect("open");
    assert_eq!(dec(&o["triggerPx"]), Decimal::from(51_480), "{o}");
    assert_eq!(btc_position(&t, &w.address).await, Decimal::new(1, 2));

    // Through the trigger: it fires as a market order and closes the long.
    mark(&t, "51400").await;
    assert!(open_order(&t, &w.address, oid).await.is_none());
    let status = t
        .info(json!({"type": "orderStatus", "user": w.address, "oid": oid}))
        .await;
    assert_eq!(status["order"]["status"], "filled", "{status}");
    assert_eq!(btc_position(&t, &w.address).await, Decimal::ZERO);
}

#[tokio::test]
async fn trailing_stop_waits_for_its_activation_price() {
    let t = start().await;
    let w = Wallet::new(92, Source::Testnet);
    open_long(&t, &w).await;
    mark(&t, "50000").await;

    let r = t
        .exchange(&w.l1(trailing(json!({"px": "500"}), json!("53000"))))
        .await;
    let oid = r["response"]["data"]["oid"].as_u64().expect("oid");

    // Before activation a fall cannot fire it.
    mark(&t, "48000").await;
    assert!(open_order(&t, &w.address, oid).await.is_some());
    assert_eq!(btc_position(&t, &w.address).await, Decimal::new(1, 2));

    // The mark reaches the activation price: trailing starts 500 below it.
    mark(&t, "53000").await;
    let o = open_order(&t, &w.address, oid).await.expect("open");
    assert_eq!(dec(&o["triggerPx"]), Decimal::from(52_500), "{o}");
    mark(&t, "54000").await;
    let o = open_order(&t, &w.address, oid).await.expect("open");
    assert_eq!(dec(&o["triggerPx"]), Decimal::from(53_500), "{o}");
    mark(&t, "53500").await;
    assert!(open_order(&t, &w.address, oid).await.is_none());
    assert_eq!(btc_position(&t, &w.address).await, Decimal::ZERO);
}

#[tokio::test]
async fn trailing_stop_rejects_bad_retracements_and_cancels_like_an_order() {
    let t = start().await;
    let w = Wallet::new(93, Source::Testnet);
    open_long(&t, &w).await;
    mark(&t, "50000").await;
    for bad in [
        json!({"pct": "0%"}),
        json!({"pct": "100%"}),
        json!({"pct": "1"}),
        json!({"px": "60000"}),
    ] {
        let r = t.exchange(&w.l1(trailing(bad.clone(), Value::Null))).await;
        assert_eq!(r["status"], "err", "{bad}: {r}");
    }
    let r = t
        .exchange(&w.l1(trailing(json!({"pct": "2.5%"}), Value::Null)))
        .await;
    let oid = r["response"]["data"]["oid"].as_u64().expect("oid");
    let o = open_order(&t, &w.address, oid).await.expect("open");
    assert_eq!(dec(&o["triggerPx"]), Decimal::from(48_750), "{o}");
    let r = t
        .exchange(&w.l1(json!({"type": "cancel", "cancels": [{"a": 0, "o": oid}]})))
        .await;
    assert_eq!(statuses(&r)[0], "success", "{r}");
    assert!(open_order(&t, &w.address, oid).await.is_none());
}
