//! The strategy controls the replay boundary even when a signed action blocks.
mod common;
use common::*;
use sb_server::{ReplayPace, Server};
use sb_signing::Source;
use serde_json::json;

async fn stepped() -> TestServer {
    let mut cfg = config();
    cfg.replay.as_mut().unwrap().pace = ReplayPace::Strategy;
    cfg.latency_ms = Some(530);
    cfg.ip_rate_limit = false;
    let server = Server::start(cfg).await.unwrap();
    TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

const CLOCK: &str = "/shadowbook/clock/advance";

#[tokio::test]
async fn strategy_cannot_see_future_books_and_signed_orders_consume_exchange_time() {
    let t = stepped().await;
    let h = t.get("/shadowbook/health").await;
    let now = h["engine"]["timeMs"].as_u64().unwrap();
    assert_eq!(h["strategyClock"], true);
    let query = json!({"type":"l2Book","coin":"BTC"});
    let book = t.info(query.clone()).await;
    assert_eq!(book["time"], now);
    tokio::time::sleep(std::time::Duration::from_millis(75)).await;
    assert_eq!(t.get("/shadowbook/health").await["engine"]["timeMs"], now);
    let (code, reply) = t.post(CLOCK, &json!({"toMs":now + 1})).await;
    assert_eq!(code, 200);
    assert_eq!(reply["timeMs"], now + 1);
    assert_eq!(t.info(query.clone()).await, book);
    assert_eq!(t.post(CLOCK, &json!({"toMs":now})).await.0, 400);
    let w = Wallet::new(79, Source::Testnet);
    let order = w.l1_with(
        order_action(vec![limit(0, true, "60000", "0.001", "Ioc")]),
        now,
        None,
    );
    let accepted = t.exchange(&order).await;
    assert!(statuses(&accepted)[0]["filled"].is_object(), "{accepted}");
    let after = t.get("/shadowbook/health").await;
    assert_eq!(after["engine"]["timeMs"], now + 531);
    assert_eq!(after["engine"]["pendingCommands"], 0);
    let next = t.post(CLOCK, &json!({})).await.1;
    assert!(next["timeMs"].as_u64().unwrap() > now + 531);
    assert_eq!(t.info(query).await["time"], next["timeMs"]);
    t.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_read_only_strategy_can_visit_every_recorded_book() {
    let t = stepped().await;
    let path = repo().join("fixtures/ws/BTC.all.jsonl");
    let books: Vec<_> = sb_feed::Replay::open(path, Default::default())
        .unwrap()
        .filter_map(|ev| match ev.unwrap() {
            sb_core::MarketEvent::Book { time_ms, bids, .. } => Some((time_ms, bids[0].px)),
            _ => None,
        })
        .collect();
    assert!(books.len() > 300);
    for (i, (time, bid)) in books.into_iter().enumerate() {
        if i > 0 {
            let reply = t.post(CLOCK, &json!({})).await;
            assert_eq!(reply.0, 200);
            assert_eq!(reply.1["timeMs"], time, "book {i}");
        }
        let current = t.server.state().market.cache().book("BTC").unwrap();
        assert_eq!((current.time, current.levels[0][0].px.get()), (time, bid));
    }
    let end = t.post(CLOCK, &json!({})).await.1;
    assert_eq!(end["feedEnded"], true);
    assert_eq!(end, t.post(CLOCK, &json!({})).await.1);
    t.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn normal_replays_reject_clock_control() {
    let t = start().await;
    assert_eq!(t.post(CLOCK, &json!({})).await.0, 400);
    t.server.shutdown().await.unwrap();
}
