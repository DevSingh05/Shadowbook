//! Issue #14: mainnet's address-based action limit through `/exchange` (trading-rules 13.2).

mod common;

use common::*;
use sb_server::ServerConfig;
use sb_signing::Source;
use serde_json::json;

/// 200 IOC buys far below the ask (the most one action may carry): each one counts a request
/// and is refused, so no open orders pile up.
fn batch() -> serde_json::Value {
    order_action(
        (0..200)
            .map(|_| limit(0, true, "50000", "0.001", "Ioc"))
            .collect(),
    )
}

#[tokio::test]
async fn an_exhausted_address_gets_mainnets_error_and_one_request_per_ten_seconds() {
    let t = start().await;
    let w = Wallet::new(141, Source::Testnet);
    // Fifty batches of 200 spend the initial 10000 (a batch of n counts n here, one for the IP).
    for _ in 0..50 {
        let r = t.exchange(&w.l1(batch())).await;
        assert_eq!(statuses(&r).len(), 200);
    }
    let lim = t
        .info(json!({"type": "userRateLimit", "user": w.address}))
        .await;
    assert_eq!(
        lim,
        json!({"cumVlm": "0.0", "nRequestsUsed": 10000, "nRequestsCap": 10000, "nRequestsSurplus": 0})
    );
    let lev = || json!({"type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 5});
    // Over the cap: one request goes through on the 10-second allowance...
    let r = t.exchange(&w.l1(lev())).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    // ...the next is refused with the whole-request error mainnet sends (HTTP 200).
    let r = t.exchange(&w.l1(lev())).await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Too many cumulative requests sent (10002 > 10000) \
            for cumulative volume traded $0.00. Place taker orders to free up 1 request per USDC \
            traded."})
    );
    // Refused requests still count, as on mainnet.
    let lim = t
        .info(json!({"type": "userRateLimit", "user": w.address}))
        .await;
    assert_eq!(lim["nRequestsUsed"], 10002);
    // Cancels keep a larger allowance, so a throttled bot can still pull its orders.
    let cancel = json!({"type": "cancel", "cancels": [{"a": 0, "o": 1}]});
    let r = t.exchange(&w.l1(cancel)).await;
    assert_eq!(r["status"], "ok", "{r}");
    // Another address is not affected.
    let other = Wallet::new(142, Source::Testnet);
    let r = t.exchange(&other.l1(lev())).await;
    assert_eq!(r["status"], "ok", "{r}");

    // reserveRequestWeight buys requests at 0.0005 USDC each from the perp balance, even while
    // throttled; they offset the count (docs: exchange endpoint, "Reserve Additional Actions").
    let reserve = |weight: u64| json!({"type": "reserveRequestWeight", "weight": weight});
    assert_eq!(
        t.exchange(&w.l1(reserve(1_000_000_000_000))).await,
        json!({"status": "err", "response": "Insufficient balance to reserve request weight."})
    );
    let cash = |s: &serde_json::Value| s["withdrawable"].as_str().unwrap().to_string();
    let before = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    let r = t.exchange(&w.l1(reserve(100))).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let after = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    let paid: f64 = cash(&before).parse::<f64>().unwrap() - cash(&after).parse::<f64>().unwrap();
    assert!((paid - 0.05).abs() < 1e-9, "{paid}");
    // 10003 counted before, plus the two reserve requests, less the 100 reserved.
    let lim = t
        .info(json!({"type": "userRateLimit", "user": w.address}))
        .await;
    assert_eq!(lim["nRequestsUsed"], 9905);
    let r = t.exchange(&w.l1(lev())).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    // Paying for another existing user leaves a surplus there.
    let r = t
        .exchange(&w.l1(json!({"type": "reserveRequestWeight", "weight": 50,
            "destination": other.address})))
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let lim = t
        .info(json!({"type": "userRateLimit", "user": other.address}))
        .await;
    assert_eq!(
        (
            lim["nRequestsUsed"].clone(),
            lim["nRequestsSurplus"].clone()
        ),
        (json!(0), json!(49))
    );
}

#[tokio::test]
async fn the_address_limit_can_be_turned_off() {
    let t = start_with(ServerConfig {
        address_rate_limit: false,
        ..config()
    })
    .await;
    let w = Wallet::new(143, Source::Testnet);
    for _ in 0..50 {
        t.exchange(&w.l1(batch())).await;
    }
    let lev = || json!({"type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 5});
    for _ in 0..3 {
        let r = t.exchange(&w.l1(lev())).await;
        assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    }
    // Still counted for `userRateLimit`.
    let lim = t
        .info(json!({"type": "userRateLimit", "user": w.address}))
        .await;
    assert_eq!(lim["nRequestsUsed"], 10003);
}
