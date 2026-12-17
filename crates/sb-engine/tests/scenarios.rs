//! One test per rule, with the worked numbers of `docs/spec/trading-rules.md` where it has them.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

fn ioc_buy(sz: Decimal) -> OrderRequest {
    // The SDK's "market buy": mid 59118.5 * 1.05 -> "62074" (trading-rules 2.2).
    limit(BTC, Side::Bid, dec!(62074), sz, Tif::Ioc)
}

fn ioc_sell(sz: Decimal) -> OrderRequest {
    limit(BTC, Side::Ask, dec!(56163), sz, Tif::Ioc)
}

// --- P0 1: validation -------------------------------------------------------------------------

#[test]
fn validation_errors_carry_the_exact_strings_and_statuses() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    let cases: Vec<(OrderRequest, &str, &str)> = vec![
        (
            limit(BTC, Side::Bid, dec!(59119.5), dec!(0.01), Tif::Gtc),
            "Price must be divisible by tick size.",
            "tickRejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(59119), dec!(0.0001), Tif::Gtc),
            "Order must have minimum value of $10. asset=0",
            "minTradeNtlRejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(59119), dec!(0), Tif::Gtc),
            "Order has zero size.",
            "rejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(59119), dec!(0.000001), Tif::Gtc),
            "Order has invalid size.",
            "rejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(-1), dec!(0.01), Tif::Gtc),
            "Order has invalid price.",
            "rejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(59119), dec!(1), Tif::Gtc),
            "Insufficient margin to place order. asset=0",
            "perpMarginRejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Ioc),
            "Order could not immediately match against any resting orders. asset=0",
            "iocCancelRejected",
        ),
        (
            limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Alo),
            "Post only order would have immediately matched, bbo was 59118@59119.",
            "badAloPxRejected",
        ),
        (
            OrderRequest {
                reduce_only: true,
                ..ioc_sell(dec!(0.01))
            },
            "Reduce only order would increase position. asset=0",
            "reduceOnlyRejected",
        ),
        (
            limit("NOPE", Side::Bid, dec!(10), dec!(10), Tif::Gtc),
            "Invalid asset.",
            "rejected",
        ),
    ];
    for (order, message, status) in cases {
        let (st, fx) = h.place(A, order);
        let PlaceStatus::Error { message: got, oid } = st else {
            panic!("expected error for {message}")
        };
        assert_eq!(got, message);
        // Rejected orders get an oid and one row in historical orders with the rejection status.
        let row =
            h.e.order_status(A, &OrderRef::Oid(oid.expect("oid")))
                .expect("stored");
        assert_eq!(row.status.as_str(), status);
        assert_eq!(updates_of(&fx).len(), 1);
        assert!(fills_of(&fx).is_empty());
    }
    assert_eq!(h.e.historical_orders(A, 100).len(), 10);
    assert!(h.e.open_orders(A).is_empty());
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(1000)
    );
}

#[test]
fn the_minimum_spares_only_orders_that_close_the_whole_position() {
    // Testnet probes P7 and P9 (tickwright, 2026-10): a partial close under $10 is rejected,
    // reduce-only or not; closing the whole position, or a reduce-only order larger than it, is not.
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.place(A, ioc_buy(dec!(0.0002))); // $11.82
    let ro = |sz| OrderRequest {
        reduce_only: true,
        ..ioc_sell(sz)
    };
    assert_eq!(
        h.err(A, ro(dec!(0.0001))),
        "Order must have minimum value of $10. asset=0"
    );
    assert_eq!(
        h.err(A, ioc_sell(dec!(0.0001))),
        "Order must have minimum value of $10. asset=0"
    );
    let (st, _) = h.place(A, ro(dec!(0.001))); // larger than the position: shrunk, exempt
    assert!(
        matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(0.0002)),
        "{st:?}"
    );
    h.place(A, ioc_buy(dec!(0.0002)));
    let (st, _) = h.place(A, ioc_sell(dec!(0.0002))); // the whole position, not reduce-only
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
}

#[test]
fn an_oversized_reduce_only_order_rests_shrunk_with_its_requested_size_as_orig_sz() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.place(A, ioc_buy(dec!(0.02)));
    let oid = h.resting(
        A,
        OrderRequest {
            reduce_only: true,
            ..limit(BTC, Side::Ask, dec!(59200), dec!(0.05), Tif::Gtc)
        },
    );
    let o =
        h.e.open_orders(A)
            .into_iter()
            .find(|o| o.oid == oid)
            .unwrap();
    assert_eq!((o.sz, o.orig_sz), (dec!(0.02), dec!(0.05)));
}

#[test]
fn trigger_orders_rest_and_bad_groupings_are_rejected_cleanly() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    let trigger = OrderRequest {
        kind: OrderKind::Trigger {
            is_market: true,
            trigger_px: dec!(50000),
            tpsl: Tpsl::Sl,
        },
        ..ioc_sell(dec!(0.01))
    };
    // A stop sell below the mark rests untriggered (trading-rules 2.3).
    assert!(matches!(h.place(A, trigger).0, PlaceStatus::Resting { .. }));
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![ioc_buy(dec!(0.01))],
            grouping: Grouping::NormalTpsl,
            builder: None,
        },
    );
    // A bracket needs a parent and at least one reduce-only trigger child.
    assert_eq!(o, CommandOutcome::Error(policy::ERR_TPSL_COUNT.into()));
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![],
            grouping: Grouping::Na,
            builder: None,
        },
    );
    assert!(matches!(o, CommandOutcome::Error(_)));
}

// --- P0 2-5: matching, fees, positions, clearinghouse state -------------------------------------

#[test]
fn worked_example_market_buy_and_clearinghouse_identities() {
    // trading-rules 7.5 and 11.4: 1000 USDC, cross 20x, market buy 0.1 BTC at 59119.0.
    let mut h = H::new();
    h.open(A, dec!(1000));
    let (st, fx) = h.place(A, ioc_buy(dec!(0.1)));
    let PlaceStatus::Filled {
        total_sz,
        avg_px,
        oid,
        ..
    } = st
    else {
        panic!("{st:?}")
    };
    assert_eq!((total_sz, avg_px), (dec!(0.1), dec!(59119)));

    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 1);
    let f = &fills[0];
    assert_eq!(
        (f.px, f.sz, f.side, f.oid),
        (dec!(59119), dec!(0.1), Side::Bid, oid)
    );
    assert_eq!(
        (f.fee, f.fee_token.as_str(), f.crossed),
        (dec!(2.660355), "USDC", true)
    );
    assert_eq!(
        (f.dir.as_str(), f.closed_pnl, f.start_position),
        ("Open Long", dec!(0), dec!(0))
    );
    assert!(f.queue.is_none() && f.builder_fee.is_none());
    assert!(f.hash.starts_with("0x") && f.hash.len() == 66);
    // open -> filled, one update each.
    let st: Vec<_> = updates_of(&fx).iter().map(|o| o.status.as_str()).collect();
    assert_eq!(st, ["open", "filled"]);

    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.account_value, dec!(997.339645));
    assert_eq!(s.margin_summary.total_ntl_pos, dec!(5911.9));
    assert_eq!(
        s.margin_summary.total_raw_usd,
        dec!(997.339645) - dec!(5911.9)
    );
    assert_eq!(s.margin_summary.total_margin_used, dec!(295.595));
    assert_eq!(s.cross_margin_summary, s.margin_summary);
    assert_eq!(s.cross_maintenance_margin_used, dec!(73.89875));
    assert_eq!(s.withdrawable, dec!(406.149645));
    let p = &s.asset_positions[0];
    assert_eq!(
        (
            p.coin.as_str(),
            p.szi,
            p.entry_px,
            p.leverage,
            p.max_leverage
        ),
        (BTC, dec!(0.1), dec!(59119), 20, 40)
    );
    assert_eq!(
        (p.position_value, p.unrealized_pnl, p.margin_used),
        (dec!(5911.9), dec!(0), dec!(295.595))
    );
    assert_eq!(
        p.liquidation_px.map(|x| x.round_dp(4)),
        Some(dec!(49767.6998))
    );

    // Changing cross leverage to 40x halves marginUsed; the 10% rule keeps withdrawable and the
    // liquidation price where they were.
    let (o, _) = h.cmd(
        A,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 40,
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.total_margin_used, dec!(147.7975));
    assert_eq!(s.withdrawable, dec!(406.149645));
    assert_eq!(
        s.asset_positions[0].liquidation_px.map(|x| x.round_dp(4)),
        Some(dec!(49767.6998))
    );

    // Identities are recomputed from the latest mark on every read.
    h.ev(ctx(BTC, 2000, dec!(60119), dec!(60119)));
    let s = h.e.clearinghouse_state(A);
    let p = &s.asset_positions[0];
    assert_eq!(p.unrealized_pnl, dec!(100));
    assert_eq!(s.margin_summary.account_value, dec!(1097.339645));
    assert_eq!(p.position_value, dec!(6011.9));
    assert_eq!(p.return_on_equity, dec!(100) / (dec!(5911.9) / dec!(40)));
    assert_eq!(s.time, 2000);
}

#[test]
fn empty_account_state_is_all_zero() {
    let h = H::new();
    let s = h.e.clearinghouse_state("0xnobody");
    assert_eq!(s.margin_summary.account_value, dec!(0));
    assert_eq!(
        (s.withdrawable, s.cross_maintenance_margin_used),
        (dec!(0), dec!(0))
    );
    assert!(s.asset_positions.is_empty());
    assert!(h.e.open_orders("0xnobody").is_empty() && h.e.fills("0xnobody", 10).is_empty());
    let r = h.e.rate_limit("0xnobody");
    assert_eq!(
        (
            r.cum_vlm,
            r.n_requests_used,
            r.n_requests_cap,
            r.n_requests_surplus
        ),
        (dec!(0), 0, 10000, 0)
    );
}

#[test]
fn ioc_walks_levels_up_to_the_limit_and_cancels_the_rest() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // Limit 59120 caps the walk: 0.5 @ 59119 + 1.0 @ 59120, the last 0.5 is canceled.
    let (st, fx) = h.place(A, limit(BTC, Side::Bid, dec!(59120), dec!(2), Tif::Ioc));
    let PlaceStatus::Filled {
        total_sz,
        avg_px,
        oid,
        ..
    } = st
    else {
        panic!("{st:?}")
    };
    assert_eq!(total_sz, dec!(1.5));
    assert_eq!(avg_px, (dec!(0.5) * dec!(59119) + dec!(59120)) / dec!(1.5));
    let f = fills_of(&fx);
    assert_eq!(
        f.iter().map(|f| (f.px, f.sz)).collect::<Vec<_>>(),
        [(dec!(59119), dec!(0.5)), (dec!(59120), dec!(1.0))]
    );
    assert_eq!(f[1].start_position, dec!(0.5));
    let o = h.e.order_status(A, &OrderRef::Oid(oid)).expect("order");
    assert_eq!(
        (o.status, o.sz, o.orig_sz),
        (OrderStatus::Canceled, dec!(0.5), dec!(2))
    );
    // The depth was flagged: 2 BTC against 3.5 visible.
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Warning {
            warning: Warning::LargeOrder { .. },
            ..
        }
    )));

    // The liquidity this taker used is gone until the level is replenished.
    let msg = h.err(A, limit(BTC, Side::Bid, dec!(59120), dec!(0.1), Tif::Ioc));
    assert_eq!(
        msg,
        "Order could not immediately match against any resting orders. asset=0"
    );
    h.ev(bbo(
        BTC,
        1100,
        (dec!(59118), dec!(1)),
        (dec!(59119), dec!(0.5)),
    ));
    assert_eq!(
        h.err(A, limit(BTC, Side::Bid, dec!(59120), dec!(0.1), Tif::Ioc)),
        msg
    );
    h.ev(bbo(
        BTC,
        1200,
        (dec!(59118), dec!(1)),
        (dec!(59119), dec!(0.6)),
    ));
    let (st, _) = h.place(A, limit(BTC, Side::Bid, dec!(59120), dec!(0.1), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { .. }));
}

#[test]
fn closing_and_flipping_a_position() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.place(A, ioc_buy(dec!(0.1)));
    // Sell 0.3 into the 59118 bid: closes 0.1 long, opens 0.2 short.
    let (_, fx) = h.place(A, ioc_sell(dec!(0.3)));
    let f = &fills_of(&fx)[0];
    assert_eq!(
        (f.dir.as_str(), f.start_position, f.px),
        ("Long > Short", dec!(0.1), dec!(59118))
    );
    assert_eq!(f.closed_pnl, dec!(-0.1)); // (59118 - 59119) * 0.1, gross of fees
    assert_eq!(f.fee, dec!(7.980930)); // 0.3 * 59118 * 0.00045
    let p = &h.e.clearinghouse_state(A).asset_positions[0];
    assert_eq!((p.szi, p.entry_px), (dec!(-0.2), dec!(59118)));
    // market_close: reduce-only IOC buy for the whole short.
    h.ev(book(
        BTC,
        1100,
        &[(dec!(59118), dec!(1))],
        &[(dec!(59119), dec!(0.5))],
    ));
    let (_, fx) = h.place(
        A,
        OrderRequest {
            reduce_only: true,
            ..ioc_buy(dec!(0.2))
        },
    );
    let f = &fills_of(&fx)[0];
    assert_eq!((f.dir.as_str(), f.closed_pnl), ("Close Short", dec!(-0.2)));
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());
    // Equity = deposits + closed PnL - fees.
    let fills = h.e.fills(A, 100);
    let pnl: Decimal = fills.iter().map(|f| f.closed_pnl - f.fee).sum();
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(100000) + pnl
    );
    assert_eq!(fills[0].time, 1100, "fills are newest first");
}

// --- P0 6-7: margin, leverage, reduce-only --------------------------------------------------------

#[test]
fn initial_margin_uses_default_leverage_and_counts_resting_orders() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(h.e.leverage_of(A, BTC), 20);
    assert_eq!(h.e.leverage_of(A, "ENA"), 10); // min(20, maxLeverage)
    // 1000 * 20 / 59119 = 0.33830; 0.34 does not fit, 0.33 does.
    assert_eq!(
        h.err(A, ioc_buy(dec!(0.34))),
        "Insufficient margin to place order. asset=0"
    );
    // A resting bid reserves sz * px / leverage: 0.2 * 59000 / 20 = 590.
    h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.2), Tif::Gtc));
    assert_eq!(h.e.clearinghouse_state(A).withdrawable, dec!(410));
    assert_eq!(
        h.err(A, ioc_buy(dec!(0.2))),
        "Insufficient margin to place order. asset=0"
    );
    let (st, _) = h.place(A, ioc_buy(dec!(0.1)));
    assert!(matches!(st, PlaceStatus::Filled { .. }));
    // Closing never needs margin.
    let (st, _) = h.place(A, ioc_sell(dec!(0.1)));
    assert!(matches!(st, PlaceStatus::Filled { .. }));
}

#[test]
fn update_leverage_bounds_and_margin() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    let lev = |leverage, is_cross| Command::UpdateLeverage {
        coin: BTC.into(),
        is_cross,
        leverage,
    };
    assert_eq!(
        h.cmd(A, lev(41, true)).0,
        CommandOutcome::Error(policy::ERR_INVALID_LEVERAGE.into())
    );
    assert_eq!(
        h.cmd(A, lev(0, true)).0,
        CommandOutcome::Error(policy::ERR_INVALID_LEVERAGE.into())
    );
    // Isolated is accepted while there is no position, and switching back is too.
    assert_eq!(h.cmd(A, lev(5, false)).0, CommandOutcome::Default);
    assert!(h.e.is_isolated(A, BTC));
    assert_eq!(h.cmd(A, lev(40, true)).0, CommandOutcome::Default);
    assert_eq!(h.e.leverage_of(A, BTC), 40);
    // 0.6 BTC at 40x locks 886.8; at 10x it would need 3547, more than the account has.
    h.place(A, limit(BTC, Side::Bid, dec!(59120), dec!(0.6), Tif::Ioc));
    assert_eq!(
        h.cmd(A, lev(10, true)).0,
        CommandOutcome::Error(policy::ERR_LEVERAGE_MARGIN.into())
    );
    assert_eq!(h.e.leverage_of(A, BTC), 40);
    assert_eq!(h.cmd(A, lev(38, true)).0, CommandOutcome::Default);
}

#[test]
fn margin_tier_limit_at_current_leverage() {
    let mut h = H::new();
    h.open(A, dec!(100000000));
    h.cmd(
        A,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 40,
        },
    );
    // 3000 BTC is $177M: tier 1 of the BTC table (>= $150M) allows 20x at most.
    let big = limit(BTC, Side::Bid, dec!(59118), dec!(3000), Tif::Gtc);
    assert_eq!(
        h.err(A, big.clone()),
        "Order would cause position to exceed margin tier limit at current leverage"
    );
    assert_eq!(
        h.e.historical_orders(A, 1)[0].status.as_str(),
        "perpMaxPositionRejected"
    );
    h.cmd(
        A,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 20,
        },
    );
    h.resting(A, big);
}

#[test]
fn reduce_only_rules() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.place(A, ioc_buy(dec!(0.1)));
    let ro = |o: OrderRequest| OrderRequest {
        reduce_only: true,
        ..o
    };
    // Same direction: rejected.
    assert_eq!(
        h.err(A, ro(ioc_buy(dec!(0.05)))),
        "Reduce only order would increase position. asset=0"
    );
    // A resting reduce-only order is canceled once other fills close the position.
    let rest = h.resting(
        A,
        ro(limit(BTC, Side::Ask, dec!(59200), dec!(0.1), Tif::Gtc)),
    );
    assert_eq!(
        h.e.clearinghouse_state(A).withdrawable,
        dec!(10000) - dec!(2.660355) - dec!(591.19)
    );
    let (_, fx) = h.place(A, ro(ioc_sell(dec!(0.1))));
    assert_eq!(fills_of(&fx)[0].dir, "Close Long");
    assert_eq!(h.status(A, rest), OrderStatus::ReduceOnlyCanceled);
    assert!(h.e.open_orders(A).is_empty());

    // An oversized reduce-only order is shrunk to the position (the default).
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.place(A, ioc_buy(dec!(0.1)));
    let (st, _) = h.place(A, ro(ioc_sell(dec!(0.5))));
    assert!(matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(0.1)));
}

// --- P1 10: resting orders ----------------------------------------------------------------------------

#[test]
fn gtc_fills_what_crosses_and_rests_the_remainder() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let (st, _) = h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.6), Tif::Gtc));
    let PlaceStatus::Filled { total_sz, oid, .. } = st else {
        panic!("{st:?}")
    };
    assert_eq!(total_sz, dec!(0.5));
    let open = h.e.open_orders(A);
    assert_eq!(open.len(), 1);
    assert_eq!(
        (open[0].oid, open[0].sz, open[0].orig_sz, open[0].status),
        (oid, dec!(0.1), dec!(0.6), OrderStatus::Open)
    );
    // It improved the best bid, so nothing is ahead of it.
    assert_eq!(open[0].queue.as_ref().and_then(|q| q.ahead), Some(dec!(0)));
    // A seller hits 59119 for 0.04: maker fill at our price, maker fee, the trade's time and hash.
    let fx = h.ev(trade(BTC, 1200, dec!(59119), dec!(0.04), Side::Ask));
    let f = &fills_of(&fx)[0];
    assert_eq!(
        (f.px, f.sz, f.crossed, f.time, f.oid),
        (dec!(59119), dec!(0.04), false, 1200, oid)
    );
    assert_eq!(f.fee, dec!(0.354714)); // 0.04 * 59119 * 0.00015
    assert!(f.hash.starts_with("0xfeed"));
    assert_eq!(
        f.queue.as_ref().map(|q| q.source),
        Some(QueueSource::Placement)
    );
    assert_eq!(h.e.open_orders(A)[0].sz, dec!(0.06));
}

#[test]
fn resting_order_fills_through_the_queue_estimator() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    // Join the 59118 bid behind 1.0 BTC.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.3), Tif::Gtc));
    let q = |h: &H| {
        h.e.order_status(A, &OrderRef::Oid(oid))
            .and_then(|o| o.queue)
            .expect("queue")
    };
    assert_eq!(
        (q(&h).ahead, q(&h).ahead_lo, q(&h).ahead_hi),
        (Some(dec!(1.0)), dec!(1.0), Some(dec!(1.0)))
    );
    // A trade the other way, or at a better price for the maker side, does nothing.
    assert!(fills_of(&h.ev(trade(BTC, 1100, dec!(59119), dec!(5), Side::Bid))).is_empty());
    // 0.6 trades at our price: ahead 0.4, no fill.
    assert!(fills_of(&h.ev(trade(BTC, 1200, dec!(59118), dec!(0.6), Side::Ask))).is_empty());
    assert_eq!(q(&h).ahead, Some(dec!(0.4)));
    // The level then shows 0.2: 0.2 left unexplained. Point estimate 0.4 - 0.2*0.5 = 0.3, clamped
    // to the 0.2 on display; the optimistic bound is 0.4 - 0.2 = 0.2.
    h.ev(bbo(
        BTC,
        1200,
        (dec!(59118), dec!(0.2)),
        (dec!(59119), dec!(0.5)),
    ));
    assert_eq!(
        (q(&h).ahead, q(&h).ahead_lo, q(&h).ahead_hi),
        (Some(dec!(0.2)), dec!(0.2), Some(dec!(0.2)))
    );
    assert_eq!(q(&h).source, QueueSource::Clamp);
    // 0.3 trades: 0.1 overflows to us.
    let f = fills_of(&h.ev(trade(BTC, 1300, dec!(59118), dec!(0.3), Side::Ask)));
    assert_eq!(f.len(), 1);
    assert_eq!(
        (f[0].sz, f[0].px, f[0].crossed),
        (dec!(0.1), dec!(59118), false)
    );
    let info = f[0].queue.clone().expect("queue info");
    assert_eq!(
        (info.source, info.ahead, info.ahead_lo, info.ahead_hi),
        (
            QueueSource::Trade,
            Some(dec!(0.2)),
            dec!(0.2),
            Some(dec!(0.2))
        )
    );
    // A print below our price fills the rest whatever the estimate says.
    let f = fills_of(&h.ev(trade(BTC, 1400, dec!(59117), dec!(5), Side::Ask)));
    assert_eq!((f[0].sz, f[0].px), (dec!(0.2), dec!(59118)));
    assert_eq!(
        f[0].queue.as_ref().map(|q| q.source),
        Some(QueueSource::TradeThrough)
    );
    assert_eq!(h.status(A, oid), OrderStatus::Filled);
    let p = &h.e.clearinghouse_state(A).asset_positions[0];
    assert_eq!((p.szi, p.entry_px), (dec!(0.3), dec!(59118)));
    // Maker volume is tracked for userFees.
    let fees = h.e.fees(A);
    assert_eq!((fees.cross, fees.add), (dec!(0.00045), dec!(0.00015)));
    assert_eq!(fees.daily_user_vlm[0].user_add, dec!(0.3) * dec!(59118));
    assert_eq!(fees.daily_user_vlm[0].user_cross, dec!(0));
}

#[test]
fn cancel_share_is_configurable() {
    let run = |share: Decimal| {
        let mut h = H::with(EngineConfig {
            cancel_share: share,
            queue: Default::default(),
            ..Default::default()
        });
        h.open(A, dec!(10000));
        let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59117), dec!(0.1), Tif::Gtc));
        // The 59117 level shrinks from 2.0 to 1.0 with no trades, after first growing to 4.0.
        h.ev(book(
            BTC,
            1500,
            &[(dec!(59118), dec!(1)), (dec!(59117), dec!(4))],
            &[(dec!(59119), dec!(1))],
        ));
        h.ev(book(
            BTC,
            2000,
            &[(dec!(59118), dec!(1)), (dec!(59117), dec!(3))],
            &[(dec!(59119), dec!(1))],
        ));
        h.e.order_status(A, &OrderRef::Oid(oid))
            .and_then(|o| o.queue)
            .expect("queue")
    };
    // ahead 2.0 of 4.0, d = 1.0: ahead -= 1.0 * share * (2 / 4).
    assert_eq!(run(dec!(0.5)).ahead, Some(dec!(1.75)));
    assert_eq!(run(dec!(1)).ahead, Some(dec!(1.5)));
    assert_eq!(run(dec!(0)).ahead, Some(dec!(2)));
    let q = run(dec!(0.5));
    assert_eq!(
        (q.ahead_lo, q.ahead_hi, q.source),
        (dec!(1.5), Some(dec!(2)), QueueSource::CancelModel)
    );
}

#[test]
fn queue_params_are_per_coin() {
    // A coin's own entry wins over the global cancel_share; other coins keep the global value.
    let run = |queue: Vec<(&str, QueueParams)>| {
        let mut h = H::with(EngineConfig {
            cancel_share: dec!(0.5),
            queue: queue.into_iter().map(|(c, p)| (c.to_string(), p)).collect(),
            ..Default::default()
        });
        h.open(A, dec!(10000));
        let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59117), dec!(0.1), Tif::Gtc));
        for (t, sz) in [(1500, dec!(4)), (2000, dec!(3))] {
            h.ev(book(
                BTC,
                t,
                &[(dec!(59118), dec!(1)), (dec!(59117), sz)],
                &[(dec!(59119), dec!(1))],
            ));
        }
        h.e.order_status(A, &OrderRef::Oid(oid))
            .and_then(|o| o.queue)
            .and_then(|q| q.ahead)
    };
    let one = QueueParams::with_cancel_share(dec!(1));
    assert_eq!(run(vec![("BTC", one)]), Some(dec!(1.5)));
    assert_eq!(run(vec![("ETH", one)]), Some(dec!(1.75)));
    // The shipped defaults carry the calibrated values of docs/accuracy.md.
    let d = EngineConfig::default();
    assert_eq!(d.queue_params("BTC").cancel_share, dec!(0.8));
    assert_eq!(d.queue_params("ETH").cancel_share, dec!(0));
    assert_eq!(d.queue_params("SOL").cancel_share, dec!(0.5));
}

#[test]
fn alo_rests_or_is_rejected_never_repriced() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let oid = h.resting(A, limit(BTC, Side::Ask, dec!(59119), dec!(0.1), Tif::Alo));
    assert_eq!(h.e.open_orders(A)[0].tif, Tif::Alo);
    assert_eq!(
        h.err(A, limit(BTC, Side::Ask, dec!(59118), dec!(0.1), Tif::Alo)),
        "Post only order would have immediately matched, bbo was 59118@59119."
    );
    assert_eq!(h.status(A, oid), OrderStatus::Open);
}

#[test]
fn self_trade_cancels_the_resting_order_and_the_aggressor_continues() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.open(B, dec!(10000));
    let own = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.1), Tif::Gtc));
    let deep = h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.1), Tif::Gtc));
    let other = h.resting(B, limit(BTC, Side::Bid, dec!(59118), dec!(0.1), Tif::Gtc));
    // A marketable sell from the same address reaches 59118: its own bid there is canceled, not
    // filled, and the sell fills against the mirrored bids.
    let (st, fx) = h.place(A, ioc_sell(dec!(0.2)));
    assert!(
        matches!(st, PlaceStatus::Filled { total_sz, avg_px, .. } if total_sz == dec!(0.2) && avg_px == dec!(59118))
    );
    assert_eq!(h.status(A, own), OrderStatus::SelfTradeCanceled);
    assert_eq!(
        h.status(A, deep),
        OrderStatus::Open,
        "not reached by the aggressor"
    );
    assert_eq!(
        h.status(B, other),
        OrderStatus::Open,
        "another address is not a self trade"
    );
    assert_eq!(
        fills_of(&fx).len(),
        1,
        "no fill and no fee for the canceled order"
    );
}

#[test]
fn margin_is_rechecked_when_a_resting_order_fills() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.ev(book(
        ETH,
        1000,
        &[(dec!(1624.4), dec!(10))],
        &[(dec!(1624.5), dec!(10))],
    ));
    h.place(A, ioc_buy(dec!(0.1)));
    // 7 ETH at 1600 reserves 560 of the ~700 free.
    let oid = h.resting(A, limit(ETH, Side::Bid, dec!(1600), dec!(7), Tif::Gtc));
    // BTC drops 5000: the account loses 500 and can no longer open the ETH position.
    h.ev(ctx(BTC, 2000, dec!(54119), dec!(54119)));
    let fx = h.ev(trade(ETH, 2100, dec!(1600), dec!(10), Side::Ask));
    assert!(fills_of(&fx).is_empty());
    assert_eq!(h.status(A, oid), OrderStatus::MarginCanceled);
    assert_eq!(updates_of(&fx)[0].status.as_str(), "marginCanceled");
}

// --- Cancels, cloids, modify ----------------------------------------------------------------------------

#[test]
fn cancel_by_oid_and_cloid_and_duplicate_cloids() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.open(B, dec!(10000));
    let cloid = "0x1234567890abcdef1234567890abcdef".to_string();
    let with = |px: Decimal| OrderRequest {
        cloid: Some(cloid.clone()),
        ..limit(BTC, Side::Bid, px, dec!(0.01), Tif::Gtc)
    };
    let first = h.resting(A, with(dec!(59110)));
    assert_eq!(
        h.e.order_status(A, &OrderRef::Cloid(cloid.clone()))
            .map(|o| o.oid),
        Some(first)
    );
    assert_eq!(
        h.e.order_status(B, &OrderRef::Cloid(cloid.clone())),
        None,
        "scoped to the user"
    );
    assert_eq!(h.e.order_status(B, &OrderRef::Oid(first)), None);
    // A second open order with the same cloid is rejected and does not take over the cloid.
    assert_eq!(h.err(A, with(dec!(59111))), policy::ERR_DUPLICATE_CLOID);
    assert_eq!(
        h.e.order_status(A, &OrderRef::Cloid(cloid.clone()))
            .map(|o| o.oid),
        Some(first)
    );

    let missing =
        CancelStatus::Error("Order was never placed, already canceled, or filled. asset=0".into());
    let cancel = |h: &mut H, acct: &str, coin: &str, oid| match h
        .cmd(
            acct,
            Command::Cancel {
                cancels: vec![(coin.to_string(), oid)],
            },
        )
        .0
    {
        CommandOutcome::Cancel(s) => s[0].clone(),
        o => panic!("{o:?}"),
    };
    assert_eq!(
        cancel(&mut h, B, BTC, first),
        missing,
        "another user's order"
    );
    assert_eq!(
        cancel(&mut h, A, ETH, first),
        CancelStatus::Error("Order was never placed, already canceled, or filled. asset=1".into()),
        "wrong asset"
    );
    assert_eq!(cancel(&mut h, A, BTC, 999_999), missing);
    assert_eq!(cancel(&mut h, A, BTC, first), CancelStatus::Success);
    assert_eq!(cancel(&mut h, A, BTC, first), missing, "already canceled");
    assert_eq!(h.status(A, first), OrderStatus::Canceled);

    // Once the first is closed the cloid can be used again, and cancelByCloid finds the new one.
    let second = h.resting(A, with(dec!(59112)));
    let (o, _) = h.cmd(
        A,
        Command::CancelByCloid {
            cancels: vec![(BTC.into(), cloid.clone()), (BTC.into(), "0xdead".into())],
        },
    );
    assert_eq!(
        o,
        CommandOutcome::Cancel(vec![CancelStatus::Success, missing])
    );
    assert_eq!(h.status(A, second), OrderStatus::Canceled);
    // historicalOrders: one row per status change, newest first.
    let rows: Vec<_> =
        h.e.historical_orders(A, 10)
            .iter()
            .map(|o| (o.oid, o.status.as_str()))
            .collect();
    assert_eq!(rows[..2], [(second, "canceled"), (second, "open")]);
    assert_eq!(rows.len(), 5);
}

#[test]
fn modify_is_cancel_and_replace_with_a_new_oid() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let cloid = "0x000000000000000000000000000000aa".to_string();
    let old = h.resting(
        A,
        OrderRequest {
            cloid: Some(cloid.clone()),
            ..limit(BTC, Side::Bid, dec!(59110), dec!(0.01), Tif::Gtc)
        },
    );
    let replacement = OrderRequest {
        cloid: Some(cloid.clone()),
        ..limit(BTC, Side::Bid, dec!(59111), dec!(0.02), Tif::Gtc)
    };
    let (o, _) = h.cmd(
        A,
        Command::Modify(ModifyRequest {
            target: OrderRef::Oid(old),
            order: replacement.clone(),
            always_place: false,
        }),
    );
    let CommandOutcome::Modify(s) = o else {
        panic!("{o:?}")
    };
    let PlaceStatus::Resting { oid: new, .. } = s[0] else {
        panic!("{s:?}")
    };
    assert_ne!(new, old);
    assert_eq!(h.status(A, old), OrderStatus::Canceled);
    let open = h.e.open_orders(A);
    assert_eq!(
        (open.len(), open[0].limit_px, open[0].sz),
        (1, dec!(59111), dec!(0.02))
    );

    // By cloid, in a batch; a bad replacement leaves the original alone; a missing target errors.
    let bad = limit(BTC, Side::Bid, dec!(59111.5), dec!(0.02), Tif::Gtc);
    let (o, _) = h.cmd(
        A,
        Command::BatchModify {
            modifies: vec![
                ModifyRequest {
                    target: OrderRef::Cloid(cloid.clone()),
                    order: bad,
                    always_place: false,
                },
                ModifyRequest {
                    target: OrderRef::Oid(old),
                    order: replacement.clone(),
                    always_place: false,
                },
                ModifyRequest {
                    target: OrderRef::Cloid(cloid),
                    order: limit(BTC, Side::Bid, dec!(59112), dec!(0.02), Tif::Gtc),
                    always_place: false,
                },
            ],
        },
    );
    let CommandOutcome::Modify(s) = o else {
        panic!("{o:?}")
    };
    assert!(
        matches!(&s[0], PlaceStatus::Error { message, .. } if message == "Price must be divisible by tick size.")
    );
    assert!(
        matches!(&s[1], PlaceStatus::Error { message, .. } if message == policy::ERR_MODIFY_MISSING)
    );
    assert!(matches!(s[2], PlaceStatus::Resting { .. }));
    assert_eq!(h.status(A, new), OrderStatus::Canceled);
    assert_eq!(h.e.open_orders(A)[0].limit_px, dec!(59112));
}

// --- P1 9: funding ------------------------------------------------------------------------------------------

#[test]
fn funding_settlement_uses_the_oracle_price_and_mainnet_rate() {
    // trading-rules 8.5: long 0.1 BTC, rate 0.0000125, oracle 59168.7 -> pays 0.073961.
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.open(B, dec!(10000));
    h.place(A, ioc_buy(dec!(0.1)));
    h.place(B, ioc_sell(dec!(0.1)));
    let before = h.e.clearinghouse_state(A).margin_summary.total_raw_usd;
    let fx = h.ev(MarketEvent::FundingSettlement {
        coin: BTC.into(),
        time_ms: 3_600_000,
        rate: dec!(0.0000125),
        oracle_px: dec!(59168.7),
    });
    let pays: Vec<_> = fx
        .iter()
        .filter_map(|e| match e {
            Effect::Funding { account, payment } => {
                Some((account.as_str(), payment.usdc, payment.szi))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        pays,
        [
            (A, dec!(-0.073961), dec!(0.1)),
            (B, dec!(0.073961), dec!(-0.1))
        ]
    );
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.total_raw_usd, before - dec!(0.073961));
    // cumFunding has the opposite sign: positive = paid. Entry price and uPnL are untouched.
    let c = &s.asset_positions[0].cum_funding;
    assert_eq!(
        (c.all_time, c.since_open, c.since_change),
        (dec!(0.073961), dec!(0.073961), dec!(0.073961))
    );
    assert_eq!(s.asset_positions[0].entry_px, dec!(59119));
    assert_eq!(
        h.e.clearinghouse_state(B).asset_positions[0]
            .cum_funding
            .since_open,
        dec!(-0.073961)
    );
    let rows = h.e.funding_history(A, 0, None, 500);
    assert_eq!(
        (
            rows.len(),
            rows[0].time,
            rows[0].funding_rate,
            rows[0].coin.as_str()
        ),
        (1, 3_600_000, dec!(0.0000125), BTC)
    );
    assert!(h.e.funding_history(A, 3_600_001, None, 500).is_empty());
    // sinceChange resets when the size changes; sinceOpen and allTime do not.
    h.place(
        A,
        OrderRequest {
            reduce_only: true,
            ..ioc_sell(dec!(0.05))
        },
    );
    let s = h.e.clearinghouse_state(A);
    let c = &s.asset_positions[0].cum_funding;
    assert_eq!(
        (c.all_time, c.since_open, c.since_change),
        (dec!(0.073961), dec!(0.073961), dec!(0))
    );
}

// --- Builder fee, agents, accounts ------------------------------------------------------------------------

#[test]
fn builder_fee_is_charged_on_top_and_recorded() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    let builder = |fee| {
        Some(BuilderFee {
            builder: B.into(),
            fee,
        })
    };
    let (o, fx) = h.cmd(
        A,
        Command::Order {
            orders: vec![ioc_buy(dec!(0.1))],
            grouping: Grouping::Na,
            builder: builder(10),
        },
    );
    assert!(matches!(o, CommandOutcome::Order(_)));
    let f = &fills_of(&fx)[0];
    assert_eq!(
        (f.fee, f.builder_fee),
        (dec!(2.660355), Some(dec!(0.59119)))
    );
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(1000) - dec!(2.660355) - dec!(0.59119)
    );
    // Above the 0.1% perp cap.
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![ioc_buy(dec!(0.01))],
            grouping: Grouping::Na,
            builder: builder(101),
        },
    );
    assert!(
        matches!(&o, CommandOutcome::Order(s) if matches!(&s[0], PlaceStatus::Error { message, .. } if message == policy::ERR_BUILDER_FEE_TOO_HIGH))
    );
}

#[test]
fn accounts_agents_and_funding_commands() {
    let mut h = H::with(EngineConfig {
        auto_create_accounts: false,
        ..Default::default()
    });
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![ioc_buy(dec!(0.01))],
            grouping: Grouping::Na,
            builder: None,
        },
    );
    assert_eq!(
        o,
        CommandOutcome::Error(format!("Must deposit before performing actions. User: {A}"))
    );
    assert!(!h.e.has_account(A));
    h.cmd(A, Command::CreateAccount { balance: None });
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(10000)
    );
    h.cmd(
        A,
        Command::CreateAccount {
            balance: Some(dec!(5)),
        },
    ); // already exists: no change
    h.cmd(A, Command::Fund { amount: dec!(500) });
    assert_eq!(h.e.clearinghouse_state(A).withdrawable, dec!(10500));
    assert!(matches!(
        h.cmd(A, Command::Fund { amount: dec!(-1) }).0,
        CommandOutcome::Error(_)
    ));

    let agent = "0x00000000000000000000000000000000000000cc";
    assert_eq!(h.e.resolve_signer(agent), None);
    h.cmd(
        A,
        Command::RegisterAgent {
            agent: agent.into(),
        },
    );
    assert_eq!(h.e.resolve_signer(agent), Some(A));
    assert_eq!(h.e.resolve_signer(A), Some(A));
    assert_eq!(h.e.agents_of(A), [agent]);

    // With auto-creation (the default) a first command funds the account.
    let mut h = H::new();
    let (st, _) = h.place(B, ioc_buy(dec!(0.01)));
    assert!(matches!(st, PlaceStatus::Filled { .. }));
    assert_eq!(h.e.asset_by_id(1).map(|a| a.coin.as_str()), Some(ETH));
}

#[test]
fn rate_limit_counters_and_views() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    h.cmd(
        A,
        Command::Order {
            orders: vec![ioc_buy(dec!(0.1)), ioc_buy(dec!(0.1))],
            grouping: Grouping::Na,
            builder: None,
        },
    );
    h.ev(book(
        BTC,
        5000,
        &[(dec!(59118), dec!(1))],
        &[(dec!(59119), dec!(0.5))],
    ));
    h.place(A, ioc_sell(dec!(0.1)));
    let r = h.e.rate_limit(A);
    let vlm = dec!(0.2) * dec!(59119) + dec!(0.1) * dec!(59118);
    assert_eq!(r.cum_vlm, vlm);
    assert_eq!((r.n_requests_used, r.n_requests_cap), (3, 10000 + 17735)); // batch of 2 counts 2
    assert_eq!(
        h.e.fees(A).daily_user_vlm,
        [DailyVolume {
            day: 0,
            user_cross: vlm,
            user_add: dec!(0)
        }]
    );
    // userFills newest first; userFillsByTime oldest first and bounded.
    let f = h.e.fills(A, 2000);
    assert_eq!(
        f.iter().map(|f| f.time).collect::<Vec<_>>(),
        [5000, 1000, 1000]
    );
    assert!(f[0].tid > f[1].tid && f[1].tid > f[2].tid);
    assert_eq!(h.e.fills(A, 1).len(), 1);
    assert_eq!(
        h.e.fills_by_time(A, 0, None, 2000)
            .iter()
            .map(|f| f.time)
            .collect::<Vec<_>>(),
        [1000, 1000, 5000]
    );
    assert_eq!(h.e.fills_by_time(A, 0, Some(4999), 2000).len(), 2);
    assert_eq!(h.e.fills_by_time(A, 1001, None, 2000).len(), 1);
    // A filled order has two history rows: open (sz = origSz) and filled (sz = 0).
    let oid = f[0].oid;
    let rows: Vec<_> =
        h.e.historical_orders(A, 2000)
            .into_iter()
            .filter(|o| o.oid == oid)
            .collect();
    assert_eq!(
        rows.iter()
            .map(|o| (o.status.as_str(), o.sz))
            .collect::<Vec<_>>(),
        [("filled", dec!(0)), ("open", dec!(0.1))]
    );
    assert_eq!(rows[0].status_timestamp, 5000);
}

// --- Command scheduling ------------------------------------------------------------------------------------

#[test]
fn queued_commands_apply_against_the_book_at_their_arrival_time() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let s = h.sub(
        A,
        1500,
        Command::Order {
            orders: vec![ioc_buy(dec!(0.1))],
            grouping: Grouping::Na,
            builder: None,
        },
    );
    h.e.submit(s);
    assert_eq!(h.e.pending_commands(), 1);
    // The book moves before the order lands...
    let asks = |px| [(px, dec!(1))];
    assert!(
        h.ev(book(
            BTC,
            1400,
            &[(dec!(59118), dec!(1))],
            &asks(dec!(59125))
        ))
        .is_empty()
    );
    // ...an event at the arrival time itself does not release it (more data for that block may follow)...
    assert!(
        h.ev(trade(BTC, 1500, dec!(59125), dec!(0.2), Side::Bid))
            .is_empty()
    );
    // ...and the first later event does, before it is applied: the fill is at 59125, not 59130,
    // from the 0.8 the 1500 trade left.
    let fx = h.ev(book(
        BTC,
        1600,
        &[(dec!(59118), dec!(1))],
        &asks(dec!(59130)),
    ));
    let f = fills_of(&fx);
    assert_eq!((f[0].px, f[0].time), (dec!(59125), 1500));
    assert!(matches!(
        fx.last(),
        Some(Effect::CommandResult {
            request_id: 2,
            time_ms: 1500,
            ..
        })
    ));
    assert_eq!(h.e.pending_commands(), 0);

    // A clock tick releases commands due at its own time; same-time commands keep submission order.
    let c1 = h.sub(
        A,
        2000,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 7,
        },
    );
    let c2 = h.sub(
        A,
        2000,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 9,
        },
    );
    let early = h.sub(
        A,
        1900,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 3,
        },
    );
    h.e.submit(c1);
    h.e.submit(c2);
    h.e.submit(early);
    assert!(h.ev(MarketEvent::Clock { time_ms: 1899 }).is_empty());
    let fx = h.ev(MarketEvent::Clock { time_ms: 2000 });
    let ids: Vec<_> = fx
        .iter()
        .filter_map(|e| match e {
            Effect::CommandResult {
                request_id,
                time_ms,
                ..
            } => Some((*request_id, *time_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(ids, [(5, 1900), (3, 2000), (4, 2000)]);
    assert_eq!(h.e.leverage_of(A, BTC), 9);
    assert_eq!(h.e.now(), 2000);
}

#[test]
fn schedule_cancel_cancels_everything_at_its_time() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59110), dec!(0.01), Tif::Gtc));
    // now = 1000: must be at least 5 s ahead.
    let (o, _) = h.cmd(A, Command::ScheduleCancel { time: Some(5999) });
    assert_eq!(
        o,
        CommandOutcome::Error(policy::ERR_SCHEDULE_TOO_SOON.into())
    );
    assert_eq!(
        h.cmd(A, Command::ScheduleCancel { time: Some(6000) }).0,
        CommandOutcome::Default
    );
    assert!(h.ev(MarketEvent::Clock { time_ms: 5999 }).is_empty());
    let fx = h.ev(MarketEvent::Clock { time_ms: 6000 });
    assert_eq!(updates_of(&fx)[0].status.as_str(), "scheduledCancel");
    assert_eq!(h.status(A, oid), OrderStatus::ScheduledCancel);
    // Removing the schedule.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59110), dec!(0.01), Tif::Gtc));
    h.cmd(A, Command::ScheduleCancel { time: Some(20000) });
    h.cmd(A, Command::ScheduleCancel { time: None });
    h.ev(MarketEvent::Clock { time_ms: 30000 });
    assert_eq!(h.status(A, oid), OrderStatus::Open);
}

/// The node's texts: too early, and the eleventh schedule of a UTC day once ten fired; with the
/// volume gate on, `scheduleCancel` (set or clear) needs $1M traded, as on mainnet.
#[test]
fn schedule_cancel_daily_limit_and_volume_gate() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let (o, _) = h.cmd(A, Command::ScheduleCancel { time: Some(5999) });
    assert_eq!(
        o,
        CommandOutcome::Error(
            "Scheduled cancel time too early, must be at least 5 seconds from now.".into()
        )
    );
    let mut t = 1000;
    for _ in 0..10 {
        assert_eq!(
            h.cmd(
                A,
                Command::ScheduleCancel {
                    time: Some(t + 5000)
                }
            )
            .0,
            CommandOutcome::Default
        );
        t += 5000;
        h.ev(MarketEvent::Clock { time_ms: t });
    }
    let (o, _) = h.cmd(
        A,
        Command::ScheduleCancel {
            time: Some(t + 5000),
        },
    );
    assert_eq!(
        o,
        CommandOutcome::Error(
            "Too many scheduled cancels triggered for the day. Limit is 10.".into()
        )
    );
    // Clearing is still allowed, and the next UTC day starts a new count.
    assert_eq!(
        h.cmd(A, Command::ScheduleCancel { time: None }).0,
        CommandOutcome::Default
    );
    let next_day = 86_400_000 + 1000;
    h.ev(MarketEvent::Clock { time_ms: next_day });
    assert_eq!(
        h.cmd(
            A,
            Command::ScheduleCancel {
                time: Some(next_day + 5000)
            }
        )
        .0,
        CommandOutcome::Default
    );

    let mut h = H::with(EngineConfig {
        schedule_cancel_min_volume: policy::SCHEDULE_CANCEL_VOLUME,
        ..EngineConfig::default()
    });
    h.open(A, dec!(10000));
    // 0.01 BTC at 59119 = 591.19 USDC of volume.
    h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Ioc));
    for time in [Some(60_000), None] {
        assert_eq!(
            h.cmd(A, Command::ScheduleCancel { time }).0,
            CommandOutcome::Error(
                "Cannot set scheduled cancel time until enough volume traded. Required: $1000000. Traded: $591.19."
                    .into()
            )
        );
    }
}

#[test]
fn feed_gap_tags_fills_as_resync_until_the_next_sample() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    // Join the 59119 ask behind 0.5 BTC.
    h.resting(A, limit(BTC, Side::Ask, dec!(59119), dec!(0.2), Tif::Alo));
    let fx = h.ev(MarketEvent::Gap {
        coin: Some(BTC.into()),
        time_ms: 1100,
        reason: "reconnect".into(),
    });
    assert!(matches!(
        &fx[0],
        Effect::Warning {
            warning: Warning::FeedGap { .. },
            ..
        }
    ));
    let f = fills_of(&h.ev(trade(BTC, 1200, dec!(59119), dec!(0.6), Side::Bid)));
    assert_eq!(
        f[0].queue.as_ref().map(|q| q.source),
        Some(QueueSource::Resync)
    );
    h.ev(book(
        BTC,
        1300,
        &[(dec!(59117), dec!(1))],
        &[(dec!(59119), dec!(1))],
    ));
    let f = fills_of(&h.ev(trade(BTC, 1400, dec!(59120), dec!(0.1), Side::Bid)));
    assert_eq!(
        f[0].queue.as_ref().map(|q| q.source),
        Some(QueueSource::TradeThrough)
    );
}

// --- Determinism ---------------------------------------------------------------------------------------------

/// A scenario touching every code path, optionally snapshotting and restoring the engine halfway.
fn scenario(snapshot_midway: bool) -> (String, String) {
    let mut h = H::new();
    h.open(A, dec!(50000));
    h.open(B, dec!(50000));
    h.place(A, ioc_buy(dec!(0.2)));
    h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.3), Tif::Gtc));
    h.resting(B, limit(BTC, Side::Ask, dec!(59119), dec!(0.4), Tif::Alo));
    h.resting(B, limit(BTC, Side::Bid, dec!(59118), dec!(0.1), Tif::Gtc));
    let late = h.sub(
        B,
        1250,
        Command::Order {
            orders: vec![ioc_sell(dec!(0.05))],
            grouping: Grouping::Na,
            builder: None,
        },
    );
    h.e.submit(late);
    h.ev(trade(BTC, 1200, dec!(59118), dec!(1.2), Side::Ask));
    h.ev(bbo(
        BTC,
        1200,
        (dec!(59118), dec!(0.3)),
        (dec!(59119), dec!(0.5)),
    ));
    if snapshot_midway {
        let json = serde_json::to_string(&h.e).expect("serialize");
        h.e = serde_json::from_str(&json).expect("deserialize");
    }
    h.ev(trade(BTC, 1300, dec!(59119), dec!(0.7), Side::Bid));
    h.ev(trade(BTC, 1300, dec!(59120), dec!(0.2), Side::Bid));
    h.ev(book(
        BTC,
        1300,
        &[(dec!(59119), dec!(1)), (dec!(59118), dec!(2))],
        &[(dec!(59121), dec!(2))],
    ));
    h.ev(MarketEvent::FundingSettlement {
        coin: BTC.into(),
        time_ms: 3_600_000,
        rate: dec!(-0.0001),
        oracle_px: dec!(59100),
    });
    h.cmd(
        A,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 10,
        },
    );
    h.place(
        A,
        OrderRequest {
            reduce_only: true,
            ..limit(BTC, Side::Ask, dec!(59119), dec!(0.1), Tif::Ioc)
        },
    );
    h.cmd(
        B,
        Command::ScheduleCancel {
            time: Some(3_700_000),
        },
    );
    h.ev(MarketEvent::Clock { time_ms: 3_700_000 });
    assert!(
        h.fx.iter()
            .filter(|e| matches!(e, Effect::Fill { .. }))
            .count()
            >= 5
    );
    (
        serde_json::to_string(&h.e).expect("state"),
        serde_json::to_string(&h.fx).expect("effects"),
    )
}

#[test]
fn same_inputs_give_identical_state_and_effects() {
    let a = scenario(false);
    let b = scenario(false);
    assert_eq!(a.0, b.0);
    assert_eq!(a.1, b.1);
}

#[test]
fn state_survives_a_snapshot_round_trip() {
    let plain = scenario(false);
    let restored = scenario(true);
    assert_eq!(plain.0, restored.0);
    assert_eq!(plain.1, restored.1);
    // And the serialized form is a fixed point.
    let engine: Engine = serde_json::from_str(&plain.0).expect("deserialize");
    assert_eq!(serde_json::to_string(&engine).expect("serialize"), plain.0);
}

#[test]
fn priority_alo_jumps_the_last_400ms_of_its_level() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    // 59120 grows from 1.0 (t=1000) to 3.0 (t=1500): 2.0 joined within the last 400 ms.
    h.ev(book(
        BTC,
        1500,
        &[(dec!(59118), dec!(1.0)), (dec!(59117), dec!(2.0))],
        &[
            (dec!(59119), dec!(0.5)),
            (dec!(59120), dec!(3.0)),
            (dec!(59121), dec!(2.0)),
        ],
    ));
    let ask = |px| limit(BTC, Side::Ask, px, dec!(0.1), Tif::Alo);
    let plain = h.resting(A, ask(dec!(59120)));
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![ask(dec!(59120))],
            grouping: Grouping::Priority(1_000),
            builder: None,
        },
    );
    assert!(matches!(&o, CommandOutcome::Order(s) if matches!(s[0], PlaceStatus::Resting { .. })));
    let queue = |oid: Oid| {
        let q =
            h.e.open_orders(A)
                .into_iter()
                .find(|o| o.oid == oid)
                .and_then(|o| o.queue)
                .expect("queue");
        (q.ahead, q.ahead_lo, q.ahead_hi)
    };
    assert_eq!(queue(plain), (Some(dec!(3.0)), dec!(3.0), Some(dec!(3.0))));
    let paid = plain + 1;
    assert_eq!(queue(paid), (Some(dec!(1.0)), dec!(1.0), Some(dec!(3.0))));
}

#[test]
fn priority_grouping_rejects_mixed_reduce_only_and_over_100_percent() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let mut send = |orders: Vec<OrderRequest>, p: u64| {
        h.cmd(
            A,
            Command::Order {
                orders,
                grouping: Grouping::Priority(p),
                builder: None,
            },
        )
        .0
    };
    let alo = limit(BTC, Side::Ask, dec!(59125), dec!(0.1), Tif::Alo);
    let ioc = limit(BTC, Side::Bid, dec!(59119), dec!(0.1), Tif::Ioc);
    let gtc = limit(BTC, Side::Ask, dec!(59125), dec!(0.1), Tif::Gtc);
    let mut ro = alo.clone();
    ro.reduce_only = true;
    let outcome = limit("#10", Side::Bid, dec!(0.5), dec!(20), Tif::Alo);
    for (orders, p, want) in [
        (
            vec![alo.clone(), ioc.clone()],
            1,
            policy::ERR_PRIORITY_GROUPING,
        ),
        (vec![gtc], 1, policy::ERR_PRIORITY_TIF),
        (vec![ro], 1, policy::ERR_PRIORITY_TIF),
        (vec![alo.clone()], 100_000_001, policy::ERR_PRIORITY_RATE),
        (vec![outcome], 1, policy::ERR_PRIORITY_ASSET),
    ] {
        assert_eq!(send(orders, p), CommandOutcome::Error(want.into()));
    }
    assert!(matches!(
        send(vec![alo], 100_000_000),
        CommandOutcome::Order(_)
    ));
    assert!(matches!(send(vec![ioc], 5), CommandOutcome::Order(_)));
}

#[test]
fn an_action_over_200_items_is_refused_whole_and_costs_nothing() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let used = |h: &H| h.e.rate_limit(A).n_requests_used;
    let before = used(&h);
    let cancels = |n: u64| Command::Cancel {
        cancels: (1..=n).map(|o| (BTC.to_string(), o)).collect(),
    };
    assert_eq!(
        h.cmd(A, cancels(201)).0,
        CommandOutcome::Error("Signed action over weight limit of 200.".into())
    );
    assert_eq!(used(&h), before);
    assert!(matches!(h.cmd(A, cancels(200)).0, CommandOutcome::Cancel(s) if s.len() == 200));
    assert_eq!(used(&h), before + 200);
}

#[test]
fn canceling_a_parent_cancels_its_waiting_tpsl_children() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let parent = limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc);
    let child = |px, tpsl| OrderRequest {
        reduce_only: true,
        kind: OrderKind::Trigger {
            is_market: true,
            trigger_px: px,
            tpsl,
        },
        ..limit(BTC, Side::Ask, px, dec!(0.01), Tif::Gtc)
    };
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![
                parent,
                child(dec!(60000), Tpsl::Tp),
                child(dec!(58000), Tpsl::Sl),
            ],
            grouping: Grouping::NormalTpsl,
            builder: None,
        },
    );
    let CommandOutcome::Order(st) = o else {
        panic!("{o:?}")
    };
    let oids: Vec<Oid> = st
        .iter()
        .map(|s| match s {
            PlaceStatus::Resting { oid, .. } => *oid,
            other => panic!("{other:?}"),
        })
        .collect();
    let (c, _) = h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(BTC.to_string(), oids[0])],
        },
    );
    assert_eq!(c, CommandOutcome::Cancel(vec![CancelStatus::Success]));
    for oid in &oids[1..] {
        assert!(!h.status(A, *oid).is_open(), "child {oid} still open");
    }
}

#[test]
fn a_zero_size_reduce_only_ioc_closes_the_whole_position_and_warns() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let ro0 = || OrderRequest {
        reduce_only: true,
        ..ioc_sell(dec!(0))
    };
    // Flat: nothing to reduce.
    assert_eq!(
        h.err(A, ro0()),
        "Reduce only order would increase position. asset=0"
    );
    h.place(A, ioc_buy(dec!(0.05)));
    let (st, fx) = h.place(A, ro0());
    assert!(
        matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(0.05)),
        "{st:?}"
    );
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Warning {
            warning: Warning::ZeroSizeClosedPosition { sz, .. },
            ..
        } if *sz == dec!(0.05)
    )));
    // Not reduce-only, or not IOC: still a zero-size error.
    assert_eq!(h.err(A, ioc_sell(dec!(0))), "Order has zero size.");
}

/// Mainnet accepts only post-only orders for a while after a network upgrade; every other order
/// gets a per-order error (hummingbot issues 6730 and 6800). Shadowbook opens such a window on
/// an admin command.
#[test]
fn a_post_only_window_rejects_every_order_but_alo() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let (o, _) = h.cmd(A, Command::SetPostOnlyWindow { ms: 60_000 });
    assert_eq!(o, CommandOutcome::Default);
    let end = h.e.post_only_until().expect("open");
    for tif in [Tif::Gtc, Tif::Ioc] {
        assert_eq!(
            h.err(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.01), tif)),
            "Only post-only orders allowed immediately after a network upgrade"
        );
    }
    let alo = limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Alo);
    let oid = h.resting(A, alo);
    assert!(matches!(
        h.cmd(
            A,
            Command::Cancel {
                cancels: vec![(BTC.into(), oid)]
            }
        )
        .0,
        CommandOutcome::Cancel(_)
    ));
    h.ev(MarketEvent::Clock { time_ms: end });
    assert_eq!(h.e.post_only_until(), None);
    assert!(matches!(
        h.place(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc))
            .0,
        PlaceStatus::Resting { .. }
    ));
}

/// Replays of recordings without settlements compute funding themselves (trading-rules 8.1):
/// premium sampled every 5 s from the impact prices against the oracle, the 8-hour rate
/// `P + clamp(0.0001 − P, ±0.0005)` paid hourly at one eighth, a minute after the hour unless a
/// mirrored settlement arrived.
#[test]
fn synthetic_funding_samples_the_premium_and_yields_to_a_mirrored_settlement() {
    const HOUR: u64 = 3_600_000;
    let run = |mirrored: bool| {
        let mut h = H::with(EngineConfig {
            synthetic_funding: true,
            ..EngineConfig::default()
        });
        h.ev(book(
            "ENA",
            2000,
            &[(dec!(1.01), dec!(100000))],
            &[(dec!(1.02), dec!(100000))],
        ));
        h.ev(ctx("ENA", 2000, dec!(1.0), dec!(1.0)));
        h.open(A, dec!(1000));
        h.place(A, limit("ENA", Side::Bid, dec!(1.02), dec!(100), Tif::Ioc));
        for t in [10_000, 20_000, 30_000] {
            h.ev(MarketEvent::Clock { time_ms: t });
        }
        if mirrored {
            h.ev(MarketEvent::FundingSettlement {
                coin: "ENA".into(),
                time_ms: HOUR + 20,
                rate: dec!(0.00002),
                oracle_px: dec!(1.0),
            });
        }
        h.ev(MarketEvent::Clock {
            time_ms: HOUR + 59_999,
        });
        assert!(h.e.account(A).unwrap().funding.len() <= usize::from(mirrored));
        h.ev(MarketEvent::Clock {
            time_ms: HOUR + 60_000,
        });
        h.e.account(A).unwrap().funding.clone()
    };
    // Impact bid 1.01 against oracle 1.0: premium 0.01 in every sample, so the 8-hour rate is
    // 0.01 − 0.0005 and the hourly one 0.0011875; the long of 100 pays 0.11875.
    let paid = run(false);
    assert_eq!(paid.len(), 1);
    assert_eq!(paid[0].time, HOUR);
    assert_eq!(paid[0].funding_rate, dec!(0.0011875));
    assert_eq!(paid[0].usdc, dec!(-0.11875));
    assert_eq!(policy::hourly_funding_rate(dec!(0)), dec!(0.0000125));
    assert_eq!(policy::hourly_funding_rate(dec!(-1)), dec!(-0.005));
    // A mirrored settlement for the hour wins; the synthetic one is skipped.
    let paid = run(true);
    assert_eq!(paid.len(), 1);
    assert_eq!(paid[0].funding_rate, dec!(0.00002));
}
