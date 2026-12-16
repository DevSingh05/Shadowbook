//! Fault injection: refused requests, lost replies and dropped websockets.

mod common;

use std::time::Duration;

use common::*;
use futures_util::StreamExt;
use sb_server::chaos::ChaosSettings;
use sb_server::config::ServerConfig;
use sb_signing::Source;
use serde_json::json;

#[tokio::test]
async fn refused_requests_alternate_429_and_502_and_are_not_processed() {
    let t = start_with(ServerConfig {
        chaos: ChaosSettings {
            http_error_rate: 1.0,
            ..ChaosSettings::default()
        },
        ..config()
    })
    .await;
    let (s1, b1) = t.post("/info", &json!({"type": "allMids"})).await;
    let (s2, b2) = t.post("/info", &json!({"type": "allMids"})).await;
    assert_eq!((s1, b1), (429, json!(null)));
    assert_eq!((s2, b2), (502, json!("Bad Gateway")));
    let w = Wallet::new(151, Source::Testnet);
    let (s, _) = t
        .post(
            "/exchange",
            &w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])),
        )
        .await;
    assert!(s == 429 || s == 502);
    // Turned off at runtime: nothing was placed.
    let (s, _) = t.post("/shadowbook/chaos", &json!({})).await;
    assert_eq!(s, 200);
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open, json!([]));
    let state = t.get("/shadowbook/chaos").await;
    assert_eq!(state["injected"]["httpErrors"], 3);
    assert_eq!(state["settings"]["httpErrorRate"], 0.0);
}

#[tokio::test]
async fn a_lost_reply_still_places_the_order() {
    let t = start().await;
    let (s, _) = t
        .post("/shadowbook/chaos", &json!({"lostReplyRate": 1.0}))
        .await;
    assert_eq!(s, 200);
    let w = Wallet::new(152, Source::Testnet);
    let (s, body) = t
        .post(
            "/exchange",
            &w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])),
        )
        .await;
    assert_eq!((s, body), (502, json!("Bad Gateway")));
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open.as_array().map(Vec::len), Some(1), "{open}");
    let (s, body) = t
        .post("/shadowbook/chaos", &json!({"lostReplyRate": 2}))
        .await;
    assert_eq!(s, 400, "{body}");
}

#[tokio::test]
async fn websockets_are_dropped_on_demand_and_on_a_timer() {
    let t = start().await;
    let mut ws = t.ws().await;
    ws.send(json!({"method": "ping"})).await;
    assert_eq!(ws.next().await["channel"], "pong");
    let (_, r) = t
        .post("/shadowbook/chaos/drop-websockets", &json!({}))
        .await;
    assert_eq!(r["dropped"], 1);
    let end = tokio::time::timeout(Duration::from_secs(5), ws.socket.next()).await;
    assert!(
        matches!(end, Ok(None | Some(Err(_)))),
        "connection still open: {end:?}"
    );

    t.post("/shadowbook/chaos", &json!({"wsDropSecs": 0.2}))
        .await;
    let mut ws = t.ws().await;
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.socket.next().await {
                None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(end.is_ok(), "not dropped within 5 s");
    let state = t.get("/shadowbook/chaos").await;
    assert_eq!(state["injected"]["wsDrops"], 2);
}

/// A stray `error` frame (no request id) arrives inside a websocket order's ack window, and the
/// order is placed and acknowledged as usual (the ccxt issue 31549 situation).
#[tokio::test]
async fn a_stray_error_frame_precedes_a_websocket_post_that_still_succeeds() {
    let t = start().await;
    let (s, _) = t
        .post("/shadowbook/chaos", &json!({"wsErrorFrameRate": 1.0}))
        .await;
    assert_eq!(s, 200);
    let w = Wallet::new(153, Source::Testnet);
    let mut ws = t.ws().await;
    let action = w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]));
    ws.send(json!({"method": "post", "id": 7, "request": {"type": "action", "payload": action}}))
        .await;
    let first = ws.next().await;
    assert_eq!(
        first,
        json!({"channel": "error",
            "data": "Error parsing JSON into valid websocket request: {\"type\":\"allMids\"}"})
    );
    let reply = ws.next_on("post").await;
    assert_eq!(reply["data"]["id"], 7, "{reply}");
    let response = &reply["data"]["response"]["payload"];
    assert!(statuses(response)[0]["resting"]["oid"].is_u64(), "{reply}");
    let state = t.get("/shadowbook/chaos").await;
    assert_eq!(state["injected"]["wsErrorFrames"], 1);
    let (s, body) = t
        .post("/shadowbook/chaos", &json!({"wsErrorFrameRate": -0.1}))
        .await;
    assert_eq!(s, 400, "{body}");
}
