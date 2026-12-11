//! `GET /shadowbook/accounts/<addr>/queue`: an account's open orders, each with the engine's
//! estimate of its place in the queue.

mod common;

use common::*;
use sb_signing::Source;
use serde_json::json;

#[tokio::test]
async fn open_orders_carry_their_queue_estimate() {
    let t = start().await;
    let w = Wallet::new(61, Source::Testnet);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "59000", "0.001", "Gtc")])))
        .await;
    let oid = statuses(&r)[0]["resting"]["oid"].as_u64().expect("resting");

    let rows = t
        .get(&format!("/shadowbook/accounts/{}/queue", w.address))
        .await;
    let rows = rows.as_array().expect("an array of orders");
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row["oid"], oid);
    assert_eq!(row["coin"], "BTC");
    assert_eq!(row["side"], "B");
    assert_eq!(row["sz"], "0.001");
    // The estimate itself depends on the book; its shape does not.
    let queue = &row["queue"];
    assert!(queue.is_object(), "{row}");
    for key in ["ahead", "ahead_lo", "ahead_hi", "level_sz", "source"] {
        assert!(queue.get(key).is_some(), "missing {key}: {queue}");
    }
}

#[tokio::test]
async fn an_account_without_orders_has_an_empty_queue() {
    let t = start().await;
    let w = Wallet::new(62, Source::Testnet);
    let rows = t
        .get(&format!("/shadowbook/accounts/{}/queue", w.address))
        .await;
    assert_eq!(rows, json!([]));
}
