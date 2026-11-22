//! Commands under the latency model (issue #14): a cancel queued behind a fill, and the
//! address-based rate limit (trading-rules 13.2).

mod common;

use common::*;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

const A: &str = "0xa";

fn cancel(oid: Oid) -> Command {
    Command::Cancel {
        cancels: vec![(BTC.into(), oid)],
    }
}

fn leverage() -> Command {
    Command::UpdateLeverage {
        coin: BTC.into(),
        is_cross: true,
        leverage: 10,
    }
}

#[test]
fn a_cancel_still_in_flight_loses_to_a_fill() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // Rests behind 1.0 at the best bid.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.01), Tif::Gtc));
    // The bot cancels at 1100; with 500 ms of modelled latency the cancel lands at 1600.
    let s = h.sub(A, 1600, cancel(oid));
    h.e.submit(s);
    // At 1300 a seller takes the whole level and more: the queue ahead is gone and the order fills.
    let fx = h.ev(trade(BTC, 1300, dec!(59118), dec!(1.5), Side::Ask));
    assert_eq!(fills_of(&fx).len(), 1, "{fx:?}");
    assert_eq!(h.status(A, oid), OrderStatus::Filled);
    assert_eq!(h.e.pending_commands(), 1, "the cancel has not landed yet");
    // The cancel lands after the fill and finds nothing to cancel.
    let fx = h.ev(MarketEvent::Clock { time_ms: 1600 });
    match outcome_of(&fx) {
        CommandOutcome::Cancel(s) => assert_eq!(
            s,
            vec![CancelStatus::Error(
                "Order was never placed, already canceled, or filled. asset=0".into()
            )]
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_cancel_that_lands_first_wins() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.01), Tif::Gtc));
    let s = h.sub(A, 1200, cancel(oid));
    h.e.submit(s);
    // The same trade, now after the cancel's arrival: the cancel is applied before it.
    let fx = h.ev(trade(BTC, 1300, dec!(59118), dec!(1.5), Side::Ask));
    assert!(fills_of(&fx).is_empty(), "{fx:?}");
    assert_eq!(
        outcome_of(&fx),
        CommandOutcome::Cancel(vec![CancelStatus::Success])
    );
    assert_eq!(h.status(A, oid), OrderStatus::Canceled);
}

/// Spends `n` requests of `A`'s allowance at time `t`.
fn spend(h: &mut H, n: usize, t: u64) -> CommandOutcome {
    let orders = (0..n)
        .map(|_| limit(BTC, Side::Bid, dec!(50000), dec!(0.001), Tif::Gtc))
        .collect::<Vec<_>>();
    let s = h.sub(
        A,
        t,
        Command::Order {
            orders,
            grouping: Grouping::Na,
            builder: None,
        },
    );
    outcome_of(&h.e.execute(s))
}

fn too_many(used: u64, cap: u64) -> CommandOutcome {
    CommandOutcome::Error(format!(
        "Too many cumulative requests sent ({used} > {cap}) for cumulative volume traded $0.00. \
         Place taker orders to free up 1 request per USDC traded."
    ))
}

#[test]
fn address_rate_limit_throttles_to_one_request_per_ten_seconds() {
    let mut h = H::new();
    h.open(A, dec!(1000000));
    // A batch of n counts n requests. 10000 fit (the open orders cap rejects some, but each
    // still counts).
    for i in 0..100 {
        assert!(matches!(
            spend(&mut h, 100, 2000 + i),
            CommandOutcome::Order(_)
        ));
    }
    assert_eq!(h.e.rate_limit(A).n_requests_used, 10000);
    // Exhausted: the first request over the cap goes through on the trickle allowance...
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, CommandOutcome::Default);
    // ...the next within 10 s is refused with mainnet's text, and still counted...
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, too_many(10002, 10000));
    assert_eq!(h.e.rate_limit(A).n_requests_used, 10002);
    // ...cancels have their own, larger allowance: min(cap + 100000, 2 * cap) = 20000...
    let (o, _) = h.cmd(A, cancel(1));
    assert!(matches!(o, CommandOutcome::Cancel(_)), "{o:?}");
    // ...and 10 s later one more request goes through.
    h.ev(MarketEvent::Clock { time_ms: 12_100 });
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, CommandOutcome::Default);
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, too_many(10005, 10000));
    // The counter is what `userRateLimit` reports.
    let r = h.e.rate_limit(A);
    assert_eq!((r.n_requests_used, r.n_requests_cap), (10005, 10000));
}

#[test]
fn traded_volume_raises_the_cap_and_the_limit_can_be_turned_off() {
    let mut h = H::new();
    h.open(A, dec!(1000000));
    // A taker buy of 0.5 at 59119: 29559.5 USDC traded, so the cap is 39559.
    h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.5), Tif::Ioc));
    assert_eq!(h.e.rate_limit(A).n_requests_cap, 39559);
    for i in 0..300 {
        spend(&mut h, 100, 2000 + i);
    }
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, CommandOutcome::Default, "30002 of 39559");

    let mut h = H::with(EngineConfig {
        address_rate_limit: false,
        ..EngineConfig::default()
    });
    h.open(A, dec!(1000000));
    for i in 0..101 {
        spend(&mut h, 100, 2000 + i);
    }
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, CommandOutcome::Default);
    let (o, _) = h.cmd(A, leverage());
    assert_eq!(o, CommandOutcome::Default, "not enforced when off");
}
