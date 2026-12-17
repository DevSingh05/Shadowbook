//! `candleSnapshot` and `fundingHistory` in a replay come from what the recording has released
//! to the engine, on the replay clock, in mainnet's shape.
mod common;

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use common::*;
use rust_decimal::Decimal;
use sb_core::{Level, MarketEvent};
use sb_feed::MarketCache;
use sb_feed::archive::{ArchiveConfig, ArchiveWriter};
use sb_server::{ReplayConfig, ReplayPace, ServerConfig};
use sb_types::Num;
use serde_json::{Value, json};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 3_600_000;

/// The trades of `fixtures/ws/BTC.all.jsonl` that reach the engine: every `trades` frame but the
/// first (the snapshot sent on subscribe, which is history from before the recording), once per
/// `(time, tid)`, as `(time, px, sz)`.
fn recorded_trades() -> Vec<(u64, Decimal, Decimal)> {
    let text = std::fs::read_to_string(repo().join("fixtures/ws/BTC.all.jsonl")).unwrap();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut snapshot = true;
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        if v["msg"]["channel"] != "trades" {
            continue;
        }
        if std::mem::take(&mut snapshot) {
            continue;
        }
        for t in v["msg"]["data"].as_array().unwrap() {
            let time = t["time"].as_u64().unwrap();
            if !seen.insert((time, t["tid"].as_u64().unwrap())) {
                continue;
            }
            let px = t["px"].as_str().unwrap().parse().unwrap();
            let sz = t["sz"].as_str().unwrap().parse().unwrap();
            out.push((time, px, sz));
        }
    }
    out.sort_by_key(|t| t.0);
    out
}

/// OHLCV by bucket, computed straight from the trades: (o, h, l, c, v, n).
fn by_hand(width: u64) -> BTreeMap<u64, (Decimal, Decimal, Decimal, Decimal, Decimal, u64)> {
    let mut out = BTreeMap::new();
    for (time, px, sz) in recorded_trades() {
        let e = out
            .entry(time - time % width)
            .or_insert((px, px, px, px, Decimal::ZERO, 0));
        e.1 = e.1.max(px);
        e.2 = e.2.min(px);
        e.3 = px;
        e.4 += sz;
        e.5 += 1;
    }
    out
}

fn candles_request(interval: &str, start: u64, end: Option<u64>) -> Value {
    let mut req = json!({"coin": "BTC", "interval": interval, "startTime": start});
    if let Some(end) = end {
        req["endTime"] = json!(end);
    }
    json!({"type": "candleSnapshot", "req": req})
}

/// Exchange time minus wall time: what a client's wall-clock times are moved by in a replay.
async fn replay_offset(t: &TestServer) -> i64 {
    let engine = t.get("/shadowbook/health").await["engine"]["timeMs"]
        .as_u64()
        .unwrap();
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    engine as i64 - wall as i64
}

/// The wall-clock time a client would send to mean exchange time `t`.
fn wall_for(t: u64, offset: i64) -> u64 {
    (t as i64 - offset) as u64
}

fn assert_matches_hand(candles: &Value, width: u64, interval: &str) {
    let want = by_hand(width);
    let got = candles.as_array().unwrap();
    assert_eq!(got.len(), want.len(), "{candles}");
    for (c, (open_time, (o, h, l, close, v, n))) in got.iter().zip(&want) {
        assert_eq!(c["t"], *open_time);
        assert_eq!(c["T"], open_time + width - 1);
        assert_eq!(c["s"], "BTC");
        assert_eq!(c["i"], interval);
        assert_eq!(c["o"], Num(*o).to_string(), "{c}");
        assert_eq!(c["h"], Num(*h).to_string(), "{c}");
        assert_eq!(c["l"], Num(*l).to_string(), "{c}");
        assert_eq!(c["c"], Num(*close).to_string(), "{c}");
        assert_eq!(c["v"], Num(*v).to_string(), "{c}");
        assert_eq!(c["n"], *n, "{c}");
    }
}

#[tokio::test]
async fn candles_are_built_from_the_replayed_trades() {
    let t = start().await;
    let trades = recorded_trades();
    assert!(trades.len() > 300, "{} trades", trades.len());

    // Every minute of the recording, against a computation from the fixture's own frames.
    let minutes = t.info(candles_request("1m", 0, None)).await;
    assert_matches_hand(&minutes, MINUTE, "1m");
    assert_shape(&minutes, "candleSnapshot.response.json");
    // Nothing dropped: the counts add up to every trade the engine saw.
    let n: u64 = minutes
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["n"].as_u64().unwrap())
        .sum();
    assert_eq!(n, trades.len() as u64);

    // The whole ~190 s recording is one hourly candle: a fold of the minutes, not a re-read.
    let hours = t.info(candles_request("1h", 0, None)).await;
    assert_eq!(hours.as_array().unwrap().len(), 1, "{hours}");
    assert_matches_hand(&hours, HOUR, "1h");
    assert_shape(&hours, "candleSnapshot.response.json");
    let five = t.info(candles_request("5m", 0, None)).await;
    assert_matches_hand(&five, 5 * MINUTE, "5m");
}

#[tokio::test]
async fn candle_times_are_on_the_replay_clock() {
    let t = start().await;
    let want = by_hand(MINUTE);
    let opens: Vec<u64> = want.keys().copied().collect();
    assert!(opens.len() >= 3, "{opens:?}");
    let offset = replay_offset(&t).await;
    // Mid-minute bounds, so the few ms the two clocks drift apart cannot move a bucket edge.
    let start = opens[1] + 30_000;
    let end = opens[2] + 30_000;
    let got = t
        .info(candles_request(
            "1m",
            wall_for(start, offset),
            Some(wall_for(end, offset)),
        ))
        .await;
    let times: Vec<u64> = got
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["t"].as_u64().unwrap())
        .collect();
    // The bucket containing the start is included, and so is the one containing the end.
    assert_eq!(times, vec![opens[1], opens[2]], "{got}");

    // A start inside the last minute and no end: the last (still forming) candle.
    let last = *opens.last().unwrap();
    let got = t
        .info(candles_request("1m", wall_for(last + 30_000, offset), None))
        .await;
    assert_eq!(got.as_array().unwrap().len(), 1, "{got}");
    assert_eq!(got[0]["t"], last);

    // A wall-clock window that ends before the recording began holds nothing. The end stays
    // 30 s clear of the first bucket: the two clocks drift a few ms apart, more on a slow runner.
    let got = t
        .info(candles_request(
            "1m",
            wall_for(opens[0] - HOUR, offset),
            Some(wall_for(opens[0] - 30_000, offset)),
        ))
        .await;
    assert_eq!(got, json!([]));

    // Mainnet's answers to the edge cases (info.md 4.5).
    let future = t.info(candles_request("1h", 1_999_999_999_999, None)).await;
    assert_eq!(future, json!([]));
    let (status, body) = t
        .post(
            "/info",
            &candles_request("1h", 1_795_215_640_435, Some(1_795_212_040_435)),
        )
        .await;
    assert_eq!((status, body), (500, Value::Null));
    let (status, body) = t
        .post(
            "/info",
            &json!({"type": "candleSnapshot", "req": {"coin": "NOPE", "interval": "1h", "startTime": 0}}),
        )
        .await;
    assert_eq!((status, body), (500, Value::Null));
    // A coin with no trades in the recording has no candles.
    let eth = t
        .info(json!({"type": "candleSnapshot", "req": {"coin": "ETH", "interval": "1h", "startTime": 0}}))
        .await;
    assert_eq!(eth, json!([]));
}

/// An hourly archive with three funding settlements an hour apart, as `shadowbook record`
/// writes them, plus books so the replay has a market.
fn funding_archive() -> (PathBuf, u64) {
    // Two tests build one each, in parallel: the clock alone can give both the same name.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-replay-funding-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let h0 = 1_795_212_000_000;
    let mut a = ArchiveWriter::open(ArchiveConfig::new(&root)).unwrap();
    let cache = MarketCache::new();
    let book = |time_ms| {
        let level = |px: &str| Level {
            px: px.parse().unwrap(),
            sz: Decimal::ONE,
            n: 1,
        };
        MarketEvent::Book {
            coin: "BTC".into(),
            time_ms,
            bids: vec![level("59000")],
            asks: vec![level("59001")],
        }
    };
    let funding = |time_ms, rate: &str| MarketEvent::FundingSettlement {
        coin: "BTC".into(),
        time_ms,
        rate: rate.parse().unwrap(),
        oracle_px: "59000.5".parse().unwrap(),
    };
    for event in [
        book(h0 + 1_000),
        funding(h0 + HOUR + 80, "-0.0000033078"),
        book(h0 + HOUR + 100),
        funding(h0 + 2 * HOUR + 28, "0.0000125"),
        book(h0 + 2 * HOUR + 100),
        funding(h0 + 3 * HOUR + 46, "0.000010739"),
        book(h0 + 3 * HOUR + 100),
    ] {
        a.push(event, &cache).unwrap();
    }
    let dir = a.dir().to_path_buf();
    a.finish().unwrap();
    (dir, h0)
}

#[tokio::test]
async fn funding_history_comes_from_the_recorded_settlements() {
    let (dir, h0) = funding_archive();
    let t = start_with(ServerConfig {
        replay: Some(ReplayConfig {
            recording: dir,
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(repo().join("fixtures/info")),
        }),
        ..config()
    })
    .await;
    let all = t
        .info(json!({"type": "fundingHistory", "coin": "BTC", "startTime": 0}))
        .await;
    assert_eq!(
        all,
        json!([
            {"coin": "BTC", "fundingRate": "-0.0000033078", "premium": "0.0", "time": h0 + HOUR + 80},
            {"coin": "BTC", "fundingRate": "0.0000125", "premium": "0.0", "time": h0 + 2 * HOUR + 28},
            {"coin": "BTC", "fundingRate": "0.000010739", "premium": "0.0", "time": h0 + 3 * HOUR + 46},
        ])
    );
    assert_shape(&all, "fundingHistory.response.json");
    // Key order as mainnet's.
    assert_eq!(
        all[0].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["coin", "fundingRate", "premium", "time"]
    );

    // Times are the client's wall clock moved onto the replay clock.
    let offset = replay_offset(&t).await;
    let window = t
        .info(json!({"type": "fundingHistory", "coin": "BTC",
            "startTime": wall_for(h0 + 2 * HOUR, offset),
            "endTime": wall_for(h0 + 2 * HOUR + 60_000, offset)}))
        .await;
    assert_eq!(window.as_array().unwrap().len(), 1, "{window}");
    assert_eq!(window[0]["time"], h0 + 2 * HOUR + 28);
    let from = t
        .info(json!({"type": "fundingHistory", "coin": "BTC",
            "startTime": wall_for(h0 + 2 * HOUR, offset)}))
        .await;
    assert_eq!(from.as_array().unwrap().len(), 2, "{from}");

    // Mainnet's answers to the edge cases (info.md 4.6).
    let reversed = t
        .info(json!({"type": "fundingHistory", "coin": "BTC",
            "startTime": 1_795_212_040_435u64, "endTime": 1_795_200_000_000u64}))
        .await;
    assert_eq!(reversed, json!([]));
    for coin in ["NOPE", "@107"] {
        let (status, body) = t
            .post(
                "/info",
                &json!({"type": "fundingHistory", "coin": coin, "startTime": 0}),
            )
            .await;
        assert_eq!((status, body), (500, Value::Null), "{coin}");
    }
}

/// `serve --replay DIR --from T --to T`: only the chosen stretch of a recording directory is
/// replayed, start inclusive and end exclusive.
#[tokio::test]
async fn a_time_range_of_a_recording_directory_replays_only_that_range() {
    let (dir, h0) = funding_archive();
    let t = start_with(ServerConfig {
        replay: Some(ReplayConfig {
            recording: dir,
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(repo().join("fixtures/info")),
        }),
        replay_from_ms: Some(h0 + HOUR + 100),
        replay_to_ms: Some(h0 + 3 * HOUR + 46),
        ..config()
    })
    .await;
    let rows = t
        .info(json!({"type": "fundingHistory", "coin": "BTC", "startTime": 0}))
        .await;
    assert_eq!(
        rows,
        json!([{"coin": "BTC", "fundingRate": "0.0000125", "premium": "0.0", "time": h0 + 2 * HOUR + 28}]),
        "the settlements at the range's edges are outside it"
    );
    let book = t.info(json!({"type": "l2Book", "coin": "BTC"})).await;
    assert_eq!(book["time"], h0 + 2 * HOUR + 100, "{book}");
}

#[tokio::test]
async fn a_recording_without_settlements_has_no_funding_history() {
    // The websocket recordings carry no funding: an empty history, not a capture from another
    // moment.
    let t = start().await;
    let rows = t
        .info(json!({"type": "fundingHistory", "coin": "BTC", "startTime": 0}))
        .await;
    assert_eq!(rows, json!([]));
}
