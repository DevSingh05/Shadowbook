//! With an order-level feed the queue ahead of a paper order is counted, not estimated (#48).
mod common;
use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{BookOrder, MarketEvent, OrderChange, OrderDiff, Side};
use sb_engine::*;

const PX: Decimal = dec!(59118);

fn order(oid: u64, px: Decimal, sz: Decimal) -> BookOrder {
    BookOrder { oid, px, sz }
}

fn diffs(t: u64, diffs: Vec<OrderDiff>) -> MarketEvent {
    MarketEvent::OrderDiffs {
        coin: BTC.into(),
        time_ms: t,
        diffs,
    }
}

fn new(oid: u64, sz: Decimal, before: Option<u64>) -> OrderDiff {
    OrderDiff {
        oid,
        side: Side::Bid,
        px: PX,
        change: OrderChange::New {
            sz,
            insert_before: before,
        },
    }
}

fn cut(oid: u64, to: Decimal, filled: bool) -> OrderDiff {
    OrderDiff {
        oid,
        side: Side::Bid,
        px: PX,
        change: OrderChange::Reduce { new_sz: to, filled },
    }
}

/// The harness book (bids 59118 x 1.0, 59117 x 2.0) as real orders, and a paper bid of 1 at the
/// touch behind orders 1 and 2.
fn setup() -> (H, u64) {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.ev(MarketEvent::OrderBook {
        coin: BTC.into(),
        time_ms: 1000,
        bids: vec![
            order(1, PX, dec!(0.4)),
            order(2, PX, dec!(0.6)),
            order(3, dec!(59117), dec!(2.0)),
        ],
        asks: vec![order(10, dec!(59119), dec!(0.5))],
    });
    let oid = h.resting(A, limit(BTC, Side::Bid, PX, dec!(1), Tif::Gtc));
    (h, oid)
}

fn queue(h: &H) -> QueueState {
    h.e.open_orders(A)[0].queue.clone().expect("queue")
}

#[test]
fn the_queue_ahead_is_the_real_orders_ahead() {
    let (mut h, _) = setup();
    let q = queue(&h);
    assert!(q.is_exact());
    assert_eq!(q.ahead, Some(dec!(1.0)));

    // Orders joining later queue behind, even through a book sample that shows the level grow;
    // a priority insert in front of an order that is ahead goes ahead.
    h.ev(diffs(
        1100,
        vec![new(4, dec!(5), None), new(5, dec!(0.25), Some(2))],
    ));
    h.ev(book(
        BTC,
        1100,
        &[(PX, dec!(6.25))],
        &[(dec!(59119), dec!(0.5))],
    ));
    assert_eq!(queue(&h).ahead, Some(dec!(1.25)));

    // A cancel ahead removes exactly its size; the estimator would only guess how much of the
    // shrinkage was ahead.
    h.ev(diffs(1200, vec![cut(2, Decimal::ZERO, false)]));
    let q = queue(&h);
    assert_eq!(
        (q.ahead, q.ahead_lo, q.ahead_hi),
        (Some(dec!(0.65)), dec!(0.65), Some(dec!(0.65)))
    );
    assert_eq!(q.source, QueueSource::Observed);
}

#[test]
fn a_trade_fills_the_paper_order_only_past_the_real_queue() {
    let (mut h, oid) = setup();
    // 1.5 sells at the price: 1.0 fills the two orders ahead, the next 0.5 would have reached us.
    let fx = h.ev(trade(BTC, 1300, PX, dec!(1.5), Side::Ask));
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].sz, dec!(0.5));
    // The diffs of the same block then show the real orders ahead gone.
    h.ev(diffs(
        1300,
        vec![cut(1, Decimal::ZERO, true), cut(2, Decimal::ZERO, true)],
    ));
    assert_eq!(queue(&h).ahead, Some(Decimal::ZERO));
    // Nothing ahead any more: the next print at the price fills the rest.
    let rest = fills_of(&h.ev(trade(BTC, 1400, PX, dec!(2), Side::Ask)));
    assert_eq!(rest.iter().map(|f| f.sz).sum::<Decimal>(), dec!(0.5));
    assert_eq!(h.status(A, oid), OrderStatus::Filled);
}

#[test]
fn a_gap_falls_back_to_the_estimate_and_later_orders_estimate_too() {
    let (mut h, _) = setup();
    h.ev(MarketEvent::Gap {
        coin: Some(BTC.into()),
        time_ms: 1500,
        reason: "test".into(),
    });
    assert!(!queue(&h).is_exact());
    // Without an order-level snapshot after the gap, a new order is estimated from the book.
    h.ev(book(
        BTC,
        1600,
        &[(PX, dec!(3))],
        &[(dec!(59119), dec!(0.5))],
    ));
    h.resting(A, limit(BTC, Side::Bid, dec!(59117), dec!(1), Tif::Gtc));
    assert!(
        h.e.open_orders(A)
            .iter()
            .all(|o| !o.queue.as_ref().unwrap().is_exact())
    );
}

#[test]
fn engines_without_order_level_data_serialize_as_before() {
    let h = H::new();
    let json = serde_json::to_string(&h.e).unwrap();
    assert!(
        !json.contains("\"l4\""),
        "no new key in snapshots of ordinary runs"
    );
}
