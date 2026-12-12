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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_wallets_share_a_latency_window() {
    let mut cfg = config();
    cfg.latency_ms = Some(500);
    let t = start_with(cfg).await;
    let bodies: Vec<_> = (1..=100)
        .map(|seed| {
            Wallet::new(seed, Source::Testnet)
                .l1(order_action(vec![limit(0, true, "40000", "0.001", "Gtc")]))
        })
        .collect();
    let start = std::time::Instant::now();
    let replies = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        join_all(bodies.iter().map(|b| t.post("/exchange", b))),
    )
    .await
    .expect("100 serial waits would take 50 seconds");
    eprintln!("100 first orders at 500 ms latency: {:?}", start.elapsed());
    for (status, r) in replies {
        assert_eq!(status, 200);
        assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
    }
    assert_eq!(
        t.get("/shadowbook/accounts")
            .await
            .as_array()
            .unwrap()
            .len(),
        100
    );
}
