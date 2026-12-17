//! Request ids never repeat across a restart. A command still in flight when the server stops
//! is in the snapshot with its id; a command sent after the restart must get a new one, or the
//! old command's result would answer the new request (and the session ledger would match a
//! flow to the wrong command).

mod common;

use std::time::Duration;

use common::*;
use sb_signing::Source;
use serde_json::{Value, json};

async fn exchange_now(t: &TestServer) -> u64 {
    t.get("/shadowbook/health").await["engine"]["timeMs"]
        .as_u64()
        .unwrap()
}

async fn pending(t: &TestServer) -> usize {
    t.server
        .state()
        .rt
        .view(|e| e.pending_commands())
        .await
        .unwrap()
}

/// Sends an order in the background (it waits for its modelled latency) and returns once the
/// engine holds it.
async fn send_order(
    t: &TestServer,
    w: &Wallet,
    px: &str,
    sz: &str,
) -> tokio::task::JoinHandle<Value> {
    let before = pending(t).await;
    let body = w.l1(order_action(vec![limit(0, true, px, sz, "Gtc")]));
    let http = t.http.clone();
    let url = format!("{}/exchange", t.base);
    let task = tokio::spawn(async move {
        http.post(url)
            .json(&body)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    for _ in 0..500 {
        if pending(t).await > before {
            return task;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the order never reached the engine");
}

/// Moves exchange time on by `ms` with a `Clock` event: queued commands whose time came apply.
async fn tick(t: &TestServer, ms: u64) {
    let time_ms = exchange_now(t).await + ms;
    t.server
        .state()
        .rt
        .apply(sb_recorder::Input::Event(sb_core::MarketEvent::Clock {
            time_ms,
        }))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_command_in_flight_across_a_restart_keeps_its_id_and_new_ones_do_not_reuse_it() {
    restart_with_an_order_in_flight(false).await;
}

/// A snapshot written before the counter was saved: ids start above the highest one still in
/// flight.
#[tokio::test]
async fn without_a_saved_counter_ids_start_above_the_commands_in_flight() {
    restart_with_an_order_in_flight(true).await;
}

async fn restart_with_an_order_in_flight(drop_counter: bool) {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "snapshot-request-ids-{}-{}",
        std::process::id(),
        nonce()
    ));
    let mut cfg = config();
    cfg.data_dir = Some(dir.clone());
    // Ten minutes of modelled latency: an order stays queued until exchange time is moved.
    cfg.latency_ms = Some(600_000);
    let w = Wallet::new(175, Source::Testnet);

    let t = start_with(cfg.clone()).await;
    // Opens the account at once (no latency for admin creation).
    let (s, _) = t
        .post(
            &format!("/shadowbook/accounts/{}/fund", w.address),
            &json!({"amount": "10000"}),
        )
        .await;
    assert_eq!(s, 200);
    let first = send_order(&t, &w, "50000", "0.001").await;
    assert_eq!(pending(&t).await, 1);
    let old_id = t
        .server
        .state()
        .rt
        .view(|e| e.max_pending_request_id())
        .await
        .unwrap()
        .unwrap();
    t.server.shutdown().await.unwrap();
    first.abort();
    let path = dir.join("snapshot.json");
    let mut snap: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let saved = snap.as_object_mut().unwrap().remove("next_request_id");
    assert_eq!(saved, Some(json!(old_id + 1)));
    if drop_counter {
        std::fs::write(&path, serde_json::to_vec(&snap).unwrap()).unwrap();
    }

    let t = start_with(cfg).await;
    // The order is still queued with its id, and the counter starts above it.
    assert_eq!(pending(&t).await, 1);
    assert!(t.server.state().rt.next_request_id() > old_id);
    // The same commands as before the restart, so a counter that started again would give the
    // second order the first order's id: a deposit, then the order.
    let (s, _) = t
        .post(
            &format!("/shadowbook/accounts/{}/fund", w.address),
            &json!({"amount": "10000"}),
        )
        .await;
    assert_eq!(s, 200);
    // Time moves past both orders: the old one lands first.
    let second = send_order(&t, &w, "50001", "0.002").await;
    tick(&t, 1_200_000).await;
    let r = tokio::time::timeout(Duration::from_secs(10), second)
        .await
        .expect("answered")
        .unwrap();
    let oid = statuses(&r)[0]["resting"]["oid"]
        .as_u64()
        .unwrap_or_else(|| panic!("{r}"));
    // The answer is the second order's own, not the first's.
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    let mine = open
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["oid"].as_u64() == Some(oid))
        .unwrap_or_else(|| panic!("{oid} not open: {open}"));
    assert_eq!(mine["limitPx"], "50001.0", "{open}");
    assert_eq!(mine["sz"], "0.002", "{open}");
    assert_eq!(
        open.as_array().unwrap().len(),
        2,
        "both orders rest: {open}"
    );
}
