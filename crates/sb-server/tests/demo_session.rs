//! Generates `fixtures/sessions/demo`, the small recorded session the telemetry TUI (`sb-tui`,
//! `shadowbook scope`) shows and tests against. Not part of the normal suite: it replays the BTC
//! recording at ten times its recorded pace (about 20 s of wall time) and writes into
//! `fixtures/`. Run it on purpose:
//!
//! ```text
//! SB_WRITE_DEMO=1 cargo test -p shadowbook-server --test demo_session -- --ignored --nocapture
//! ```
//!
//! It refuses to overwrite an existing `fixtures/sessions/demo`; move that to `archive/` first.
//!
//! What it does, keyed to exchange time (the recording's mid drifts up for a minute, then falls
//! about 200 dollars):
//! - an observation, a prompt, a response and a decision, then a 0.3 BTC taker buy;
//! - a reduce-only stop below the market and a post-only take-profit offer above it;
//! - a second account that buys and sells a little;
//! - the stop fires on the way down; a short entered with a decision that names its cloid, and
//!   a resting bid below to cover it.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};

struct Demo {
    t: TestServer,
    t0: u64,
}

impl Demo {
    async fn now(&self) -> u64 {
        self.t.server.state().rt.view(|e| e.now()).await.unwrap()
    }

    /// Waits until exchange time is `secs` past the recording's start.
    async fn at(&self, secs: f64) {
        let target = self.t0 + (secs * 1000.0) as u64;
        for _ in 0..20_000 {
            if self.now().await >= target || self.t.server.state().rt.feed_ended() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("exchange time never reached +{secs}s");
    }

    async fn note(&self, w: &Wallet, body: Value) {
        let mut body = body;
        body["user"] = json!(w.address);
        let (status, reply) = self.t.post("/shadowbook/annotate", &body).await;
        assert_eq!(status, 200, "{reply}");
    }

    async fn order(&self, w: &Wallet, order: Value) -> Value {
        let reply = self.t.exchange(&w.l1(order_action(vec![order]))).await;
        let status = statuses(&reply)[0].clone();
        println!("order -> {status}");
        status
    }
}

fn trigger(buy: bool, px: &str, sz: &str, trigger_px: &str) -> Value {
    json!({"a": 0, "b": buy, "p": px, "s": sz, "r": true,
           "t": {"trigger": {"isMarket": true, "triggerPx": trigger_px, "tpsl": "sl"}}})
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, to.join(path.file_name().unwrap())).unwrap();
    }
}

#[tokio::test]
#[ignore = "writes fixtures/sessions/demo; run with SB_WRITE_DEMO=1"]
async fn record_the_demo_session() {
    if std::env::var("SB_WRITE_DEMO").is_err() {
        eprintln!("SB_WRITE_DEMO is not set; nothing written");
        return;
    }
    let out = repo().join("fixtures/sessions/demo");
    assert!(
        !out.exists(),
        "{} exists; move it to archive/ first",
        out.display()
    );
    let scratch: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("demo-session-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();

    let cfg = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        replay: Some(ReplayConfig {
            recording: repo().join("fixtures/ws/BTC.all.jsonl"),
            pace: ReplayPace::Recorded,
            speed: 10.0,
            info_fixtures: None,
        }),
        record: true,
        record_dir: Some(scratch.clone()),
        record_checkpoint_secs: 30,
        ..ServerConfig::default()
    };
    let server = Server::start(cfg).await.expect("server starts");
    let base = format!("http://{}", server.local_addr());
    let session = server.state().rt.recording().unwrap().dir.clone();
    let t = TestServer {
        server,
        base,
        http: reqwest::Client::new(),
    };
    for _ in 0..2000 {
        if t.server.state().market.cache().book("BTC").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let t0 = t.server.state().rt.view(|e| e.now()).await.unwrap();
    let demo = Demo { t, t0 };
    let bot = Wallet::new(0x5d, Source::Testnet);
    let other = Wallet::new(0x6e, Source::Testnet);

    demo.at(2.0).await;
    demo.note(
        &bot,
        json!({"kind": "observation", "decisionId": "d-1", "tags": ["book"],
        "text": "Bids stacked 59,226-59,234 (about 9 BTC in 9 levels); offers thin above 59,240.",
        "data": {"mid": 59234.5, "bid_depth_btc": 9.1, "ask_depth_btc": 4.2}}),
    )
    .await;
    demo.note(&bot, json!({"kind": "prompt", "decisionId": "d-1", "tags": ["llm"],
        "text": "BTC mid 59,234.5, book 2:1 bid-heavy, last 20 trades 70% buys. Long, short or flat? Give size and a stop."}))
        .await;
    demo.note(
        &bot,
        json!({"kind": "response", "decisionId": "d-1", "tags": ["llm"],
        "text": "Long 0.3 BTC. The bid wall should hold a push to 59,260; invalidate below 59,195.",
        "data": {"model": "demo-llm", "confidence": 0.72}}),
    )
    .await;
    demo.note(
        &bot,
        json!({"kind": "decision", "decisionId": "d-1", "tags": ["entry"],
        "text": "BUY 0.3 BTC IOC, stop 59,195, take 0.1 off at 59,262.",
        "data": {"side": "buy", "size": 0.3, "stop": 59195, "target": 59262}}),
    )
    .await;
    demo.order(&bot, limit(0, true, "59300", "0.3", "Ioc"))
        .await;
    demo.order(&bot, trigger(false, "59000", "0.3", "59195"))
        .await;
    demo.order(&bot, limit(0, false, "59262", "0.1", "Alo"))
        .await;

    demo.at(30.0).await;
    demo.order(&other, limit(0, true, "59300", "0.05", "Ioc"))
        .await;
    demo.note(
        &other,
        json!({"kind": "note", "text": "grid bot: first rung filled"}),
    )
    .await;

    demo.at(58.0).await;
    demo.note(
        &bot,
        json!({"kind": "observation", "decisionId": "d-2",
        "text": "Mid tagged 59,264 and stalled; offers refilling at 59,265."}),
    )
    .await;

    demo.at(100.0).await;
    demo.note(
        &bot,
        json!({"kind": "decision", "decisionId": "d-2", "tags": ["risk"],
        "text": "Momentum flipped (mid 59,216, sells 65% of the tape). Keep the stop; do not add.",
        "data": {"action": "hold", "stop": 59195}}),
    )
    .await;
    demo.order(&other, limit(0, false, "59100", "0.05", "Ioc"))
        .await;

    demo.at(126.0).await;
    let cloid = "0x0000000000000000000000000000d003";
    demo.note(
        &bot,
        json!({"kind": "prompt", "decisionId": "d-3", "tags": ["llm"],
        "text": "Stopped out of the long. Mid 59,170 and falling, bids pulling. Short?"}),
    )
    .await;
    demo.note(
        &bot,
        json!({"kind": "response", "decisionId": "d-3", "tags": ["llm"],
        "text": "Short 0.2 into the breakdown; cover passively at 59,100.",
        "data": {"model": "demo-llm", "confidence": 0.64}}),
    )
    .await;
    demo.note(
        &bot,
        json!({"kind": "decision", "decisionId": "d-3", "tags": ["entry"],
        "cloid": cloid, "text": "SELL 0.2 BTC IOC; resting bid 0.2 at 59,100 to cover.",
        "data": {"side": "sell", "size": 0.2, "cover": 59100}}),
    )
    .await;
    let mut short = limit(0, false, "59000", "0.2", "Ioc");
    short["c"] = json!(cloid);
    demo.order(&bot, short).await;
    let mut cover = limit(0, true, "59100", "0.2", "Gtc");
    cover["r"] = json!(true);
    demo.order(&bot, cover).await;

    // Let the recording run out, then close the session cleanly.
    for _ in 0..20_000 {
        if demo.t.server.state().rt.feed_ended() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let Demo { t, .. } = demo;
    t.server.shutdown().await.unwrap();
    copy_dir(&session, &out);
    println!("wrote {}", out.display());
}
