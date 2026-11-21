//! A bot's first actions often go out in parallel (startup orders, leverage, a balance read).
//! When neither recovered candidate is known yet, those concurrent requests must still end on
//! one account: before the `signup` lock each could open its own on a different wrong
//! candidate, and the orders and funds of all but one were stranded there.

mod common;

use common::*;
use futures_util::future::join_all;
use sb_signing::Source;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_first_actions_of_an_unknown_signer_share_one_account() {
    let t = start().await;
    // A mainnet signer on the testnet default: every first action recovers to a fresh wrong
    // candidate, and only a read or a repeated candidate names the real address.
    let w = Wallet::new(97, Source::Mainnet);
    let n = 12;
    let bodies: Vec<_> = (0..n)
        .map(|i| {
            let px = format!("{}", 40000 + i);
            w.l1(order_action(vec![limit(0, true, &px, "0.001", "Gtc")]))
        })
        .collect();
    let replies = join_all(bodies.iter().map(|b| t.post("/exchange", b))).await;
    for (status, r) in &replies {
        assert_eq!(*status, 200);
        assert!(statuses(r)[0]["resting"].is_object(), "{r}");
    }
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open.as_array().map(Vec::len), Some(n), "{open}");
    let accounts = t.get("/shadowbook/accounts").await;
    let addresses: Vec<&str> = accounts
        .as_array()
        .expect("account list")
        .iter()
        .map(|r| r["address"].as_str().unwrap())
        .collect();
    assert_eq!(addresses, vec![w.address.as_str()]);
}
