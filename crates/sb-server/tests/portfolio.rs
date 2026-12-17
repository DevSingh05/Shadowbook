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
    // One directory per call: tests in this binary run at once, and a shared recording file
    // could be read while another test is still writing it.
    static RUN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sb-portfolio-{}-{run}", std::process::id()));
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

static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Signs on the replay clock, a distinct nonce each time (exchange time may not move).
async fn send(t: &TestServer, w: &Wallet, action: Value) -> Value {
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    t.exchange(&w.l1_with(action, now(t).await + seq, None))
        .await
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
    // The first sample is taken after the opening buy, so it already carries its fee.
    assert!(dec(&pnls[0][1]) <= Decimal::ZERO, "{all}");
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
    assert_eq!(
        last - first - (pnl - dec(&pnls[0][1])),
        Decimal::from(500),
        "{all}"
    );
    // The day window covers the same few hours; its traded volume counts the buy.
    let day = window(&p, "day");
    assert_eq!(day["pnlHistory"], all["pnlHistory"]);
    assert!(dec(&day["vlm"]) > Decimal::ZERO, "{day}");
    assert_eq!(window(&p, "perpAllTime"), all);
}

/// `GET /shadowbook/leaderboard`: mainnet's row shape, ranked; a deposit does not rank anyone up,
/// and `setDisplayName` shows.
#[tokio::test]
async fn leaderboard_ranks_by_window_pnl_and_shows_display_names() {
    let t = stepped().await;
    let trader = Wallet::new(171, Source::Testnet);
    let funded = Wallet::new(172, Source::Testnet);
    // The trader crosses the spread both ways (a loss of spread plus fees); the other only opens
    // an account and gets a deposit.
    let r = send(
        &t,
        &trader,
        order_action(vec![limit(0, true, "60100", "0.1", "Ioc")]),
    )
    .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let r = send(
        &t,
        &trader,
        order_action(vec![limit(0, false, "59900", "0.1", "Ioc")]),
    )
    .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let r = send(
        &t,
        &funded,
        json!({"type": "setDisplayName", "displayName": "saver"}),
    )
    .await;
    assert_eq!(r["status"], "ok", "{r}");
    advance(&t, HOUR).await;
    let (s, _) = t
        .post(
            &format!("/shadowbook/accounts/{}/fund", funded.address),
            &json!({"amount": "5000"}),
        )
        .await;
    assert_eq!(s, 200);
    advance(&t, HOUR).await;

    let board = t.get("/shadowbook/leaderboard").await;
    let rows = board["leaderboardRows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{board}");
    assert_eq!(rows[0]["ethAddress"], json!(funded.address), "{board}");
    assert_eq!(rows[0]["displayName"], "saver");
    assert_eq!(rows[0]["accountValue"], "15000.0");
    assert_eq!(rows[1]["displayName"], json!(null));
    assert_eq!(rows[0]["prize"], 0);
    let windows: Vec<&Value> = rows[0]["windowPerformances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| &w[0])
        .collect();
    assert_eq!(
        windows,
        [
            &json!("day"),
            &json!("week"),
            &json!("month"),
            &json!("allTime")
        ]
    );
    let perf = &rows[0]["windowPerformances"][3][1];
    assert_eq!(perf["pnl"], "0.0", "{perf}");
    assert_eq!(perf["roi"], "0.0", "{perf}");
    let loss = &rows[1]["windowPerformances"][3][1];
    assert!(dec(&loss["pnl"]) < Decimal::ZERO, "{loss}");
    assert!(dec(&loss["roi"]) < Decimal::ZERO, "{loss}");
    assert!(dec(&loss["vlm"]) > Decimal::from(11_000), "{loss}");

    // Ranked by volume instead, the trader comes first.
    let board = t.get("/shadowbook/leaderboard?window=day&sort=vlm").await;
    assert_eq!(
        board["leaderboardRows"][0]["ethAddress"],
        json!(trader.address)
    );
    let s = t
        .http
        .get(format!("{}/shadowbook/leaderboard?window=year", t.base))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(s.as_u16(), 400);
}

fn user_signed(w: &Wallet, mut action: Value) -> Value {
    let n = nonce();
    action["hyperliquidChain"] = json!("Testnet");
    action["signatureChainId"] = json!("0x66eee");
    action["nonce"] = json!(n);
    w.user_signed(action, n)
}

/// A `portfolio` answer with every point's time removed.
fn untimed(p: &Value) -> Value {
    let mut p = p.clone();
    for w in p.as_array_mut().unwrap() {
        for (_, series) in w[1].as_object_mut().unwrap() {
            if let Some(points) = series.as_array_mut() {
                for point in points {
                    point[0] = Value::Null;
                }
            }
        }
    }
    p
}

fn last(w: &Value, key: &str) -> Decimal {
    dec(&w[key].as_array().unwrap().last().unwrap()[1])
}

/// The two `portfolio` series: the plain windows value perps, spot and vault shares, the `perp`
/// ones every perp dex. On the leaderboard a sub-account is part of its master's row, a vault
/// is a row of its own, moving money is never PnL, and equal rows are ordered by address.
#[tokio::test]
async fn portfolio_values_spot_and_vaults_and_the_leaderboard_rolls_up_sub_accounts() {
    let t = start().await;
    let master = Wallet::new(173, Source::Testnet);
    // 1000 of the 10000 to spot, a sub-account with 500, a vault with 1000.
    let r = t
        .exchange(&user_signed(
            &master,
            json!({"type": "usdClassTransfer", "amount": "1000", "toPerp": false}),
        ))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let r = t
        .exchange(&master.l1(json!({"type": "createSubAccount", "name": "bot"})))
        .await;
    let sub = r["response"]["data"].as_str().unwrap().to_string();
    let r = t
        .exchange(
            &master.l1(json!({"type": "subAccountTransfer", "subAccountUser": sub,
            "isDeposit": true, "usd": 500_000_000u64})),
        )
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let n = nonce();
    let create = json!({"type": "createVault", "name": "Paper vault", "description": "a paper test vault",
        "initialUsd": 1_000_000_000u64, "nonce": n});
    let r = t.exchange(&master.l1_with(create, n, None)).await;
    assert_eq!(r["status"], "ok", "{r}");
    let vault = r["response"]["data"].as_str().unwrap().to_string();

    let p = t
        .info(json!({"type": "portfolio", "user": master.address}))
        .await;
    // Total: 10000 - 500 to the sub-account = 9500 (7500 perp + 1000 spot + 1000 in the vault).
    assert_eq!(
        last(window(&p, "allTime"), "accountValueHistory"),
        Decimal::from(9500)
    );
    assert_eq!(
        last(window(&p, "perpAllTime"), "accountValueHistory"),
        Decimal::from(7500)
    );
    for w in ["day", "allTime", "perpDay", "perpAllTime"] {
        assert_eq!(last(window(&p, w), "pnlHistory"), Decimal::ZERO, "{w}");
    }
    // An address in capitals reads the same account.
    let upper = format!("0x{}", master.address[2..].to_ascii_uppercase());
    let p2 = t.info(json!({"type": "portfolio", "user": upper})).await;
    // The last point of every series is stamped with the time of the request, so compare the
    // values only.
    assert_eq!(untimed(&p2), untimed(&p));

    let board = t.get("/shadowbook/leaderboard").await;
    let rows = board["leaderboardRows"].as_array().unwrap();
    let addresses: Vec<&str> = rows
        .iter()
        .map(|r| r["ethAddress"].as_str().unwrap())
        .collect();
    assert!(!addresses.contains(&sub.as_str()), "{board}");
    let row = rows
        .iter()
        .find(|r| r["ethAddress"] == master.address)
        .unwrap();
    // The master's row holds the sub-account's 500: 10000.
    assert_eq!(row["accountValue"], "10000.0", "{board}");
    for w in row["windowPerformances"].as_array().unwrap() {
        assert_eq!(w[1]["pnl"], "0.0", "{w}");
        assert_eq!(w[1]["roi"], "0.0", "{w}");
    }
    let vault_row = rows.iter().find(|r| r["ethAddress"] == vault).unwrap();
    assert_eq!(vault_row["accountValue"], "1000.0");
    // Every row has PnL 0: the order is by address.
    let mut sorted = addresses.clone();
    sorted.sort_unstable();
    assert_eq!(addresses, sorted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_mids_follow_a_book_only_recording() {
    // The recording has only `l2` frames: no context and no `bbo`. `allMids` must still show
    // the middle of the book the engine fills against, not the captured fixture's mid.
    let t = stepped().await;
    advance(&t, 60_000).await;
    let (code, mids) = t.post("/info", &json!({"type": "allMids"})).await;
    assert_eq!(code, 200, "{mids}");
    assert_eq!(mids["BTC"], "60000.5", "{}", mids["BTC"]);
    t.server.shutdown().await.unwrap();
}

fn perf<'a>(board: &'a Value, address: &str, window: &str) -> &'a Value {
    let row = board["leaderboardRows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ethAddress"] == address)
        .unwrap_or_else(|| panic!("no row for {address} in {board}"));
    &row["windowPerformances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w[0] == window)
        .unwrap()[1]
}

/// Moves exchange time on by `ms` (a `Clock` event, as the feed sends when quiet), so the next
/// 15-minute sample is taken.
async fn tick(t: &TestServer, ms: u64) {
    let time_ms = now(t).await + ms;
    t.server
        .state()
        .rt
        .apply(sb_recorder::Input::Event(sb_core::MarketEvent::Clock {
            time_ms,
        }))
        .await
        .unwrap();
}

/// The history, the ledger and the volume are in the snapshot: after a restart on the same data
/// directory the all-time PnL and volume are what they were and the samples continue. A
/// snapshot written before they were persisted still loads; the ledger then starts again.
#[tokio::test]
async fn portfolio_and_leaderboard_survive_a_restart() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "snapshot-portfolio-{}-{}",
        std::process::id(),
        nonce()
    ));
    let mut cfg = config();
    cfg.data_dir = Some(dir.clone());
    let trader = Wallet::new(174, Source::Testnet);
    let t = start_with(cfg.clone()).await;
    // A round trip: flat afterwards, so the PnL (spread and fees) no longer moves with the price.
    for (buy, px) in [(true, "62000"), (false, "56000")] {
        let r = t
            .exchange(&trader.l1(order_action(vec![limit(0, buy, px, "0.01", "Ioc")])))
            .await;
        assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    }
    for _ in 0..2 {
        tick(&t, 20 * 60_000).await;
    }
    let before = t
        .info(json!({"type": "portfolio", "user": trader.address}))
        .await;
    let all = window(&before, "allTime");
    let pnl = last(all, "pnlHistory");
    let vlm = dec(&all["vlm"]);
    assert!(pnl < Decimal::ZERO, "{all}");
    assert!(vlm > Decimal::from(1000), "{all}");
    let board = t.get("/shadowbook/leaderboard").await;
    let row_before = perf(&board, &trader.address, "allTime").clone();
    // The samples taken so far (the last point is "now", added to each answer).
    let sampled: Vec<Value> = all["accountValueHistory"].as_array().unwrap().clone();
    let sampled = &sampled[..sampled.len() - 1];
    assert!(!sampled.is_empty(), "{all}");
    t.server.shutdown().await.unwrap();

    let t = start_with(cfg.clone()).await;
    tick(&t, 20 * 60_000).await;
    let after = t
        .info(json!({"type": "portfolio", "user": trader.address}))
        .await;
    let all = window(&after, "allTime");
    assert_eq!(last(all, "pnlHistory"), pnl, "{all}");
    assert_eq!(dec(&all["vlm"]), vlm, "{all}");
    assert_eq!(dec(&window(&after, "perpAllTime")["vlm"]), vlm);
    let values = all["accountValueHistory"].as_array().unwrap();
    assert!(values.len() > sampled.len(), "{all}");
    assert_eq!(&values[..sampled.len()], sampled, "the history continues");
    let board = t.get("/shadowbook/leaderboard").await;
    assert_eq!(perf(&board, &trader.address, "allTime"), &row_before);
    t.server.shutdown().await.unwrap();

    // An older snapshot, without the ledger and history: it loads, and they start again from
    // the restored account (no PnL, no volume yet).
    let path = dir.join("snapshot.json");
    let mut snap: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(snap.as_object_mut().unwrap().remove("portfolio").is_some());
    std::fs::write(&path, serde_json::to_vec(&snap).unwrap()).unwrap();
    let t = start_with(cfg).await;
    let fresh = t
        .info(json!({"type": "portfolio", "user": trader.address}))
        .await;
    let all = window(&fresh, "allTime");
    assert_eq!(last(all, "pnlHistory"), Decimal::ZERO, "{all}");
    assert_eq!(dec(&all["vlm"]), Decimal::ZERO, "{all}");
    t.server.shutdown().await.unwrap();
}

/// A trader with no perp activity, here HIP-4 outcome shares only: 100 USDC moved to spot (no
/// PnL), 100 shares bought at 0.51 (volume 51), settled at 1 less the 0.07 fee (volume 100).
/// The win shows on the leaderboard from the whole-account series, the perp series being 0. A
/// loss does not: like mainnet, the row follows the series with more PnL, here the perp 0.
#[test]
fn an_outcome_only_trader_ranks_on_the_whole_account_series() {
    use sb_server::portfolio::{Point, Sample, performances};
    let t0 = 1_795_215_807_265;
    let p = |value: i64, pnl: Decimal, vlm: i64| Point {
        value: Decimal::from(value),
        pnl,
        vlm: Decimal::from(vlm),
    };
    let perp = |value: i64| Point {
        value: Decimal::from(value),
        ..Point::default()
    };
    let samples = [
        Sample {
            t: t0,
            total: p(1000, Decimal::ZERO, 0),
            perp: perp(1000),
        },
        Sample {
            t: t0 + 15 * 60_000,
            total: p(999, Decimal::from(-1), 51),
            perp: perp(900),
        },
    ];
    let settled = |gain: Decimal| Sample {
        t: t0 + 30 * 60_000,
        total: Point {
            value: Decimal::from(1000) + gain,
            pnl: gain,
            vlm: Decimal::from(151),
        },
        perp: perp(900),
    };
    let won: Decimal = "48.93".parse().unwrap();
    for (name, pnl, roi, vlm) in performances(&[(&samples, settled(won))]) {
        assert_eq!(pnl, won, "{name}");
        // The capital at work stayed 1000 (value less PnL) throughout.
        assert_eq!(roi, "0.04893".parse::<Decimal>().unwrap(), "{name}");
        assert_eq!(vlm, Decimal::from(151), "{name}");
    }
    let lost: Decimal = "-51.07".parse().unwrap();
    for (name, pnl, roi, vlm) in performances(&[(&samples, settled(lost))]) {
        assert_eq!((pnl, roi), (Decimal::ZERO, Decimal::ZERO), "{name}");
        assert_eq!(vlm, Decimal::from(151), "{name}");
    }
}
