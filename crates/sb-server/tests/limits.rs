//! Server wiring of the order limits and fee discounts (issues #4 and #6): the whole-request price
//! band, `always_place` on modify, the open-interest cap list and the fee-discount admin route.

mod common;

use common::*;
use sb_signing::Source;
use serde_json::json;

#[tokio::test]
async fn limits_and_fee_discounts_reach_the_wire() {
    let t = start().await;
    let w = Wallet::new(41, Source::Testnet);
    let user = w.address.as_str();
    let (status, row) = t
        .post(
            "/shadowbook/accounts",
            &json!({"address": user, "balance": 100000}),
        )
        .await;
    assert_eq!(status, 200, "{row}");

    // Price band (trading-rules 4.1): a sell at 0.2x the mark or below is refused, with one
    // error for the whole request.
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(0, true, "50000", "0.001", "Gtc"),
            limit(0, false, "10000", "0.001", "Gtc"),
        ])))
        .await;
    assert_eq!(
        r,
        json!({"status": "err",
            "response": "Order price cannot be more than 80% away from the reference price"})
    );

    // always_place (exchange.md 11.5): the replacement is placed though the target is unknown.
    let r = t
        .exchange(&w.l1(json!({"type": "batchModify", "modifies": [
            {"oid": 987654321u64, "order": limit(0, true, "50000", "0.001", "Gtc"), "a": true}]})))
        .await;
    assert!(statuses(&r)[0]["resting"]["oid"].is_u64(), "{r}");
    let r = t
        .exchange(&w.l1(json!({"type": "batchModify", "modifies": [
            {"oid": 987654321u64, "order": limit(0, true, "50000", "0.001", "Gtc")}]})))
        .await;
    assert_eq!(
        statuses(&r)[0],
        json!({"error": "Cannot modify canceled or filled order"})
    );

    // Open-interest cap (trading-rules 4.3).
    let (status, body) = t
        .post("/shadowbook/oi-cap", &json!({"coins": ["BTC"]}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"coins": ["BTC"]}));
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    assert_eq!(
        statuses(&r)[0],
        json!({"error": "Order would increase open interest while open interest is capped"})
    );
    let (status, _) = t.post("/shadowbook/oi-cap", &json!({"coins": "BTC"})).await;
    assert_eq!(status, 400);

    // Staking (Silver, > 1000 HYPE) and referral discounts in `userFees` (trading-rules 7.2):
    // user rates after staking, referral reported separately.
    let (status, body) = t
        .post(
            &format!("/shadowbook/accounts/{user}/fees"),
            &json!({"hypeStaked": "1001", "referred": true}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["address"], user, "the account's admin row: {body}");
    let fees = t.info(json!({"type": "userFees", "user": user})).await;
    assert_eq!(fees["userCrossRate"], "0.0003825", "{fees}");
    assert_eq!(fees["userAddRate"], "0.0001275");
    assert_eq!(fees["activeReferralDiscount"], "0.04");
    assert_eq!(
        fees["activeStakingDiscount"],
        json!({"bpsOfMaxSupply": "0.01", "discount": "0.15"})
    );
    let (status, _) = t
        .post(
            &format!("/shadowbook/accounts/{user}/fees"),
            &json!({"hypeStaked": "-1"}),
        )
        .await;
    assert_eq!(status, 400);
}
