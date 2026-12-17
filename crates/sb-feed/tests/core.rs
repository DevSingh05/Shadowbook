//! Unit-level checks of the book and of the ordering rules, driven with hand-written frames.

use rust_decimal::Decimal;
use sb_core::MarketEvent;
use sb_feed::book::{BookState, DiffError};
use sb_feed::cache::MarketCache;
use sb_feed::config::CoreConfig;
use sb_feed::core::{FeedCore, Signal};
use serde_json::{Value, json};

fn d(s: &str) -> Decimal {
    s.parse().expect("decimal")
}

fn snapshot(coin: &str, time: u64) -> Value {
    let bids: Vec<Value> = (0..3)
        .map(|i| json!({"px": format!("{}.0", 100 - i), "sz": "1.0", "n": 2}))
        .collect();
    let asks: Vec<Value> = (0..3)
        .map(|i| json!({"px": format!("{}.0", 101 + i), "sz": "1.0", "n": 2}))
        .collect();
    json!({"coin": coin, "time": time, "levels": [bids, asks]})
}

fn book() -> BookState {
    BookState::from_snapshot(&serde_json::from_value(snapshot("X", 1000)).expect("book"))
}

fn diff(v: Value) -> sb_types::ws::L2Diff {
    serde_json::from_value(v).expect("diff")
}

#[test]
fn diff_removes_by_previous_index_then_upserts_by_price() {
    let mut b = book();
    // Remove the best bid (index 0 of the previous book), resize 99.0, add 97.0 and a new ask.
    b.apply(&diff(json!({"c": "X", "t": 1100,
        "l": [[{"p": "99.0", "s": "5.0"}, {"p": "97.0", "s": "2.0"}], [{"p": "100.5", "s": "0.3"}]],
        "r": [[0], []]})))
        .expect("applies");
    assert_eq!(b.time, 1100);
    let px = |v: &[sb_core::Level]| v.iter().map(|l| (l.px, l.sz, l.n)).collect::<Vec<_>>();
    assert_eq!(
        px(&b.bids),
        [
            (d("99.0"), d("5.0"), 0),
            (d("98.0"), d("1.0"), 2),
            (d("97.0"), d("2.0"), 0)
        ]
    );
    assert_eq!(px(&b.asks)[0], (d("100.5"), d("0.3"), 0));
    assert_eq!(b.asks.len(), 4);
    // An overwrite with the same size keeps the known order count.
    b.apply(&diff(
        json!({"c": "X", "t": 1200, "l": [[{"p": "98.0", "s": "1.0"}], []], "r": [[], []]}),
    ))
    .expect("applies");
    assert_eq!(b.bids[1].n, 2);
    // Zero size is read as a removal.
    b.apply(&diff(
        json!({"c": "X", "t": 1300, "l": [[{"p": "98.0", "s": "0.0"}], []], "r": [[], []]}),
    ))
    .expect("applies");
    assert_eq!(b.bids.len(), 2);
    let wire = b.to_l2_book();
    assert!(b.matches(&wire, 20));
    assert_eq!(
        serde_json::to_value(&wire).expect("json")["levels"][0][0]["px"],
        "99.0"
    );
}

#[test]
fn diffs_that_do_not_apply_leave_the_book_untouched() {
    let cases = [
        (
            json!({"c": "X", "t": 1100, "l": [[], []], "r": [[3], []]}),
            "out of range",
        ),
        (
            json!({"c": "X", "t": 1100, "l": [[{"p": "101.0", "s": "1.0"}], []], "r": [[], []]}),
            "crossed",
        ),
        (
            json!({"c": "X", "t": 1100, "l": [[], [{"p": "102.0", "s": "-1.0"}]], "r": [[], []]}),
            "negative",
        ),
        (
            json!({"c": "Y", "t": 1100, "l": [[], []], "r": [[], []]}),
            "is for Y",
        ),
    ];
    for (bad, what) in cases {
        let mut b = book();
        let err = b.apply(&diff(bad)).expect_err(what);
        assert!(err.to_string().contains(what), "{err}");
        assert_eq!(b, book());
    }
    let mut b = book();
    let many: Vec<Value> = (0..30)
        .map(|i| json!({"p": format!("{}.0", 50 - i), "s": "1.0"}))
        .collect();
    let err = b
        .apply(&diff(
            json!({"c": "X", "t": 1100, "l": [many, []], "r": [[], []]}),
        ))
        .expect_err("too many");
    assert!(matches!(err, DiffError::TooManyLevels { side: 0, len: 33 }));
}

fn core() -> FeedCore {
    FeedCore::new(
        CoreConfig {
            reorder_delay_ms: 100,
            clock_interval_ms: 1_000_000,
            ..CoreConfig::default()
        },
        MarketCache::new(),
    )
}

fn bbo(time: u64) -> Value {
    json!({"channel": "bbo", "data": {"coin": "X", "time": time, "bbo": [{"px": "100.0", "sz": "1.0", "n": 1}, null]}})
}

fn trades(rows: &[(u64, u64)]) -> Value {
    let data: Vec<Value> = rows
        .iter()
        .map(|(time, tid)| json!({"coin": "X", "side": "B", "px": "100.0", "sz": "1.0", "time": time, "hash": "0x00", "tid": tid, "users": ["0x01", "0x02"]}))
        .collect();
    json!({"channel": "trades", "data": data})
}

fn kinds(events: &[MarketEvent]) -> Vec<(&'static str, u64)> {
    events
        .iter()
        .map(|e| {
            let k = match e {
                MarketEvent::Trade { .. } => "trade",
                MarketEvent::Bbo { .. } => "bbo",
                MarketEvent::Book { .. } => "book",
                MarketEvent::Gap { .. } => "gap",
                MarketEvent::Clock { .. } => "clock",
                _ => "other",
            };
            (k, e.time_ms())
        })
        .collect()
}

#[test]
fn one_block_is_released_as_trades_then_bbo_then_book() {
    let mut c = core();
    // Arrival order within the hold: book, bbo, trades, and an older bbo last of all.
    c.on_value(
        5000,
        json!({"channel": "l2", "data": {"s": snapshot("X", 4000)}}),
    );
    c.on_value(5001, trades(&[(3000, 1)])); // on-subscribe snapshot: not replayed
    c.on_value(5010, json!({"channel": "l2", "data": {"u": {"c": "X", "t": 4500, "l": [[{"p": "100.0", "s": "9.0"}], []], "r": [[], []]}}}));
    c.on_value(5020, bbo(4500));
    c.on_value(5030, trades(&[(4500, 2), (4500, 3)]));
    c.on_value(5040, bbo(4400));
    assert!(
        c.poll(5099).is_empty(),
        "nothing is released before the hold has passed"
    );
    let mut out = c.poll(5100);
    out.extend(c.poll(5200));
    assert_eq!(
        kinds(&out),
        [
            ("book", 4000),
            ("bbo", 4400),
            ("trade", 4500),
            ("trade", 4500),
            ("bbo", 4500),
            ("book", 4500)
        ]
    );
    // A null side of the bbo comes through as None.
    assert!(matches!(
        &out[1],
        MarketEvent::Bbo {
            bid: Some(_),
            ask: None,
            ..
        }
    ));
}

#[test]
fn frames_later_than_the_hold_never_break_time_order() {
    let mut c = core();
    c.on_value(5000, trades(&[(3000, 1)]));
    c.on_value(5000, bbo(4500));
    assert_eq!(kinds(&c.poll(5100)), [("bbo", 4500)]);
    // A stale top of book is dropped; a late trade is kept and stamped with the last time out.
    c.on_value(5200, bbo(4400));
    c.on_value(5200, trades(&[(4450, 2)]));
    let out = c.poll(5300);
    assert_eq!(kinds(&out), [("trade", 4500)]);
    assert!(matches!(&out[0], MarketEvent::Trade { tid: 2, .. }));
    assert_eq!(
        (c.stats().late_states_dropped, c.stats().late_retimed),
        (1, 1)
    );
    // A duplicate streamed trade is not emitted twice.
    c.on_value(5400, trades(&[(4450, 2), (4600, 4)]));
    assert_eq!(kinds(&c.flush()), [("trade", 4600)]);
    assert_eq!(c.stats().duplicate_trades, 1);
}

#[test]
fn reconnect_backfill_reports_trades_it_cannot_prove_complete() {
    let mut c = core();
    c.on_value(5000, trades(&[(3000, 1)]));
    c.on_value(5010, trades(&[(4000, 2)]));
    c.flush();
    let gap = c.on_disconnected(6000, "socket closed");
    assert!(matches!(
        gap.as_slice(),
        [MarketEvent::Gap {
            coin: None,
            time_ms: 4000,
            ..
        }]
    ));

    // The new snapshot overlaps what we had: only the unseen trades come out, no extra gap.
    c.on_value(7000, trades(&[(4000, 2), (6500, 3), (6600, 4)]));
    assert_eq!(kinds(&c.flush()), [("trade", 6500), ("trade", 6600)]);
    assert_eq!(c.stats().backfilled_trades, 2);

    // Next time the 30-trade window has no overlap: trades in between may be lost for good.
    c.on_disconnected(8000, "socket closed");
    let window: Vec<(u64, u64)> = (0..30).map(|i| (9000 + i, 100 + i)).collect();
    c.on_value(9500, trades(&window));
    let out = c.flush();
    assert_eq!(out.len(), 31);
    let MarketEvent::Gap {
        coin: Some(coin),
        reason,
        time_ms,
    } = &out[0]
    else {
        panic!("expected a gap first: {:?}", out[0])
    };
    assert_eq!((coin.as_str(), *time_ms), ("X", 9000));
    assert!(reason.contains("between 6600 and 9000"), "{reason}");
}

#[test]
fn clock_is_conservative_and_time_never_runs_backwards() {
    let cfg = CoreConfig {
        reorder_delay_ms: 100,
        clock_interval_ms: 200,
        clock_margin_ms: 300,
        assumed_lag_ms: 500,
        ..CoreConfig::default()
    };
    let mut c = FeedCore::new(cfg, MarketCache::new());
    // Nothing seen yet: the clock runs at local time minus the assumed lag and the margin.
    assert!(c.poll(10_000).is_empty());
    assert_eq!(kinds(&c.poll(10_200)), [("clock", 9_400)]);
    // A streamed frame 250 ms old sets the measured lag.
    c.on_value(10_300, trades(&[(1, 1)]));
    c.on_value(10_300, bbo(10_050));
    assert_eq!(kinds(&c.poll(10_400)), [("bbo", 10_050)]);
    // A clock that would not move time forward is not emitted.
    assert!(c.poll(10_600).is_empty()); // 10_600 - 250 - 300 = 10_050, already out
    assert_eq!(kinds(&c.poll(10_800)), [("clock", 10_250)]);
    // A frame from before an emitted clock (a stall longer than the margin) is stamped up to
    // it, so time never runs backwards; the frame after it keeps its own time.
    c.on_value(10_810, bbo(10_200));
    c.on_value(10_811, bbo(10_300));
    assert_eq!(kinds(&c.poll(10_911)), [("bbo", 10_250), ("bbo", 10_300)]);
    assert_eq!(c.stats().clock_retimed, 1);
    // The stall raised the measured lag (610 ms), so the clock now keeps a larger distance.
    assert_eq!(kinds(&c.poll(11_300)), [("clock", 10_390)]);
}

#[test]
fn asset_ctx_is_stamped_with_the_coins_latest_exchange_time() {
    let mut c = core();
    let ctx = json!({"channel": "activeAssetCtx", "data": {"coin": "X", "ctx": {
        "funding": "0.0000125", "openInterest": "38095.1197", "prevDayPx": "62142.0", "dayNtlVlm": "1.0",
        "premium": null, "oraclePx": "59182.0", "markPx": "59154.0", "midPx": null, "impactPxs": null, "dayBaseVlm": "1.0"}}});
    c.on_value(5000, ctx.clone());
    assert!(
        c.flush().is_empty(),
        "no exchange time known yet: cached only"
    );
    assert_eq!(
        c.cache().ctx("X").expect("cached").oracle_px.get(),
        d("59182.0")
    );
    c.on_value(5100, bbo(4800));
    c.on_value(5200, ctx);
    let out = c.flush();
    assert_eq!(out.len(), 2);
    let MarketEvent::AssetCtx {
        time_ms,
        mark_px,
        oracle_px,
        mid_px,
        funding,
        open_interest,
        ..
    } = &out[1]
    else {
        panic!("{:?}", out[1])
    };
    assert_eq!(
        (*time_ms, *mark_px, *oracle_px, *mid_px),
        (4800, d("59154.0"), d("59182.0"), None)
    );
    assert_eq!(
        (*funding, *open_interest),
        (d("0.0000125"), d("38095.1197"))
    );

    // Funding settlements keep their time unless later events of the coin are already out.
    c.on_funding(5300, "X", 3_600_000, d("0.0000125"), d("59168.7"));
    c.on_funding(5300, "Y", 3_600_000, d("-0.001"), d("2.5"));
    let out = c.poll(5300);
    assert!(
        matches!(&out[0], MarketEvent::FundingSettlement { coin, time_ms: 3_600_000, .. } if coin == "X" || coin == "Y")
    );
    assert_eq!(out.len(), 2);
}

#[test]
fn garbage_frames_are_counted_not_fatal() {
    let mut c = core();
    assert!(c.on_frame(1, "not json").is_empty());
    assert!(
        c.on_frame(2, r#"{"channel":"somethingNew","data":{"x":1}}"#)
            .is_empty()
    );
    assert_eq!(c.on_frame(3, r#"{"channel":"pong"}"#), [Signal::Pong]);
    assert_eq!(
        c.on_frame(4, r#"{"channel":"error","data":"Already subscribed: {}"}"#),
        [Signal::UpstreamError("Already subscribed: {}".into())]
    );
    assert_eq!(c.stats().unparsed_frames, 2);
    // An l2 frame that cannot be read puts every synced book in doubt.
    c.on_value(
        10,
        json!({"channel": "l2", "data": {"s": snapshot("X", 5)}}),
    );
    let signals = c.on_frame(11, r#"{"channel":"l2","data":{"u":{"c":"X","t":"soon"}}}"#);
    assert!(matches!(signals.as_slice(), [Signal::ResyncBook { coin, .. }] if coin == "X"));
    assert!(!c.is_in_sync("X") && c.cache().book("X").is_none());
}

#[test]
fn random_book_actions_agree_with_the_model_and_engine() {
    let mut c = core();
    c.add_coin("X", 0);
    let (mut synced, mut resyncing, mut gap) = (false, false, true);
    let mut seed = 42u32;
    let mut now = 0;
    for step in 0..5000 {
        now += 1;
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let mut events = vec![];
        match seed >> 29 {
            0 | 1 => {
                c.on_value(now, json!({"channel":"l2","data":{"s":snapshot("X",now)}}));
                (synced, resyncing) = (true, false);
            }
            i @ (2 | 3) => {
                let remove = if i == 2 { vec![99] } else { vec![] };
                c.on_value(now, json!({"channel":"l2","data":{"u":{"c":"X","t":now,"l":[[],[]],"r":[remove,[]]}}}));
                if synced && i == 2 {
                    (synced, resyncing) = (false, true);
                }
            }
            4 => {
                c.on_value(now, json!({"channel":"l2Book","data":snapshot("X",now)}));
                if resyncing {
                    (synced, resyncing) = (true, false);
                }
            }
            5 => {
                events = c.on_disconnected(now, "test");
                (synced, resyncing) = (false, false);
            }
            6 => {
                now += 10000;
                c.check_stale(now);
                (synced, resyncing) = (false, false);
            }
            _ => {
                // Keep the stream alive while a snapshot request times out.
                now += 5000;
                c.on_value(now, bbo(now));
                let signals = c.check_stale(now);
                assert_eq!(
                    signals
                        .iter()
                        .any(|s| matches!(s, Signal::ResyncBook { .. })),
                    resyncing
                );
            }
        }
        events.extend(c.flush());
        for event in events {
            match event {
                MarketEvent::Gap { .. } => gap = true,
                MarketEvent::Book { .. } => gap = false,
                _ => {}
            }
        }
        assert_eq!(c.is_in_sync("X"), synced, "step {step}");
        assert_eq!(c.cache().book("X").is_some(), synced, "step {step}");
        assert_eq!(gap, !synced, "engine at step {step}");
    }
}

/// Hyperliquid runs a block's cancels before its takers, whatever order `order_book_server`
/// lists them in: a cancel of an order resting ahead must reach the engine before the trade.
#[test]
fn l4_block_sends_cancels_before_trades() {
    let mut c = core();
    c.add_coin("X", 0);
    let user = "0x0000000000000000000000000000000000000001";
    let o = |oid: u64| json!({"user": user, "coin": "X", "side": "B", "limitPx": "100.0", "sz": "1.0", "oid": oid, "timestamp": 1000, "triggerCondition": "N/A", "isTrigger": false, "triggerPx": "0.0", "isPositionTpsl": false, "reduceOnly": false, "orderType": "Limit", "tif": "Alo", "cloid": null});
    c.on_value(
        0,
        json!({"channel": "l4Book", "data": {"Snapshot": {"coin": "X", "time": 1000, "height": 1, "levels": [[o(1), o(2)], []]}}}),
    );
    let status = |s: &str, oid: u64| json!({"time": "2025-12-01T00:00:00.000", "user": user, "status": s, "order": {"coin": "X", "side": "B", "limitPx": "100.0", "sz": "0", "oid": oid, "timestamp": 1000}});
    let diff = |oid: u64, raw: Value| json!({"user": user, "oid": oid, "px": "100.0", "coin": "X", "raw_book_diff": raw});
    // Listed fill first, cancel second: the order the node happens to write them in.
    c.on_value(
        10,
        json!({"channel": "l4Book", "data": {"Updates": {"time": 1100, "height": 2,
            "order_statuses": [status("filled", 2), status("canceled", 1)],
            "book_diffs": [diff(2, json!("remove")), diff(1, json!("remove"))]}}}),
    );
    let events = c.flush();
    let kinds: Vec<String> = events
        .iter()
        .filter(|e| e.time_ms() == 1100)
        .map(|e| match e {
            MarketEvent::OrderDiffs { diffs, .. } => {
                format!("diffs{:?}", diffs.iter().map(|d| d.oid).collect::<Vec<_>>())
            }
            MarketEvent::Trade { sz, .. } => format!("trade {sz}"),
            MarketEvent::Bbo { .. } => "bbo".into(),
            MarketEvent::Book { .. } => "book".into(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        ["diffs[1]", "trade 1.0", "bbo", "diffs[2]", "book"],
        "{events:?}"
    );
}

/// A quiet spot or outcome book sends no book, bbo or trade frame for 20 s at a time on mainnet
/// (`#114920`, 2026-12-17: l2Book frames 18 s apart), while `activeSpotAssetCtx` arrives about
/// every second. That frame keeps the cached coin fresh, so orders on it are not refused as
/// stale.
#[test]
fn a_spot_ctx_frame_keeps_a_quiet_coin_fresh() {
    let mut c = core();
    c.on_value(1000, bbo(900));
    assert_eq!(c.cache().coin("X").expect("cached").updated_local_ms, 1000);
    let ctx = json!({"channel": "activeSpotAssetCtx", "data": {"coin": "X", "ctx": {
        "prevDayPx": "0.09219", "dayNtlVlm": "6579.14179", "markPx": "0.090725",
        "midPx": "0.09095", "circulatingSupply": "24388.0", "coin": "X",
        "totalSupply": "184467440737095.53125", "dayBaseVlm": "72206.0"}}});
    c.on_value(15_000, ctx);
    assert_eq!(
        c.cache().coin("X").expect("cached").updated_local_ms,
        15_000
    );
}
