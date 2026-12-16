//! Prop-firm challenge rules through the admin API: set, breach on a mark override, lock, clear.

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

#[tokio::test]
async fn rules_lock_the_account_on_a_breach() {
    let t = start().await;
    let w = Wallet::new(57, Source::Mainnet);
    let user = w.address.as_str();
    let rules = format!("/shadowbook/accounts/{user}/rules");
    let (status, row) = t
        .post(
            "/shadowbook/accounts",
            &json!({"address": user, "balance": 10000}),
        )
        .await;
    assert_eq!(status, 200, "{row}");

    // No challenge yet.
    assert_eq!(
        t.get(&rules).await,
        json!({"address": user, "rules": null, "status": null})
    );
    // Bad input.
    for body in [
        json!({"maxDrawdown": "0"}),
        json!({"maxDrawdown": "abc"}),
        json!({"maxLoss": "5"}),
    ] {
        let (status, _) = t.post(&rules, &body).await;
        assert_eq!(status, 400, "{body}");
    }

    let (status, row) = t
        .post(&rules, &json!({"maxDrawdown": "100", "profitTarget": 500}))
        .await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(
        row["rules"],
        json!({"maxDailyLoss": null, "maxDrawdown": "100.0", "profitTarget": "500.0"})
    );
    assert_eq!(row["status"]["startEquity"], "10000.0");
    assert_eq!(row["status"]["locked"], false);

    // Buy 0.1 BTC at the recording's best ask.
    let book = t.info(json!({"type": "l2Book", "coin": "BTC"})).await;
    let ask = dec(&book["levels"][1][0]["px"]).normalize();
    let r = t
        .exchange(&w.l1(order_action(vec![limit(
            0,
            true,
            &ask.to_string(),
            "0.1",
            "Ioc",
        )])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");

    // A mark 2000 below the entry loses 200 on 0.1 BTC: past the 100 drawdown.
    let mark = ask - Decimal::from(2000);
    let (status, body) = t
        .post(
            "/shadowbook/mark",
            &json!({"coin": "BTC", "markPx": mark.to_string()}),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    let row = t.get(&rules).await;
    let s = &row["status"];
    assert_eq!(s["locked"], true, "{row}");
    assert_eq!(s["breach"]["rule"], "maxDrawdown");
    assert_eq!(s["breach"]["limit"], "100.0");
    assert!(dec(&s["breach"]["loss"]) > Decimal::from(200), "{row}");
    assert_eq!(s["targetReached"], false);
    let message = "Shadowbook: account locked: max drawdown of 100 USDC breached";
    assert_eq!(s["breach"]["message"], message);

    // The position was sent to the book.
    let ch = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    assert_eq!(ch["assetPositions"], json!([]), "{ch}");

    // New risk is refused as a whole.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(
            0,
            true,
            &ask.to_string(),
            "0.001",
            "Ioc",
        )])))
        .await;
    assert_eq!(r, json!({"status": "err", "response": message}));

    // `{}` clears the challenge and the account trades again.
    let (status, row) = t.post(&rules, &json!({})).await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["rules"], Value::Null);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(
            0,
            false,
            &(ask + Decimal::from(1000)).to_string(),
            "0.001",
            "Gtc",
        )])))
        .await;
    assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
}
