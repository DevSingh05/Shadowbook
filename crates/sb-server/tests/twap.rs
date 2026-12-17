//! `twapOrder` / `twapCancel`: a TWAP sends a slice every 30 s aimed at `elapsed / total ×
//! size`, as an IOC at most 3% through the mark, and reports through `twapHistory` and
//! `userTwapSliceFills` (Hyperliquid order-types and info-endpoint docs).

mod common;

use common::*;
use rust_decimal::Decimal;
use sb_server::{ReplayPace, Server};
use sb_signing::Source;
use serde_json::{Value, json};

const CLOCK: &str = "/shadowbook/clock/advance";

/// A replay whose exchange time moves only when the test advances it.
async fn stepped() -> TestServer {
    let mut cfg = config();
    cfg.replay.as_mut().unwrap().pace = ReplayPace::Strategy;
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
    let (code, reply) = t.post(CLOCK, &json!({"toMs": to})).await;
    assert_eq!(code, 200, "{reply}");
}

static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Signs on the replay clock: strategy pace checks nonces against exchange time.
async fn send(t: &TestServer, w: &Wallet, action: Value) -> Value {
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nonce = now(t).await + seq;
    t.exchange(&w.l1_with(action, nonce, None)).await
}

fn dec(v: &Value) -> Decimal {
    v.as_str()
        .unwrap_or_else(|| panic!("not a string: {v}"))
        .parse()
        .unwrap()
}

fn twap(sz: &str, minutes: u64, randomize: bool) -> Value {
    json!({"type": "twapOrder", "twap": {"a": 0, "b": true, "s": sz, "r": false, "m": minutes, "t": randomize}})
}

async fn position(t: &TestServer, user: &str) -> Decimal {
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    cs["assetPositions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["position"]["coin"] == "BTC")
        .map_or(Decimal::ZERO, |p| dec(&p["position"]["szi"]))
}

async fn slice_fills(t: &TestServer, user: &str) -> Vec<Value> {
    t.info(json!({"type": "userTwapSliceFills", "user": user}))
        .await
        .as_array()
        .unwrap()
        .clone()
}

/// Starts a TWAP and returns its id; the command is applied once the clock moves.
async fn start(t: &TestServer, w: &Wallet, action: Value) -> u64 {
    let r = send(t, w, action).await;
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(r["response"]["type"], "twapOrder", "{r}");
    r["response"]["data"]["status"]["running"]["twapId"]
        .as_u64()
        .unwrap_or_else(|| panic!("running: {r}"))
}

// The recordings are about 190 s long and a strategy replay pauses at their end, so these tests
// cover the first slices; whole runs, catch-up and long TWAPs are in `sb-engine/tests/twap.rs`.

#[tokio::test]
async fn a_twap_sends_a_slice_every_30_seconds_with_hyperliquids_fill_shape() {
    let t = stepped().await;
    advance(&t, 5_000).await;
    let w = Wallet::new(101, Source::Testnet);
    let id = start(&t, &w, twap("0.01", 5, false)).await;

    // Nothing trades before the first 30 s.
    advance(&t, 29_000).await;
    assert_eq!(position(&t, &w.address).await, Decimal::ZERO);
    // 0.01 BTC over five minutes: ten slices of 0.001, one every 30 s.
    for k in 1..=5u32 {
        advance(&t, 30_000).await;
        let fills = slice_fills(&t, &w.address).await;
        assert_eq!(fills.len(), k as usize, "slice {k}: {fills:?}");
        assert_eq!(fills[0]["twapId"], id);
        let fill = &fills[0]["fill"];
        assert_eq!(fill["sz"], "0.001", "{fill}");
        assert_eq!(fill["twapId"], id, "userFills rows carry it too");
        assert_eq!(
            fill["hash"],
            "0x0000000000000000000000000000000000000000000000000000000000000000"
        );
        assert_eq!(fill["crossed"], true);
    }
    assert_eq!(position(&t, &w.address).await, Decimal::new(5, 3));
    let fills = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    assert_eq!(fills[0]["twapId"], id, "{fills}");

    let history = t
        .info(json!({"type": "twapHistory", "user": w.address}))
        .await;
    let rows = history.as_array().unwrap();
    assert_eq!(rows.len(), 1, "running: only the activation row {history}");
    assert_eq!(rows[0]["status"], json!({"status": "activated"}));
    assert_eq!(rows[0]["twapId"], id);
    let state = &rows[0]["state"];
    assert_eq!(state["executedSz"], "0.0", "{state}");
    assert_eq!(state["sz"], "0.01");
    assert_eq!(state["side"], "B");
    assert_eq!(state["minutes"], 5);
    assert_eq!(state["randomize"], false);
    assert_eq!(state["reduceOnly"], false);
    assert_eq!(state["stopPx"], Value::Null);
    assert_eq!(state["trigger"], Value::Null);
    assert_eq!(state["user"], w.address);
    assert_eq!(state["coin"], "BTC");
}

#[tokio::test]
async fn a_canceled_twap_stops_and_reports_terminated() {
    let t = stepped().await;
    advance(&t, 5_000).await;
    let w = Wallet::new(102, Source::Testnet);
    let id = start(&t, &w, twap("0.01", 5, false)).await;
    advance(&t, 61_000).await;
    assert_eq!(slice_fills(&t, &w.address).await.len(), 2);
    let r = send(&t, &w, json!({"type": "twapCancel", "a": 0, "t": id})).await;
    assert_eq!(
        r,
        json!({"status": "ok", "response": {"type": "twapCancel", "data": {"status": "success"}}})
    );
    advance(&t, 120_000).await;
    assert_eq!(slice_fills(&t, &w.address).await.len(), 2);
    assert_eq!(position(&t, &w.address).await, Decimal::new(2, 3));
    let history = t
        .info(json!({"type": "twapHistory", "user": w.address}))
        .await;
    assert_eq!(
        history[1]["status"],
        json!({"status": "terminated"}),
        "{history}"
    );
    assert_eq!(history[1]["state"]["executedSz"], "0.002");
}

#[tokio::test]
async fn bad_twap_requests_are_errors_inside_an_ok_response() {
    let t = stepped().await;
    advance(&t, 5_000).await;
    let w = Wallet::new(103, Source::Testnet);
    for (action, error) in [
        (twap("0.05", 1, false), "Invalid TWAP duration: 1 min(s)"),
        (
            twap("0.05", 10_081, false),
            "Invalid TWAP duration: 10081 min(s)",
        ),
        (
            twap("0.001", 5, false),
            "TWAP order value too small. Min is $100.",
        ),
    ] {
        let r = send(&t, &w, action).await;
        assert_eq!(r["response"]["data"]["status"]["error"], error, "{r}");
    }
    let r = send(&t, &w, json!({"type": "twapCancel", "a": 0, "t": 424242})).await;
    assert_eq!(
        r["response"]["data"]["status"]["error"],
        "TWAP was never placed, already canceled, or filled."
    );
}

/// Subscribes and returns the first frame on `channel` (the snapshot).
async fn subscribe(ws: &mut Ws, sub: Value) -> Value {
    let channel = sub["type"].as_str().unwrap().to_string();
    ws.send(json!({"method": "subscribe", "subscription": sub}))
        .await;
    ws.next_on(&channel).await["data"].clone()
}

/// Skips `channel` frames until one passes `ok`.
async fn frame_where(ws: &mut Ws, channel: &str, ok: impl Fn(&Value) -> bool) -> Value {
    loop {
        let data = ws.next_on(channel).await["data"].clone();
        if ok(&data) {
            return data;
        }
    }
}

#[tokio::test]
async fn twap_websocket_channels_snapshot_and_stream_the_engines_twaps() {
    let t = stepped().await;
    advance(&t, 5_000).await;
    let w = Wallet::new(104, Source::Testnet);
    let id = start(&t, &w, twap("0.01", 5, false)).await;
    advance(&t, 31_000).await;

    // Snapshots: the activation row, the first slice and the running state.
    let mut ws = t.ws().await;
    let history = subscribe(
        &mut ws,
        json!({"type": "userTwapHistory", "user": w.address}),
    )
    .await;
    assert_eq!(history["isSnapshot"], true, "{history}");
    assert_eq!(history["user"], w.address);
    let rows = history["history"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{history}");
    assert_eq!(rows[0]["status"], json!({"status": "activated"}));
    assert_eq!(rows[0]["twapId"], id);

    let fills = subscribe(
        &mut ws,
        json!({"type": "userTwapSliceFills", "user": w.address}),
    )
    .await;
    assert_eq!(fills["isSnapshot"], true, "{fills}");
    let rows = fills["twapSliceFills"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{fills}");
    assert_eq!(rows[0]["twapId"], id);
    assert_eq!(rows[0]["fill"]["sz"], "0.001");
    assert_eq!(rows[0]["fill"]["twapId"], id);

    let states = subscribe(&mut ws, json!({"type": "twapStates", "user": w.address})).await;
    assert_eq!(states["dex"], "", "{states}");
    assert_eq!(states["user"], w.address);
    let rows = states["states"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{states}");
    assert_eq!(rows[0][0], id);
    assert_eq!(rows[0][1]["executedSz"], "0.001", "{states}");
    assert_eq!(rows[0][1]["sz"], "0.01");
    assert_eq!(rows[0][1]["coin"], "BTC");
    assert_eq!(rows[0][1]["user"], w.address);
    // A builder dex the account has no TWAP on lists none.
    let dexes = t.info(json!({"type": "perpDexs"})).await;
    let dex = dexes
        .as_array()
        .and_then(|d| d.iter().find_map(|x| x["name"].as_str()))
        .expect("the replay has a builder dex");
    let other = subscribe(
        &mut ws,
        json!({"type": "twapStates", "dex": dex, "user": w.address}),
    )
    .await;
    assert_eq!(other["states"], json!([]), "{other}");

    // The next slice streams as a non-snapshot frame.
    advance(&t, 30_000).await;
    let fills = ws.next_on("userTwapSliceFills").await["data"].clone();
    assert_eq!(fills.get("isSnapshot"), None, "{fills}");
    let rows = fills["twapSliceFills"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{fills}");
    assert_eq!(rows[0]["twapId"], id);
    assert_eq!(rows[0]["fill"]["sz"], "0.001");
    let states = frame_where(&mut ws, "twapStates", |d| {
        d["dex"] == "" && d["states"][0][1]["executedSz"] == "0.002"
    })
    .await;
    assert_eq!(states["states"][0][0], id);

    // Canceling streams the terminated row and empties the running states.
    let r = send(&t, &w, json!({"type": "twapCancel", "a": 0, "t": id})).await;
    assert_eq!(r["response"]["data"]["status"], "success", "{r}");
    let history = ws.next_on("userTwapHistory").await["data"].clone();
    assert_eq!(history.get("isSnapshot"), None, "{history}");
    let rows = history["history"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{history}");
    assert_eq!(rows[0]["status"], json!({"status": "terminated"}));
    assert_eq!(rows[0]["twapId"], id);
    assert_eq!(rows[0]["state"]["executedSz"], "0.002");
    frame_where(&mut ws, "twapStates", |d| {
        d["dex"] == "" && d["states"] == json!([])
    })
    .await;

    // A new TWAP streams its activation row.
    let id2 = start(&t, &w, twap("0.01", 5, false)).await;
    let history = ws.next_on("userTwapHistory").await["data"].clone();
    assert_eq!(
        history["history"][0]["status"],
        json!({"status": "activated"}),
        "{history}"
    );
    assert_eq!(history["history"][0]["twapId"], id2);
}
