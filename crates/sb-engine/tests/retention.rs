//! Issue #32: per-account history is bounded, pruned deterministically, and snapshots still
//! round-trip and load from the older shape.

mod common;

use common::*;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

const HOUR: u64 = 3_600_000;

fn small() -> Retention {
    Retention {
        history_rows: 40,
        fills: 24,
        funding: 16,
        volume_days: 3,
    }
}

fn cloid(i: u64) -> String {
    format!("0x{i:032x}")
}

/// One hour of a busy account: a resting order with a cloid that is cancelled, a rejected
/// post-only order, an IOC buy and an IOC sell that both fill, and a funding settlement on the
/// long position it keeps.
fn hour(h: &mut H, i: u64) {
    let t = 10_000 + i * HOUR;
    h.ev(book(
        BTC,
        t,
        &[(dec!(59118), dec!(5)), (dec!(59117), dec!(5))],
        &[(dec!(59119), dec!(5)), (dec!(59120), dec!(5))],
    ));
    let mut rest = limit(BTC, Side::Bid, dec!(59000), dec!(0.001), Tif::Gtc);
    rest.cloid = Some(cloid(i));
    let PlaceStatus::Resting { oid, .. } = h.place(A, rest).0 else {
        panic!("rests");
    };
    h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(BTC.into(), oid)],
        },
    );
    h.err(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.001), Tif::Alo));
    h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.002), Tif::Ioc));
    h.place(A, limit(BTC, Side::Ask, dec!(59118), dec!(0.001), Tif::Ioc));
    h.ev(MarketEvent::FundingSettlement {
        coin: BTC.into(),
        time_ms: t + HOUR / 2,
        rate: dec!(0.0000125),
        oracle_px: dec!(59149.6),
    });
    h.fx.clear();
}

fn orders_kept(e: &Engine) -> usize {
    let v = serde_json::to_value(e).expect("state");
    v["orders"].as_object().map_or(0, |o| o.len())
}

#[test]
fn a_long_session_stays_bounded() {
    let r = small();
    let mut h = H::with(EngineConfig {
        retention: r.clone(),
        ..EngineConfig::default()
    });
    h.open(A, dec!(1000000));
    let first = match h
        .place(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.001), Tif::Gtc))
        .0
    {
        PlaceStatus::Resting { oid, .. } => oid,
        other => panic!("{other:?}"),
    };
    let slack = |cap: usize| cap + cap / 8;
    let n = 600;
    let mut size_at_half = 0;
    for i in 0..n {
        hour(&mut h, i);
        let a = h.e.account(A).expect("account");
        assert!(
            a.history.len() <= slack(r.history_rows),
            "{}",
            a.history.len()
        );
        assert!(a.fills.len() <= slack(r.fills), "{}", a.fills.len());
        assert!(a.funding.len() <= slack(r.funding), "{}", a.funding.len());
        assert!(a.daily_vlm.len() <= r.volume_days as usize);
        assert!(a.cloids.len() <= slack(r.history_rows));
        if i == n / 2 {
            size_at_half = serde_json::to_string(&h.e).expect("state").len();
        }
    }
    // The whole state stops growing: the second half of the session adds nothing.
    let size = serde_json::to_string(&h.e).expect("state").len();
    assert!(
        size <= size_at_half + size_at_half / 20,
        "{size_at_half} -> {size}"
    );
    // Closed orders are forgotten with their last history row; each hour closes 4 orders.
    assert!(orders_kept(&h.e) <= slack(r.history_rows) + 1);

    // Reads see exactly the newest `cap` rows.
    assert_eq!(h.e.historical_orders(A, usize::MAX).len(), r.history_rows);
    assert_eq!(h.e.fills(A, usize::MAX).len(), r.fills);
    assert_eq!(h.e.fills_by_time(A, 0, None, usize::MAX).len(), r.fills);
    assert_eq!(h.e.funding_history(A, 0, None, usize::MAX).len(), r.funding);
    let newest_fill = h.e.fills(A, 1)[0].time;
    assert_eq!(newest_fill, 10_000 + (n - 1) * HOUR);

    // Open orders and positions are never pruned.
    assert_eq!(h.e.open_orders(A).len(), 1);
    assert!(h.e.order_status(A, &OrderRef::Oid(first)).is_some());
    let p = &h.e.clearinghouse_state(A).asset_positions[0];
    assert_eq!(p.szi, dec!(0.001) * rust_decimal::Decimal::from(n));
    // An old closed order and its cloid are gone; a recent one is still known.
    assert!(h.e.order_status(A, &OrderRef::Cloid(cloid(0))).is_none());
    assert!(h.e.order_status(A, &OrderRef::Oid(first + 1)).is_none());
    let recent =
        h.e.order_status(A, &OrderRef::Cloid(cloid(n - 1)))
            .expect("recent order");
    assert_eq!(recent.status, OrderStatus::Canceled);
}

#[test]
fn pruning_is_deterministic_and_snapshots_round_trip() {
    let run = |from: Option<Engine>, start: u64, end: u64| {
        let mut h = match from {
            Some(e) => H {
                e,
                req: 1000 * start,
                fx: Vec::new(),
            },
            None => {
                let mut h = H::with(EngineConfig {
                    retention: small(),
                    ..EngineConfig::default()
                });
                h.open(A, dec!(1000000));
                h
            }
        };
        for i in start..end {
            hour(&mut h, i);
        }
        h.e
    };
    // Pruning has already happened by hour 120; a snapshot taken there round-trips exactly.
    let mid = run(None, 0, 120);
    let json = serde_json::to_string(&mid).expect("snapshot");
    let back: Engine = serde_json::from_str(&json).expect("load");
    assert_eq!(back, mid);
    // A restored engine and one that never stopped end in the same state.
    let restored = run(Some(back), 120, 240);
    let straight = run(None, 0, 240);
    assert_eq!(
        serde_json::to_string(&restored).expect("a"),
        serde_json::to_string(&straight).expect("b")
    );
}

#[test]
fn older_snapshots_load_with_default_retention_and_no_per_coin_queue() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.place(A, limit(BTC, Side::Bid, dec!(59117), dec!(0.01), Tif::Gtc));
    let mut v = serde_json::to_value(&h.e).expect("state");
    // The shape written before issues #32 and #39.
    let cfg = v["config"].as_object_mut().expect("config");
    cfg.remove("retention");
    cfg.remove("queue");
    for o in v["orders"].as_object_mut().expect("orders").values_mut() {
        if let Some(q) = o["queue"].as_object_mut() {
            q.remove("level_n");
        }
    }
    let e: Engine = serde_json::from_value(v).expect("old snapshot loads");
    let back = serde_json::to_value(&e).expect("state");
    assert_eq!(back["config"]["retention"]["history_rows"], 2000);
    assert_eq!(back["config"]["retention"]["fills"], 10000);
    assert_eq!(back["config"]["queue"], serde_json::json!({}));
    assert_eq!(e.open_orders(A).len(), 1);
}

#[test]
fn default_caps_cover_hyperliquids_own_limits() {
    // historicalOrders returns at most 2000 rows; userFillsByTime reaches the 10000 most recent
    // fills (docs/spec/info.md 5.6-5.8); userFees shows 15 days.
    let r = Retention::default();
    assert!(r.history_rows >= 2000);
    assert!(r.fills >= 10000);
    assert!(r.funding >= 500);
    assert!(r.volume_days >= 15);
}
