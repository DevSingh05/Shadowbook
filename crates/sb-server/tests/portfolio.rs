//! `portfolio` history: value and PnL samples on exchange time, deposits not counted as PnL.

mod common;

use common::*;
use rust_decimal::Decimal;
use sb_server::{ReplayPace, Server};
use sb_signing::Source;
use serde_json::{Value, json};

/// A stepped replay of a BTC book quoted every 30 seconds for six hours (bid 60000, ask 60001),
/// so exchange time can be advanced hours at a time (longer gaps read as a sleeping feed).
async fn stepped() -> TestServer {
    let dir = std::env::temp_dir().join(format!("sb-portfolio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("BTC.hours.jsonl");
    let t0: u64 = 1_795_215_807_265;
    let mut text = json!({"recv_ms": t0 as f64, "msg": {"channel": "subscriptionResponse",
        "data": {"method": "subscribe", "subscription": {"type": "l2", "c": "BTC"}}}})
    .to_string()
        + "\n";
    for k in 0..=(6 * HOUR / 30_000) {
        let t = t0 + k * 30_000;
        let levels = json!([[{"px": "60000.0", "sz": "5.0", "n": 3}], [{"px": "60001.0", "sz": "5.0", "n": 2}]]);
        text += &json!({"recv_ms": (t + 1) as f64, "msg": {"channel": "l2",
            "data": {"s": {"coin": "BTC", "time": t, "levels": levels}}}})
        .to_string();
        text += "\n";
    }
    std::fs::write(&path, text).unwrap();
    let mut cfg = config();
    let replay = cfg.replay.as_mut().unwrap();
    replay.recording = path;
    replay.pace = ReplayPace::Strategy;
    replay.info_fixtures = Some(repo().join("fixtures/info"));
    cfg.latency_ms = Some(0);
    cfg.ip_rate_limit = false;
    let server = Server::start(cfg).await.unwrap();
    TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

async fn now(t: &TestServer) -> u64 {
    t.get("/shadowbook/health").await["engine"]["timeMs"]
        .as_u64()
        .unwrap()
}

async fn advance(t: &TestServer, ms: u64) {
    let to = now(t).await + ms;
    let (code, reply) = t
        .post("/shadowbook/clock/advance", &json!({"toMs": to}))
        .await;
    assert_eq!(code, 200, "{reply}");
}

async fn send(t: &TestServer, w: &Wallet, action: Value) -> Value {
    t.exchange(&w.l1_with(action, now(t).await, None)).await
}

fn dec(v: &Value) -> Decimal {
    v.as_str().unwrap().parse().unwrap()
}

fn window<'a>(p: &'a Value, name: &str) -> &'a Value {
    &p.as_array()
        .unwrap()
        .iter()
        .find(|w| w[0] == name)
        .unwrap_or_else(|| panic!("no {name} in {p}"))[1]
}

const HOUR: u64 = 3_600_000;

#[tokio::test]
async fn history_is_sampled_and_a_deposit_is_not_profit() {
    let t = stepped().await;
    let w = Wallet::new(170, Source::Testnet);
    let r = send(
        &t,
        &w,
        order_action(vec![limit(0, true, "60100", "0.01", "Ioc")]),
    )
    .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    for _ in 0..3 {
        advance(&t, HOUR).await;
    }
    let (s, _) = t
        .post(
            &format!("/shadowbook/accounts/{}/fund", w.address),
            &json!({"amount": "500"}),
        )
        .await;
    assert_eq!(s, 200);
    for _ in 0..2 {
        advance(&t, HOUR).await;
    }
    let p = t
        .info(json!({"type": "portfolio", "user": w.address}))
        .await;
    let all = window(&p, "allTime");
    let values = all["accountValueHistory"].as_array().unwrap();
    let pnls = all["pnlHistory"].as_array().unwrap();
    assert!(values.len() >= 5, "{all}");
    assert_eq!(values.len(), pnls.len());
    assert_eq!(pnls[0][1], "0.0", "{all}");
    assert!(
        values
            .windows(2)
            .all(|v| v[0][0].as_u64() < v[1][0].as_u64()),
        "{all}"
    );
    // The 500 shows in the value, not in the PnL (the position's PnL and the fee are small).
    let first = dec(&values[0][1]);
    let last = dec(&values.last().unwrap()[1]);
    let pnl = dec(&pnls.last().unwrap()[1]);
    assert!(last - first > Decimal::from(450), "{all}");
    assert!(pnl.abs() < Decimal::from(50), "{all}");
    // So do the samples taken between the deposit and now.
    assert!(
        pnls.iter().all(|p| dec(&p[1]).abs() < Decimal::from(50)),
        "{all}"
    );
    assert_eq!(last - first - pnl, Decimal::from(500), "{all}");
    // The day window covers the same few hours; its traded volume counts the buy.
    let day = window(&p, "day");
    assert_eq!(day["pnlHistory"], all["pnlHistory"]);
    assert!(dec(&day["vlm"]) > Decimal::ZERO, "{day}");
    assert_eq!(window(&p, "perpAllTime"), all);
}
