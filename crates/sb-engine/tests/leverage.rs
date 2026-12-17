//! Trigger orders, TP/SL groupings, isolated margin and liquidation against the worked examples
//! of `docs/spec/trading-rules.md` sections 2.3-2.5, 9-12.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

fn ioc(coin: &str, side: Side, px: Decimal, sz: Decimal) -> OrderRequest {
    limit(coin, side, px, sz, Tif::Ioc)
}

fn trig(side: Side, sz: Decimal, trigger_px: Decimal, tpsl: Tpsl, is_market: bool) -> OrderRequest {
    OrderRequest {
        coin: BTC.into(),
        side,
        limit_px: trigger_px,
        sz,
        reduce_only: true,
        kind: OrderKind::Trigger {
            is_market,
            trigger_px,
            tpsl,
        },
        cloid: None,
    }
}

fn mark(h: &mut H, coin: &str, t: u64, px: Decimal) -> Vec<Effect> {
    h.ev(ctx(coin, t, px, px))
}

fn btc_book(h: &mut H, t: u64, bids: &[(Decimal, Decimal)], asks: &[(Decimal, Decimal)]) {
    h.ev(book(BTC, t, bids, asks));
}

fn liqs(fx: &[Effect]) -> Vec<LiquidationEvent> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Liquidation { event, .. } => Some(event.clone()),
            _ => None,
        })
        .collect()
}

fn szi(h: &H, account: &str, coin: &str) -> Decimal {
    h.e.account(account)
        .and_then(|a| a.positions.get(coin))
        .map_or(Decimal::ZERO, |p| p.szi)
}

fn statuses_of(h: &H, account: &str, oid: Oid) -> Vec<OrderStatus> {
    let mut v: Vec<OrderStatus> =
        h.e.historical_orders(account, 2000)
            .into_iter()
            .filter(|o| o.oid == oid)
            .map(|o| o.status)
            .collect();
    v.reverse();
    v
}

fn bracket(h: &mut H, account: &str, orders: Vec<OrderRequest>) -> Vec<PlaceStatus> {
    match h
        .cmd(
            account,
            Command::Order {
                orders,
                grouping: Grouping::NormalTpsl,
                builder: None,
            },
        )
        .0
    {
        CommandOutcome::Order(v) => v,
        other => panic!("unexpected {other:?}"),
    }
}

fn oid_of(s: &PlaceStatus) -> Oid {
    match s {
        PlaceStatus::Resting { oid, .. } | PlaceStatus::Filled { oid, .. } => *oid,
        PlaceStatus::Error { message, .. } => panic!("error {message}"),
    }
}

/// Account A long 0.1 BTC at 59119.0 with 1000 USDC at the default 20x (section 11.4).
fn long_0_1(h: &mut H) {
    h.open(A, dec!(1000));
    let (st, _) = h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    assert!(matches!(st, PlaceStatus::Filled { .. }));
}

// =============================================================================================
// Trigger orders
// =============================================================================================

#[test]
fn stop_market_sell_fires_when_the_mark_falls_through_and_is_shown_like_mainnet() {
    let mut h = H::new();
    long_0_1(&mut h);
    let oid = h.resting(A, trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true));
    let o =
        h.e.open_orders(A)
            .into_iter()
            .find(|o| o.oid == oid)
            .unwrap();
    assert_eq!(o.order_type(), "Stop Market");
    assert_eq!(o.display_tif(), None);
    assert_eq!(
        o.trigger_condition(),
        ("Price below 58000".to_string(), true, dec!(58000))
    );
    btc_book(
        &mut h,
        2000,
        &[(dec!(57950), dec!(1))],
        &[(dec!(58050), dec!(1))],
    );
    assert!(fills_of(&mark(&mut h, BTC, 2000, dec!(58001))).is_empty());
    assert_eq!(h.status(A, oid), OrderStatus::Open);

    let fx = mark(&mut h, BTC, 3000, dec!(57990));
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 1);
    assert_eq!((fills[0].px, fills[0].sz), (dec!(57950), dec!(0.1)));
    assert_eq!(fills[0].dir, "Close Long");
    assert_eq!(fills[0].oid, oid);
    assert_eq!(
        statuses_of(&h, A, oid),
        vec![
            OrderStatus::Open,
            OrderStatus::Triggered,
            OrderStatus::Filled
        ]
    );
    let done = h.e.order_status(A, &OrderRef::Oid(oid)).unwrap();
    assert_eq!(
        done.trigger_condition(),
        ("Triggered".into(), false, dec!(0))
    );
    assert_eq!(done.display_tif(), Some("Gtc"));
    assert_eq!(done.order_type(), "Stop Market");
    // The server's own 10% bound around the mark, not the request's p.
    assert_eq!(done.limit_px, dec!(52191));
    assert_eq!(szi(&h, A, BTC), dec!(0));
}

#[test]
fn every_trigger_direction_fires_on_the_right_side_of_the_mark() {
    // (side, tpsl, trigger, a mark that must not fire, the mark that fires)
    let cases = [
        (Side::Bid, Tpsl::Tp, dec!(58000), dec!(58001), dec!(57999)),
        (Side::Bid, Tpsl::Sl, dec!(60000), dec!(59999), dec!(60001)),
        (Side::Ask, Tpsl::Tp, dec!(60000), dec!(59999), dec!(60000)),
        (Side::Ask, Tpsl::Sl, dec!(58000), dec!(58001), dec!(58000)),
    ];
    for (side, tpsl, px, idle, fire) in cases {
        let mut h = H::new();
        h.open(A, dec!(10000));
        // Open the position the trigger closes.
        let open = side.opposite();
        let open_px = if open == Side::Bid {
            dec!(59119)
        } else {
            dec!(59118)
        };
        h.place(A, ioc(BTC, open, open_px, dec!(0.1)));
        let oid = h.resting(A, trig(side, dec!(0.1), px, tpsl, true));
        btc_book(
            &mut h,
            2000,
            &[(fire - dec!(10), dec!(1))],
            &[(fire + dec!(10), dec!(1))],
        );
        assert!(
            fills_of(&mark(&mut h, BTC, 2000, idle)).is_empty(),
            "{side:?} {tpsl:?}"
        );
        let fills = fills_of(&mark(&mut h, BTC, 3000, fire));
        assert_eq!(fills.len(), 1, "{side:?} {tpsl:?}");
        let expect_px = if side == Side::Bid {
            fire + dec!(10)
        } else {
            fire - dec!(10)
        };
        assert_eq!(fills[0].px, expect_px);
        assert_eq!(h.status(A, oid), OrderStatus::Filled);
    }
}

#[test]
fn a_trigger_that_would_fire_at_once_is_rejected() {
    let mut h = H::new();
    long_0_1(&mut h);
    // Stop sell above the mark (59119): already triggered.
    let msg = h.err(A, trig(Side::Ask, dec!(0.1), dec!(60000), Tpsl::Sl, true));
    assert_eq!(msg, "Invalid TP/SL price. asset=0");
    let last = h.e.historical_orders(A, 1).remove(0);
    assert_eq!(last.status, OrderStatus::BadTriggerPxRejected);
    // Take profit sell below the mark: the same.
    let msg = h.err(A, trig(Side::Ask, dec!(0.1), dec!(59000), Tpsl::Tp, true));
    assert_eq!(msg, "Invalid TP/SL price. asset=0");
    // A trigger price off the tick grid is a tick error.
    let msg = h.err(A, trig(Side::Ask, dec!(0.1), dec!(58000.5), Tpsl::Sl, true));
    assert_eq!(msg, "Price must be divisible by tick size.");
}

#[test]
fn stop_limit_rests_when_the_market_moved_through_its_price() {
    let mut h = H::new();
    long_0_1(&mut h);
    let mut req = trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, false);
    req.limit_px = dec!(58500);
    let oid = h.resting(A, req);
    btc_book(
        &mut h,
        2000,
        &[(dec!(57950), dec!(1))],
        &[(dec!(58050), dec!(1))],
    );
    let fx = mark(&mut h, BTC, 3000, dec!(57990));
    assert!(fills_of(&fx).is_empty());
    let o = h.e.order_status(A, &OrderRef::Oid(oid)).unwrap();
    assert_eq!(o.status, OrderStatus::Open);
    assert_eq!(o.order_type(), "Stop Limit");
    assert_eq!(o.display_tif(), Some("Gtc"));
    assert_eq!(o.limit_px, dec!(58500));
    assert_eq!(
        statuses_of(&h, A, oid),
        vec![OrderStatus::Open, OrderStatus::Triggered]
    );
    // It is on the book now: a buyer lifting 58500 fills it.
    let fx = h.ev(trade(BTC, 4000, dec!(58600), dec!(1), Side::Bid));
    assert_eq!(fills_of(&fx).len(), 1);
    assert_eq!(h.status(A, oid), OrderStatus::Filled);
}

#[test]
fn reduce_only_triggers_go_when_the_position_does() {
    let mut h = H::new();
    long_0_1(&mut h);
    let sl = h.resting(A, trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true));
    let pos_tp = match h
        .cmd(
            A,
            Command::Order {
                orders: vec![trig(Side::Ask, dec!(0), dec!(61000), Tpsl::Tp, true)],
                grouping: Grouping::PositionTpsl,
                builder: None,
            },
        )
        .0
    {
        CommandOutcome::Order(v) => oid_of(&v[0]),
        other => panic!("{other:?}"),
    };
    let close = OrderRequest {
        reduce_only: true,
        ..ioc(BTC, Side::Ask, dec!(59118), dec!(0.1))
    };
    h.place(A, close);
    assert_eq!(h.status(A, sl), OrderStatus::ReduceOnlyCanceled);
    // The surviving position TP/SL is plain `canceled` (live fixture).
    assert_eq!(h.status(A, pos_tp), OrderStatus::Canceled);
    assert!(h.e.open_orders(A).is_empty());
}

#[test]
fn position_tpsl_of_size_zero_closes_whatever_the_position_is_at_trigger_time() {
    let mut h = H::new();
    long_0_1(&mut h);
    let st = match h
        .cmd(
            A,
            Command::Order {
                orders: vec![
                    trig(Side::Ask, dec!(0), dec!(58000), Tpsl::Sl, true),
                    trig(Side::Ask, dec!(0), dec!(61000), Tpsl::Tp, true),
                ],
                grouping: Grouping::PositionTpsl,
                builder: None,
            },
        )
        .0
    {
        CommandOutcome::Order(v) => v,
        other => panic!("{other:?}"),
    };
    let (sl, tp) = (oid_of(&st[0]), oid_of(&st[1]));
    let row = h.e.order_status(A, &OrderRef::Oid(sl)).unwrap();
    assert!(row.is_position_tpsl);
    assert_eq!((row.sz, row.orig_sz), (dec!(0), dec!(0)));
    // The position grows after the TP/SL was placed.
    h.place(A, ioc(BTC, Side::Bid, dec!(59120), dec!(0.05)));
    assert_eq!(szi(&h, A, BTC), dec!(0.15));
    btc_book(
        &mut h,
        2000,
        &[(dec!(57950), dec!(1))],
        &[(dec!(58050), dec!(1))],
    );
    let fills = fills_of(&mark(&mut h, BTC, 3000, dec!(57999)));
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].sz, dec!(0.15));
    assert_eq!(szi(&h, A, BTC), dec!(0));
    assert_eq!(h.status(A, sl), OrderStatus::Filled);
    assert_eq!(h.status(A, tp), OrderStatus::Canceled);
    // Not reduce-only: a whole-request error.
    let mut bad = trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true);
    bad.reduce_only = false;
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![bad],
            grouping: Grouping::PositionTpsl,
            builder: None,
        },
    );
    assert_eq!(o, CommandOutcome::Error(policy::ERR_TPSL_GROUPING.into()));
}

#[test]
fn trigger_orders_cancel_and_modify() {
    let mut h = H::new();
    long_0_1(&mut h);
    let a = h.resting(A, trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true));
    let (o, _) = h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(BTC.into(), a)],
        },
    );
    assert_eq!(o, CommandOutcome::Cancel(vec![CancelStatus::Success]));
    let b = h.resting(A, trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true));
    let (o, _) = h.cmd(
        A,
        Command::Modify(ModifyRequest {
            target: OrderRef::Oid(b),
            order: trig(Side::Ask, dec!(0.1), dec!(57000), Tpsl::Sl, true),
            // A trigger replacement needs `always_place` (`exchange.md` 11.5).
            always_place: true,
        }),
    );
    let c = match o {
        CommandOutcome::Modify(v) => oid_of(&v[0]),
        other => panic!("{other:?}"),
    };
    assert_eq!(h.status(A, b), OrderStatus::Canceled);
    btc_book(
        &mut h,
        2000,
        &[(dec!(56900), dec!(1))],
        &[(dec!(58050), dec!(1))],
    );
    // The old trigger price no longer fires anything.
    assert!(fills_of(&mark(&mut h, BTC, 2000, dec!(57500))).is_empty());
    assert_eq!(fills_of(&mark(&mut h, BTC, 3000, dec!(56950))).len(), 1);
    assert_eq!(h.status(A, c), OrderStatus::Filled);
}

#[test]
fn a_trigger_with_no_book_inside_its_bound_is_rejected_for_liquidity() {
    let mut h = H::new();
    long_0_1(&mut h);
    let oid = h.resting(A, trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true));
    btc_book(
        &mut h,
        2000,
        &[(dec!(40000), dec!(1))],
        &[(dec!(58050), dec!(1))],
    );
    mark(&mut h, BTC, 3000, dec!(57990));
    assert_eq!(
        h.status(A, oid),
        OrderStatus::MarketOrderNoLiquidityRejected
    );
    assert_eq!(szi(&h, A, BTC), dec!(0.1));
}

// =============================================================================================
// normalTpsl
// =============================================================================================

#[test]
fn bracket_children_wait_for_the_parent_then_one_cancels_the_other() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let st = bracket(
        &mut h,
        A,
        vec![
            limit(BTC, Side::Bid, dec!(59000), dec!(0.1), Tif::Gtc),
            trig(Side::Ask, dec!(0.1), dec!(61000), Tpsl::Tp, true),
            trig(Side::Ask, dec!(0.1), dec!(57000), Tpsl::Sl, true),
        ],
    );
    // Object statuses for every leg (nofx and Hummingbot cannot decode bare strings).
    assert!(
        st.iter().all(|s| matches!(s, PlaceStatus::Resting { .. })),
        "{st:?}"
    );
    let (parent, tp, sl) = (oid_of(&st[0]), oid_of(&st[1]), oid_of(&st[2]));
    let open: Vec<Oid> = h.e.open_orders(A).iter().map(|o| o.oid).collect();
    assert_eq!(open, vec![parent]);
    let p = h.e.order_status(A, &OrderRef::Oid(parent)).unwrap();
    let kids = h.e.children_of(&p);
    assert_eq!(kids.iter().map(|k| k.oid).collect::<Vec<_>>(), vec![tp, sl]);
    assert!(
        kids.iter()
            .all(|k| k.waiting && k.order_type().contains("Market"))
    );
    // A waiting child does not fire even when the mark crosses it.
    btc_book(
        &mut h,
        2000,
        &[(dec!(58990), dec!(1))],
        &[(dec!(59100), dec!(1))],
    );
    mark(&mut h, BTC, 2000, dec!(61500));
    assert_eq!(h.status(A, tp), OrderStatus::Open);
    mark(&mut h, BTC, 2500, dec!(59050));

    // A print through the parent's price fills it: the children go live.
    let fx = h.ev(trade(BTC, 3000, dec!(58990), dec!(5), Side::Ask));
    assert_eq!(fills_of(&fx).len(), 1);
    assert_eq!(h.status(A, parent), OrderStatus::Filled);
    let mut open: Vec<Oid> = h.e.open_orders(A).iter().map(|o| o.oid).collect();
    open.sort();
    assert_eq!(open, vec![tp, sl]);

    btc_book(
        &mut h,
        4000,
        &[(dec!(56950), dec!(1))],
        &[(dec!(57100), dec!(1))],
    );
    let fills = fills_of(&mark(&mut h, BTC, 4000, dec!(56990)));
    assert_eq!(fills.len(), 1);
    assert_eq!(h.status(A, sl), OrderStatus::Filled);
    assert_eq!(h.status(A, tp), OrderStatus::SiblingFilledCanceled);
    assert_eq!(szi(&h, A, BTC), dec!(0));
}

#[test]
fn canceling_the_parent_cancels_the_children_and_a_filled_parent_places_them_at_once() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let st = bracket(
        &mut h,
        A,
        vec![
            limit(BTC, Side::Bid, dec!(59000), dec!(0.1), Tif::Gtc),
            trig(Side::Ask, dec!(0.1), dec!(57000), Tpsl::Sl, true),
        ],
    );
    let (parent, sl) = (oid_of(&st[0]), oid_of(&st[1]));
    h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(BTC.into(), parent)],
        },
    );
    assert_eq!(h.status(A, sl), OrderStatus::Canceled);

    // Parent fills at placement: the child is live straight away.
    let st = bracket(
        &mut h,
        A,
        vec![
            ioc(BTC, Side::Bid, dec!(59120), dec!(0.1)),
            trig(Side::Ask, dec!(0.1), dec!(57000), Tpsl::Sl, true),
        ],
    );
    assert!(matches!(st[0], PlaceStatus::Filled { .. }));
    let sl = oid_of(&st[1]);
    assert!(h.e.open_orders(A).iter().any(|o| o.oid == sl && !o.waiting));

    // A parent that does not fill at all leaves its children unplaced.
    let st = bracket(
        &mut h,
        A,
        vec![
            ioc(BTC, Side::Bid, dec!(50000), dec!(0.1)),
            trig(Side::Ask, dec!(0.1), dec!(45000), Tpsl::Sl, true),
        ],
    );
    assert!(
        matches!(&st[1], PlaceStatus::Error { message, .. } if message == policy::ERR_PARENT_NOT_PLACED)
    );

    // Children must be reduce-only triggers, in the main order's asset, on the closing side,
    // one or two of them; the main order is no trigger (the node's texts).
    let main = ioc(BTC, Side::Bid, dec!(59120), dec!(0.1));
    let sl = trig(Side::Ask, dec!(0.1), dec!(58000), Tpsl::Sl, true);
    let tp = trig(Side::Ask, dec!(0.1), dec!(60000), Tpsl::Tp, true);
    let mut loose = sl.clone();
    loose.reduce_only = false;
    let mut same_side = sl.clone();
    same_side.side = Side::Bid;
    let mut eth = sl.clone();
    eth.coin = ETH.into();
    for (orders, want) in [
        (
            vec![main.clone(), ioc(BTC, Side::Ask, dec!(59000), dec!(0.1))],
            policy::ERR_TPSL_LEG_TYPE,
        ),
        (vec![main.clone(), loose], policy::ERR_TPSL_GROUPING),
        (vec![main.clone(), same_side], policy::ERR_TPSL_LEG_SIDE),
        (vec![main.clone(), eth], policy::ERR_TPSL_LEG_ASSET),
        (vec![sl.clone(), tp.clone()], policy::ERR_TPSL_MAIN_TRIGGER),
        (
            vec![main.clone(), sl.clone(), tp.clone(), sl.clone()],
            policy::ERR_TPSL_COUNT,
        ),
        (vec![main], policy::ERR_TPSL_COUNT),
    ] {
        let (o, _) = h.cmd(
            A,
            Command::Order {
                orders,
                grouping: Grouping::NormalTpsl,
                builder: None,
            },
        );
        assert_eq!(o, CommandOutcome::Error(want.into()));
    }
}

// =============================================================================================
// Isolated margin
// =============================================================================================

fn lev(h: &mut H, account: &str, coin: &str, leverage: u32, is_cross: bool) -> CommandOutcome {
    h.cmd(
        account,
        Command::UpdateLeverage {
            coin: coin.into(),
            is_cross,
            leverage,
        },
    )
    .0
}

fn iso_margin(h: &mut H, account: &str, coin: &str, amount: Decimal) -> CommandOutcome {
    h.cmd(
        account,
        Command::UpdateIsolatedMargin {
            coin: coin.into(),
            amount,
        },
    )
    .0
}

#[test]
fn isolated_worked_example_of_section_11_4() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(lev(&mut h, A, BTC, 20, false), CommandOutcome::Default);
    h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    let s = h.e.clearinghouse_state(A);
    let p = &s.asset_positions[0];
    assert_eq!(p.isolated_raw_usd, Some(dec!(295.595) - dec!(5911.9)));
    assert_eq!(p.margin_used, dec!(295.595));
    assert_eq!(p.liquidation_px.unwrap().round_dp(2), dec!(56873.97));
    // Fees come from the cross balance; the whole account is unchanged by the mode.
    assert_eq!(s.margin_summary.account_value, dec!(997.339645));
    assert_eq!(s.cross_margin_summary.account_value, dec!(701.744645));
    assert_eq!(
        s.margin_summary.account_value,
        s.cross_margin_summary.account_value + p.margin_used
    );
    assert_eq!(s.margin_summary.total_margin_used, dec!(295.595));
    assert_eq!(s.cross_margin_summary.total_margin_used, dec!(0));
    assert_eq!(s.cross_maintenance_margin_used, dec!(0));
    assert_eq!(
        s.margin_summary.total_raw_usd,
        dec!(1000) - dec!(5911.9) - dec!(2.660355)
    );
    assert_eq!(s.cross_margin_summary.total_raw_usd, dec!(701.744645));
    assert_eq!(s.withdrawable, dec!(701.744645));

    // The mirror-image short.
    let mut h = H::new();
    btc_book(
        &mut h,
        1100,
        &[(dec!(59119), dec!(1))],
        &[(dec!(59120), dec!(1))],
    );
    h.open(B, dec!(1000));
    lev(&mut h, B, BTC, 20, false);
    h.place(B, ioc(BTC, Side::Ask, dec!(59119), dec!(0.1)));
    let p = h.e.clearinghouse_state(B).asset_positions.remove(0);
    assert_eq!(p.isolated_raw_usd, Some(dec!(295.595) + dec!(5911.9)));
    assert_eq!(p.liquidation_px.unwrap().round_dp(2), dec!(61308.59));
}

#[test]
fn isolated_margin_updates_and_refusals() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(10)),
        CommandOutcome::Error(policy::ERR_NO_ISOLATED_POSITION.into())
    );
    lev(&mut h, A, BTC, 20, false);
    h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    assert_eq!(
        lev(&mut h, A, BTC, 20, true),
        CommandOutcome::Error(policy::ERR_MARGIN_MODE_SWITCH.into())
    );
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(100)),
        CommandOutcome::Default
    );
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.asset_positions[0].margin_used, dec!(395.595));
    assert_eq!(s.cross_margin_summary.account_value, dec!(601.744645));
    assert_eq!(s.margin_summary.account_value, dec!(997.339645));
    let liq = s.asset_positions[0].liquidation_px.unwrap();
    assert_eq!(
        liq.round_dp(6),
        (dec!(59119) - (dec!(395.595) - dec!(73.89875)) / dec!(0.1) / dec!(0.9875)).round_dp(6)
    );
    // More than the cross account holds; then more than the position may give back.
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(700)),
        CommandOutcome::Error(policy::ERR_ISOLATED_MARGIN.into())
    );
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(-200)),
        CommandOutcome::Error(policy::ERR_ISOLATED_MARGIN_REMOVE.into())
    );
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(0)),
        CommandOutcome::Error(policy::ERR_ISOLATED_ZERO.into())
    );
    // 10% of 5911.9 must stay: 395.595 - 591.19 < 0, so even 1 USDC cannot leave... but the
    // requirement is max(initial, 10%) = 591.19 > 395.595 already.
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(-1)),
        CommandOutcome::Error(policy::ERR_ISOLATED_MARGIN_REMOVE.into())
    );
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(300)),
        CommandOutcome::Default
    );
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(-100)),
        CommandOutcome::Default
    );
    assert_eq!(
        h.e.clearinghouse_state(A).asset_positions[0].margin_used,
        dec!(595.595)
    );
    // Lowering isolated leverage needs the margin for it.
    assert_eq!(lev(&mut h, A, BTC, 25, false), CommandOutcome::Default);
    assert_eq!(
        lev(&mut h, A, BTC, 5, false),
        CommandOutcome::Error(policy::ERR_LEVERAGE_MARGIN_ISOLATED.into())
    );
    assert_eq!(h.e.leverage_of(A, BTC), 25);
    // Closing returns everything to the cross balance.
    h.place(
        A,
        OrderRequest {
            reduce_only: true,
            ..ioc(BTC, Side::Ask, dec!(59118), dec!(0.1))
        },
    );
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary, s.cross_margin_summary);
    let close_fee = dec!(5911.8) * dec!(0.00045);
    assert_eq!(
        s.cross_margin_summary.account_value,
        dec!(1000) - dec!(2.660355) - dec!(0.1) - close_fee.trunc_with_scale(6)
    );
    // Flat again: the mode can change.
    assert_eq!(lev(&mut h, A, BTC, 20, true), CommandOutcome::Default);
}

#[test]
fn isolated_only_assets_default_to_isolated_and_are_strict() {
    let mut metas = metas();
    let mut xten = asset("XTEN", 7, 0, 3, &[]);
    xten.only_isolated = true;
    metas.push(xten);
    let mut h = H::new();
    h.ev(MarketEvent::Meta {
        time_ms: 1500,
        assets: metas,
    });
    h.ev(book(
        "XTEN",
        1500,
        &[(dec!(0.18790), dec!(10000))],
        &[(dec!(0.18800), dec!(10000))],
    ));
    h.ev(ctx("XTEN", 1500, dec!(0.18795), dec!(0.18795)));
    h.open(A, dec!(1000));
    assert!(h.e.is_isolated(A, "XTEN"));
    assert_eq!(h.e.leverage_of(A, "XTEN"), 3);
    assert_eq!(
        lev(&mut h, A, "XTEN", 3, true),
        CommandOutcome::Error(policy::ERR_CROSS_NOT_ALLOWED.into())
    );
    h.place(A, ioc("XTEN", Side::Ask, dec!(0.1879), dec!(114)));
    let s = h.e.clearinghouse_state(A);
    let p = &s.asset_positions[0];
    assert!(p.isolated_raw_usd.is_some());
    assert_eq!(
        iso_margin(&mut h, A, "XTEN", dec!(1)),
        CommandOutcome::Default
    );
    assert_eq!(
        iso_margin(&mut h, A, "XTEN", dec!(-1)),
        CommandOutcome::Error(policy::ERR_STRICT_ISOLATED.into())
    );
    // A `noCross` asset (every isolated-only HIP-3 asset) is isolated only, but its margin can
    // be removed, and it takes no `topUpIsolatedOnlyMargin`.
    let mut assets = common::metas();
    let mut nc = asset("XTEN", 7, 0, 3, &[]);
    nc.only_isolated = true;
    nc.no_cross = true;
    assets.push(nc);
    h.ev(MarketEvent::Meta {
        time_ms: 1600,
        assets,
    });
    assert_eq!(
        iso_margin(&mut h, A, "XTEN", dec!(5)),
        CommandOutcome::Default
    );
    assert_eq!(
        iso_margin(&mut h, A, "XTEN", dec!(-1)),
        CommandOutcome::Default
    );
    assert!(h.e.is_isolated(A, "XTEN"));
    assert_eq!(
        iso_margin(&mut h, A, "XTEN", dec!(-4)),
        CommandOutcome::Default
    );
    // The live isolated short of section 11.2, rebuilt: marginUsed 7.17973 at mark 0.18795.
    let raw = dec!(28.60603);
    let m = dec!(0.18795);
    let mm = dec!(114) * m / dec!(6);
    let liq = m + (raw - dec!(114) * m - mm) / dec!(114) / (Decimal::ONE + Decimal::ONE / dec!(6));
    assert_eq!(liq.round_dp(10), dec!(0.2150829323));
}

/// The node's refusals for a leverage the position's margin tier cannot take, and for
/// `updateIsolatedMargin` on a cross position.
#[test]
fn leverage_above_the_position_tier_and_margin_on_a_cross_position_are_refused() {
    let mut assets = metas();
    // 10x up to $100 of notional, 3x above.
    assets.push(asset("TIER", 9, 0, 10, &[(dec!(0), 10), (dec!(100), 3)]));
    let mut h = H::new();
    h.ev(MarketEvent::Meta {
        time_ms: 1500,
        assets,
    });
    h.ev(book(
        "TIER",
        1500,
        &[(dec!(9.99), dec!(1000))],
        &[(dec!(10), dec!(1000))],
    ));
    h.ev(ctx("TIER", 1500, dec!(10), dec!(10)));
    h.open(A, dec!(1000));
    assert_eq!(lev(&mut h, A, "TIER", 3, true), CommandOutcome::Default);
    h.place(A, ioc("TIER", Side::Bid, dec!(10), dec!(15)));
    assert_eq!(szi(&h, A, "TIER"), dec!(15));
    // $150 of notional sits in the 3x tier.
    assert_eq!(
        lev(&mut h, A, "TIER", 10, true),
        CommandOutcome::Error(
            "Max leverage at current position size is 3x. To increase leverage, reduce position size."
                .into()
        )
    );
    assert_eq!(h.e.leverage_of(A, "TIER"), 3);
    assert_eq!(lev(&mut h, A, "TIER", 2, true), CommandOutcome::Default);
    assert_eq!(
        iso_margin(&mut h, A, "TIER", dec!(5)),
        CommandOutcome::Error(policy::ERR_NOT_ISOLATED.into())
    );
    assert_eq!(
        iso_margin(&mut h, A, BTC, dec!(5)),
        CommandOutcome::Error(policy::ERR_NO_ISOLATED_POSITION.into())
    );
}

// =============================================================================================
// Liquidation
// =============================================================================================

#[test]
fn cross_long_is_liquidated_at_the_worked_example_price() {
    let mut h = H::new();
    long_0_1(&mut h);
    let s = h.e.clearinghouse_state(A);
    let liq = s.asset_positions[0].liquidation_px.unwrap();
    assert_eq!(liq.round_dp(4), dec!(49767.6998));
    btc_book(
        &mut h,
        2000,
        &[(dec!(49700), dec!(1))],
        &[(dec!(49800), dec!(1))],
    );
    // A falling mark: nothing until it crosses the liquidation price.
    let mut t = 2000;
    for m in [dec!(55000), dec!(50000), dec!(49800), dec!(49768)] {
        t += 1000;
        let fx = mark(&mut h, BTC, t, m);
        assert!(liqs(&fx).is_empty(), "liquidated early at {m}");
        assert_eq!(szi(&h, A, BTC), dec!(0.1));
    }
    let fx = mark(&mut h, BTC, t + 1000, dec!(49767));
    let events = liqs(&fx);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.method, LiquidationMethod::Market);
    assert_eq!(ev.isolated_coin, None);
    assert_eq!(ev.liquidated_ntl_pos, dec!(4976.7));
    assert_eq!(ev.balance_adjustment, dec!(0));
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 1);
    let f = &fills[0];
    assert_eq!((f.px, f.sz, f.side), (dec!(49700), dec!(0.1), Side::Ask));
    // [LIVE] a book liquidation fill reads like any close, with the taker fee.
    assert_eq!(f.dir, "Close Long");
    assert!(f.crossed);
    assert_eq!(f.fee, dec!(2.2365));
    assert_eq!(f.closed_pnl, dec!(-941.9));
    assert_eq!(
        f.liquidation,
        Some(FillLiquidation {
            liquidated_user: A.into(),
            mark_px: dec!(49767),
            method: LiquidationMethod::Market,
        })
    );
    // 997.339645 - 0.1 x (59119 - 49700) - 2.2365 = 53.203145 (section 11.4: "53.20").
    let s = h.e.clearinghouse_state(A);
    assert!(s.asset_positions.is_empty());
    assert_eq!(s.margin_summary.account_value, dec!(53.203145));
    let order = h.e.order_status(A, &OrderRef::Oid(f.oid)).unwrap();
    assert_eq!(order.display_tif(), Some("LiquidationMarket"));
    assert_eq!(order.status, OrderStatus::Filled);
}

#[test]
fn cross_short_is_liquidated_within_one_mark_update_of_its_liquidation_price() {
    let mut h = H::new();
    h.open(B, dec!(1000));
    h.place(B, ioc(BTC, Side::Ask, dec!(59118), dec!(0.1)));
    let liq = h.e.clearinghouse_state(B).asset_positions[0]
        .liquidation_px
        .unwrap();
    let expect = dec!(59119)
        + (dec!(1000) - dec!(2.66031) - dec!(0.1) - dec!(5911.9) * dec!(0.0125))
            / dec!(0.1)
            / dec!(1.0125);
    assert_eq!(liq, expect);
    let fill_px = liq.ceil() + dec!(20);
    btc_book(
        &mut h,
        2000,
        &[(dec!(59000), dec!(1))],
        &[(fill_px, dec!(1))],
    );
    let mut t = 2000;
    let mut m = dec!(59119);
    loop {
        m += dec!(173);
        t += 1000;
        let fx = mark(&mut h, BTC, t, m);
        if m <= liq {
            assert!(liqs(&fx).is_empty(), "liquidated early at {m} < {liq}");
            continue;
        }
        // The first mark beyond the liquidation price liquidates.
        assert_eq!(liqs(&fx).len(), 1, "not liquidated at {m} > {liq}");
        let f = fills_of(&fx).remove(0);
        assert_eq!((f.px, f.dir.as_str()), (fill_px, "Close Short"));
        let fee_open = dec!(2.66031);
        let fee_close = (fill_px * dec!(0.1) * dec!(0.00045)).trunc_with_scale(6);
        let left = dec!(1000) - fee_open - dec!(0.1) * (fill_px - dec!(59118)) - fee_close;
        assert_eq!(
            h.e.clearinghouse_state(B).margin_summary.account_value,
            left
        );
        assert!(left > dec!(0));
        break;
    }
}

#[test]
fn a_gap_through_two_thirds_of_maintenance_goes_to_the_backstop() {
    let mut h = H::new();
    long_0_1(&mut h);
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(40000), dec!(0.01), Tif::Gtc));
    btc_book(
        &mut h,
        2000,
        &[(dec!(47900), dec!(1))],
        &[(dec!(48100), dec!(1))],
    );
    let fx = mark(&mut h, BTC, 3000, dec!(48000));
    assert_eq!(h.status(A, oid), OrderStatus::LiquidatedCanceled);
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.method, LiquidationMethod::Backstop);
    // Equity at 48000 is 997.339645 - 1111.9 = -114.560355. The vault takes the long at the
    // price that zeroes it, in the trader's favour as mainnet does for a bankrupt account:
    // 48000 × (1 + 114.560355 / 4800) = 49145.60355, rounded to 49145.6; the 0.000355 left is
    // written off and the trader keeps nothing.
    assert_eq!(ev.liquidated_account_value, dec!(-114.560355));
    assert_eq!(ev.balance_adjustment, dec!(0.000355));
    let f = fills_of(&fx).remove(0);
    assert_eq!((f.px, f.fee), (dec!(49145.6), dec!(0)));
    assert_eq!(f.liquidation.unwrap().method, LiquidationMethod::Backstop);
    let s = h.e.clearinghouse_state(A);
    assert!(s.asset_positions.is_empty());
    assert_eq!(s.margin_summary.account_value, dec!(0));
}

#[test]
fn a_book_that_cannot_absorb_the_liquidation_hands_it_to_the_backstop() {
    let mut h = H::new();
    long_0_1(&mut h);
    btc_book(
        &mut h,
        2000,
        &[(dec!(30000), dec!(5))],
        &[(dec!(49800), dec!(1))],
    );
    // Equity 55.439645, maintenance 62.125, two thirds 41.4167: a book liquidation first. The
    // sell is bounded at 0.8 × the touch mid 39900 plus a tick, 31921; the only bid is below.
    let fx = mark(&mut h, BTC, 3000, dec!(49700));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.method, LiquidationMethod::Backstop);
    // The backstop takes the 0.1 at 49700 − 554.39645 = 49145.60355, rounded to 49145.6: the
    // closing loss overshoots the equity by 0.000355, which is written off.
    let f = fills_of(&fx).remove(0);
    assert_eq!(
        (f.px, f.dir.as_str()),
        (dec!(49145.6), "Liquidated Cross Long")
    );
    assert!(!f.crossed);
    assert_eq!(ev.balance_adjustment, dec!(0.000355));
    let rejected = updates_of(&fx).into_iter().any(|o| {
        o.status == OrderStatus::MarketOrderNoLiquidityRejected && o.liquidation.is_some()
    });
    assert!(rejected);
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(0)
    );
}

#[test]
fn large_positions_are_liquidated_a_fifth_at_a_time_then_in_full_during_the_cooldown() {
    let mut h = H::with(EngineConfig {
        liquidation_partial_threshold: dec!(4000),
        ..EngineConfig::default()
    });
    long_0_1(&mut h);
    btc_book(
        &mut h,
        2000,
        &[(dec!(49700), dec!(1))],
        &[(dec!(49800), dec!(1))],
    );
    let fx = mark(&mut h, BTC, 3000, dec!(49767));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.closed_ntl, dec!(0.02) * dec!(49767));
    assert_eq!(szi(&h, A, BTC), dec!(0.08));
    let until = h.e.account(A).unwrap().liq_cooldown_until;
    assert_eq!(until, Some(3000 + 30_000));
    // Inside the cooldown and between 2/3 and 1x maintenance: the whole rest goes.
    btc_book(
        &mut h,
        4000,
        &[(dec!(49450), dec!(1))],
        &[(dec!(49800), dec!(1))],
    );
    let fx = mark(&mut h, BTC, 13_000, dec!(49500));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.method, LiquidationMethod::Market);
    assert_eq!(ev.closed_ntl, dec!(0.08) * dec!(49500));
    assert_eq!(szi(&h, A, BTC), dec!(0));
}

#[test]
fn a_multi_position_cross_account_sends_every_position_in_asset_order() {
    let mut h = H::new();
    h.ev(book(
        ETH,
        1000,
        &[(dec!(1649.9), dec!(10))],
        &[(dec!(1650.0), dec!(10))],
    ));
    h.ev(ctx(ETH, 1000, dec!(1650), dec!(1650)));
    long_0_1(&mut h);
    h.place(A, ioc(ETH, Side::Bid, dec!(1650.0), dec!(1)));
    let cash = h.e.account(A).unwrap().cash;
    assert_eq!(cash, dec!(-6565.302855));
    btc_book(
        &mut h,
        2000,
        &[(dec!(49950), dec!(1))],
        &[(dec!(50100), dec!(1))],
    );
    // Cross value 84.697145 < maintenance 95.5, above two thirds of it.
    let fx = mark(&mut h, BTC, 3000, dec!(50000));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.liquidated_account_value, dec!(84.697145));
    assert_eq!(ev.method, LiquidationMethod::Market);
    // Closing BTC alone would restore the account, but mainnet sends every position in the
    // same pass, by asset id (BTC 0, then ETH 1).
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 2);
    assert_eq!((fills[0].coin.as_str(), fills[1].coin.as_str()), (BTC, ETH));
    assert!(fills[0].oid < fills[1].oid);
    assert_eq!(szi(&h, A, BTC), dec!(0));
    assert_eq!(szi(&h, A, ETH), dec!(0));
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());
}

#[test]
fn an_isolated_position_is_liquidated_while_the_cross_account_survives() {
    let mut h = H::new();
    h.ev(book(
        ETH,
        1000,
        &[(dec!(1649.9), dec!(10))],
        &[(dec!(1650.0), dec!(10))],
    ));
    h.ev(ctx(ETH, 1000, dec!(1650), dec!(1650)));
    h.open(A, dec!(1000));
    lev(&mut h, A, BTC, 20, false);
    h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    h.place(A, ioc(ETH, Side::Bid, dec!(1650.0), dec!(0.1)));
    let eth_order = h.resting(A, limit(ETH, Side::Bid, dec!(1500.0), dec!(0.1), Tif::Gtc));
    let btc_order = h.resting(A, limit(BTC, Side::Bid, dec!(50000), dec!(0.001), Tif::Gtc));
    let liq = h.e.clearinghouse_state(A).asset_positions[0]
        .liquidation_px
        .unwrap();
    assert_eq!(liq.round_dp(2), dec!(56873.97));
    btc_book(
        &mut h,
        2000,
        &[(dec!(56800), dec!(1))],
        &[(dec!(57000), dec!(1))],
    );
    assert!(liqs(&mark(&mut h, BTC, 2500, dec!(56874))).is_empty());
    let cash_before = h.e.account(A).unwrap().cash;
    let fx = mark(&mut h, BTC, 3000, dec!(56873));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.isolated_coin.as_deref(), Some(BTC));
    let f = fills_of(&fx).remove(0);
    assert_eq!(f.dir, "Close Long");
    assert_eq!(h.status(A, btc_order), OrderStatus::LiquidatedCanceled);
    assert_eq!(h.status(A, eth_order), OrderStatus::Open);
    assert_eq!(szi(&h, A, ETH), dec!(0.1));
    // Released isolated equity at 56800: -5616.305 + 5680 = 63.695, less the 2.556 fee.
    assert_eq!(
        h.e.account(A).unwrap().cash - cash_before,
        dec!(63.695) - dec!(2.556)
    );
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.asset_positions.len(), 1);
    assert_eq!(s.margin_summary, s.cross_margin_summary);
}

// =============================================================================================
// Auto-deleveraging (trading-rules 11.3 step 4)
// =============================================================================================

const C: &str = "0x00000000000000000000000000000000000000cc";

/// A long 0.1 BTC (section 11.4); B (10000 USDC) short 0.03 and C (20000 USDC) short 0.05, both
/// sold at 59118. B also rests a reduce-only buy that ADL leaves with nothing to reduce.
/// ADL is off by default (mainnet's vault takes bankrupt accounts); these tests turn it on.
fn adl_engine() -> H {
    H::with(EngineConfig {
        auto_deleverage: true,
        ..EngineConfig::default()
    })
}

fn adl_setup(h: &mut H) -> Oid {
    long_0_1(h);
    h.open(B, dec!(10000));
    h.open(C, dec!(20000));
    h.place(B, ioc(BTC, Side::Ask, dec!(59118), dec!(0.03)));
    h.place(C, ioc(BTC, Side::Ask, dec!(59118), dec!(0.05)));
    let mut ro = limit(BTC, Side::Bid, dec!(50000), dec!(0.03), Tif::Gtc);
    ro.reduce_only = true;
    h.resting(B, ro)
}

#[test]
fn a_negative_backstop_auto_deleverages_the_best_ranked_opposite_positions_at_the_mark() {
    let mut h = adl_engine();
    let ro = adl_setup(&mut h);
    // Opening fees: B 1773.54 x 0.00045 = 0.798093, C 2955.9 x 0.00045 = 1.330155.
    assert_eq!(h.e.account(B).unwrap().cash, dec!(11772.741907));
    assert_eq!(h.e.account(C).unwrap().cash, dec!(22954.569845));
    let fx = mark(&mut h, BTC, 3000, dec!(48000));

    // A's equity at 48000 is -114.560355: the backstop, with ADL.
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.method, LiquidationMethod::Backstop);
    assert_eq!(ev.liquidated_account_value, dec!(-114.560355));
    assert_eq!(ev.balance_adjustment, dec!(114.560355));
    assert_eq!(ev.closed_ntl, dec!(4800));

    // Ranks at 48000: B (59118/48000) x 1440 / 10332.741907 = 0.17164,
    // C (59118/48000) x 2400 / 20554.569845 = 0.14381. B goes first, then C, then the vault.
    assert_eq!(
        policy::adl_rank(
            false,
            dec!(48000),
            dec!(59118),
            dec!(1440),
            dec!(10332.741907)
        )
        .unwrap()
        .round_dp(5),
        dec!(0.17164)
    );
    assert_eq!(
        policy::adl_rank(
            false,
            dec!(48000),
            dec!(59118),
            dec!(2400),
            dec!(20554.569845)
        )
        .unwrap()
        .round_dp(5),
        dec!(0.14381)
    );
    let fills: Vec<(String, Fill)> = fx
        .iter()
        .filter_map(|e| match e {
            Effect::Fill { account, fill } => Some((account.clone(), fill.clone())),
            _ => None,
        })
        .collect();
    let seen: Vec<(&str, Decimal, Decimal)> = fills
        .iter()
        .map(|(a, f)| (a.as_str(), f.sz, f.px))
        .collect();
    assert_eq!(
        seen,
        vec![
            (A, dec!(0.03), dec!(48000)),
            (B, dec!(0.03), dec!(48000)),
            (A, dec!(0.05), dec!(48000)),
            (C, dec!(0.05), dec!(48000)),
            (A, dec!(0.02), dec!(48000)),
        ]
    );
    let b = &fills[1].1;
    assert_eq!(b.dir, "Auto-Deleveraging");
    assert_eq!(b.side, Side::Bid);
    assert_eq!(b.start_position, dec!(-0.03));
    assert_eq!(b.closed_pnl, dec!(333.54));
    assert_eq!(b.fee, dec!(0));
    assert!(!b.crossed);
    let l = b.liquidation.clone().unwrap();
    assert_eq!(
        (l.liquidated_user.as_str(), l.mark_px, l.method),
        (A, dec!(48000), LiquidationMethod::Adl)
    );
    assert_eq!(l.method.as_str(), "adl");
    assert_eq!(fills[3].1.closed_pnl, dec!(555.9));
    for (_, f) in fills.iter().filter(|(a, _)| a == A) {
        assert_eq!(f.dir, "Liquidated Cross Long");
        assert_eq!(f.fee, dec!(0));
        assert_eq!(
            f.liquidation.as_ref().unwrap().method,
            LiquidationMethod::Backstop
        );
    }
    assert_eq!(fills[0].1.closed_pnl, dec!(-333.57));

    // Counterparties are flat at their mark value: realised PnL = the unrealised PnL they had.
    assert_eq!(szi(&h, B, BTC), dec!(0));
    assert_eq!(szi(&h, C, BTC), dec!(0));
    assert_eq!(h.e.account(B).unwrap().cash, dec!(10332.741907));
    assert_eq!(h.e.account(C).unwrap().cash, dec!(20554.569845));
    assert_eq!(
        h.e.clearinghouse_state(B).margin_summary.account_value,
        dec!(10332.741907)
    );
    // B's reduce-only buy has nothing to reduce: canceled, but not reported as nonUserCancel.
    assert_eq!(h.status(B, ro), OrderStatus::ReduceOnlyCanceled);
    assert!(!policy::non_user_cancel(OrderStatus::ReduceOnlyCanceled));
    // ADL orders are recorded like liquidation orders.
    let b_hist = h.e.historical_orders(B, 10);
    assert!(
        b_hist
            .iter()
            .any(|o| o.status == OrderStatus::Filled && o.liquidation.is_some())
    );
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(0)
    );
}

#[test]
fn a_backstop_with_equity_left_goes_to_the_vault_alone() {
    let mut h = H::new();
    adl_setup(&mut h);
    // Equity at 49200: 997.339645 - 991.9 = 5.439645 >= 0, below 2/3 of maintenance 61.5.
    let fx = mark(&mut h, BTC, 3000, dec!(49200));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.method, LiquidationMethod::Backstop);
    assert_eq!(ev.liquidated_account_value, dec!(5.439645));
    // The vault takes the long at the mark less the share of notional the equity covers:
    // 49200 × (1 − 5.439645 / 4920) = 49145.60355, rounded to 49145.6.
    assert_eq!(ev.balance_adjustment, dec!(0.000355));
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 1);
    assert_eq!((fills[0].sz, fills[0].px), (dec!(0.1), dec!(49145.6)));
    assert_eq!(fills[0].dir, "Liquidated Cross Long");
    assert_eq!(fills[0].fee, dec!(0));
    assert_eq!(szi(&h, B, BTC), dec!(-0.03));
    assert_eq!(szi(&h, C, BTC), dec!(-0.05));
}

#[test]
fn an_isolated_bankrupt_position_deleverages_without_touching_the_cross_balance() {
    let mut h = adl_engine();
    h.open(A, dec!(1000));
    lev(&mut h, A, BTC, 20, false);
    h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    h.open(B, dec!(10000));
    h.place(B, ioc(BTC, Side::Ask, dec!(59118), dec!(0.2)));
    let cross_before = h.e.account(A).unwrap().cash;
    // Isolated equity at 56000: 295.595 - 311.9 = -16.305: ADL against B's larger short.
    let fx = mark(&mut h, BTC, 3000, dec!(56000));
    let ev = liqs(&fx).remove(0);
    assert_eq!(ev.isolated_coin.as_deref(), Some(BTC));
    assert_eq!(ev.liquidated_account_value, dec!(-16.305));
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].dir, "Liquidated Isolated Long");
    assert_eq!(fills[1].dir, "Auto-Deleveraging");
    assert_eq!((fills[1].sz, fills[1].px), (dec!(0.1), dec!(56000)));
    assert_eq!(fills[1].closed_pnl, dec!(311.8));
    assert_eq!(szi(&h, B, BTC), dec!(-0.1));
    assert_eq!(szi(&h, A, BTC), dec!(0));
    // The isolated margin is gone; the cross balance is as it was.
    assert_eq!(h.e.account(A).unwrap().cash, cross_before);
    assert_eq!(ev.balance_adjustment, dec!(16.305));
}

// =============================================================================================
// topUpIsolatedOnlyMargin
// =============================================================================================

fn top_up(h: &mut H, account: &str, coin: &str, leverage: Decimal) -> CommandOutcome {
    h.cmd(
        account,
        Command::TopUpIsolatedOnlyMargin {
            coin: coin.into(),
            leverage,
        },
    )
    .0
}

#[test]
fn top_up_isolated_margin_targets_a_leverage_at_the_mark() {
    let mut h = H::new();
    // Only strict-isolated assets take a top-up (the node's `Asset not strict isolated`); BTC is
    // made one here so the worked numbers stay those of section 11.4.
    let mut assets = metas();
    assets[0].only_isolated = true;
    h.ev(MarketEvent::Meta {
        time_ms: 1500,
        assets,
    });
    h.open(A, dec!(1000));
    assert_eq!(
        top_up(&mut h, A, ETH, dec!(10)),
        CommandOutcome::Error(policy::ERR_NOT_STRICT_ISOLATED.into())
    );
    assert_eq!(
        top_up(&mut h, A, BTC, dec!(10)),
        CommandOutcome::Error(policy::ERR_NO_ISOLATED_POSITION.into())
    );
    lev(&mut h, A, BTC, 20, false);
    h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    let used = |h: &H| h.e.clearinghouse_state(A).asset_positions[0].margin_used;
    assert_eq!(used(&h), dec!(295.595));
    for bad in [dec!(0), dec!(41)] {
        assert_eq!(
            top_up(&mut h, A, BTC, bad),
            CommandOutcome::Error(policy::ERR_INVALID_LEVERAGE.into())
        );
    }
    // A leverage under 1 is valid (the nktkas SDK's testnet test sends "0.5"): here it asks for
    // 11823.8 of margin, more than the cross account has.
    assert_eq!(
        top_up(&mut h, A, BTC, dec!(0.5)),
        CommandOutcome::Error(policy::ERR_ISOLATED_MARGIN.into())
    );
    // 10x at mark 59119: 591.19 needed, 295.595 added from the cross balance.
    assert_eq!(top_up(&mut h, A, BTC, dec!(10)), CommandOutcome::Default);
    assert_eq!(used(&h), dec!(591.19));
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.cross_margin_summary.account_value, dec!(406.149645));
    assert_eq!(s.margin_summary.account_value, dec!(997.339645));
    // Already at or below the target leverage: nothing moves (a top-up never removes).
    assert_eq!(top_up(&mut h, A, BTC, dec!(20)), CommandOutcome::Default);
    assert_eq!(used(&h), dec!(591.19));
    // Mark 58000: equity 591.19 - 111.9 = 479.29; 10x needs 580, so 100.71 more.
    mark(&mut h, BTC, 2000, dec!(58000));
    assert_eq!(top_up(&mut h, A, BTC, dec!(10)), CommandOutcome::Default);
    assert_eq!(used(&h), dec!(580));
    // Fractional: 5800 / 7.5 = 773.3333..., the amount rounded up to 193.333334.
    assert_eq!(top_up(&mut h, A, BTC, dec!(7.5)), CommandOutcome::Default);
    assert_eq!(used(&h), dec!(773.333334));
    // 1x needs 5026.666666 more than the cross account can give: refused whole.
    assert_eq!(
        top_up(&mut h, A, BTC, dec!(1)),
        CommandOutcome::Error(policy::ERR_ISOLATED_MARGIN.into())
    );
    assert_eq!(used(&h), dec!(773.333334));
    assert_eq!(
        policy::top_up_amount(dec!(5800), dec!(773.333334), dec!(7.5)),
        dec!(0)
    );
}

// =============================================================================================
// Determinism and snapshots
// =============================================================================================

fn scripted() -> (H, Vec<Effect>) {
    let mut h = H::with(EngineConfig {
        liquidation_partial_threshold: dec!(4000),
        ..EngineConfig::default()
    });
    long_0_1(&mut h);
    h.open(B, dec!(5000));
    lev(&mut h, B, BTC, 10, false);
    h.place(B, ioc(BTC, Side::Ask, dec!(59118), dec!(0.05)));
    bracket(
        &mut h,
        B,
        vec![
            limit(BTC, Side::Ask, dec!(60000), dec!(0.05), Tif::Gtc),
            trig(Side::Bid, dec!(0.05), dec!(55000), Tpsl::Tp, true),
        ],
    );
    h.resting(A, trig(Side::Ask, dec!(0.05), dec!(45000), Tpsl::Sl, true));
    btc_book(
        &mut h,
        2000,
        &[(dec!(49700), dec!(1))],
        &[(dec!(49800), dec!(1))],
    );
    mark(&mut h, BTC, 3000, dec!(49767));
    let fx = h.fx.clone();
    (h, fx)
}

#[test]
fn determinism_and_snapshot_round_trip_with_the_new_state() {
    let (a, fx_a) = scripted();
    let (b, fx_b) = scripted();
    assert_eq!(fx_a, fx_b);
    assert_eq!(a.e, b.e);
    // There is something to snapshot: a cooldown, an isolated position, waiting children.
    assert!(a.e.account(A).unwrap().liq_cooldown_until.is_some());
    assert!(a.e.is_isolated(B, BTC));
    let json = serde_json::to_string(&a.e).unwrap();
    let restored: Engine = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, a.e);
    let mut x = a;
    let mut y = H {
        e: restored,
        req: x.req,
        fx: Vec::new(),
    };
    let tail = [
        book(
            BTC,
            5000,
            &[(dec!(49450), dec!(1))],
            &[(dec!(49800), dec!(1))],
        ),
        ctx(BTC, 6000, dec!(49500), dec!(49500)),
        trade(BTC, 7000, dec!(60100), dec!(1), Side::Bid),
        ctx(BTC, 8000, dec!(54000), dec!(54000)),
    ];
    for ev in tail {
        assert_eq!(x.ev(ev.clone()), y.ev(ev));
    }
    assert_eq!(x.e, y.e);
}

/// The node's mid-price builder (`policy::mid_market_px`): 1.2 / 0.8 of the touch midpoint on
/// the price grid, a sell one tick up. Mainnet's BTC liquidation buy of 2026-12-16 had `limitPx`
/// 53679 at mark 44733: the mid of 44732 / 44733 gives it, the mark alone would give 53680.
#[test]
fn liquidation_orders_are_priced_from_the_touch_midpoint() {
    assert_eq!(
        policy::mid_market_px(Side::Bid, dec!(44732), dec!(44733), dec!(0.2), 5),
        dec!(53679)
    );
    assert_eq!(
        policy::bounded_market_px(Side::Bid, dec!(44733), dec!(0.2), 5),
        dec!(53680)
    );
    // A sell adds a whole tick even on the grid: mid 25000 × 0.97 = 24250 → 24251.
    assert_eq!(
        policy::mid_market_px(Side::Ask, dec!(24999), dec!(25001), dec!(0.03), 4),
        dec!(24251)
    );
    // At most 6 − szDecimals decimals: PUMP (0), mid 0.0024445 × 1.2 = 0.0029334 → 0.002933.
    assert_eq!(
        policy::mid_market_px(Side::Bid, dec!(0.002444), dec!(0.002445), dec!(0.2), 0),
        dec!(0.002933)
    );
}

/// A liquidation price that lands in the next margin tier uses that tier's rate and deduction.
/// Live `clearinghouseState` (2026-12-17): a cross JUP short of 943,340 at notional 178,253.5264,
/// account value 4,634,981.0808159998 and cross maintenance 1,217,980.666646, on the
/// `tiered 10x` table (5x from 3,000,000), showed `liquidationPx` `3.6178670921`.
#[test]
fn a_liquidation_price_in_the_next_tier_uses_its_deduction() {
    let jup = asset("JUP", 170, 0, 10, &[(dec!(0), 10), (dec!(3000000), 5)]);
    let szi = dec!(-943340);
    let mark = dec!(178253.5264) / dec!(943340);
    let avail = dec!(4634981.0808159998) - dec!(1217980.666646);
    let px = rules::liquidation_px(&jup, szi, mark, avail).unwrap();
    assert_eq!(px.round_dp(10), dec!(3.6178670921));
}

/// The backstop price is cut down to the asset's decimals, not rounded to nearest: mainnet's STRK
/// short and ARB long of one account (marks 0.06663 and 0.10896) were taken at 0.0685 and 0.10588,
/// which one share gives only when both prices are truncated.
#[test]
fn backstop_prices_are_truncated_to_the_price_decimals() {
    let share = dec!(0.0282);
    // 0.06663 × 1.0282 = 0.068508966; 0.10896 × 0.9718 = 0.105887328.
    assert_eq!(
        policy::backstop_px(false, dec!(0.06663), share, 1),
        dec!(0.0685)
    );
    assert_eq!(
        policy::backstop_px(true, dec!(0.10896), share, 1),
        dec!(0.10588)
    );
}

/// `withdrawable` keeps `max(initial margin, 10% of notional)` back per position on the first
/// dex, not once over the account (policy `transfer_margin`): a 40x BTC long counts its 10%, a 3x
/// ETH long its initial margin.
#[test]
fn withdrawable_takes_the_ten_percent_floor_per_position() {
    let mut h = H::new();
    h.ev(book(
        ETH,
        1000,
        &[(dec!(2999), dec!(5))],
        &[(dec!(3000), dec!(5))],
    ));
    h.ev(ctx(ETH, 1000, dec!(3000), dec!(3000)));
    h.open(A, dec!(10000));
    for (coin, leverage) in [(BTC, 40), (ETH, 3)] {
        let (o, _) = h.cmd(
            A,
            Command::UpdateLeverage {
                coin: coin.into(),
                is_cross: true,
                leverage,
            },
        );
        assert_eq!(o, CommandOutcome::Default, "{coin}");
    }
    let (st, _) = h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.1)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    let (st, _) = h.place(A, ioc(ETH, Side::Bid, dec!(3000), dec!(1)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    let s = h.e.clearinghouse_state(A);
    // BTC: 0.1 × 59119 = 5911.9, 40x margin 147.7975 < 10% 591.19. ETH: 3000, 3x margin 1000.
    let value = |c: &str| {
        s.asset_positions
            .iter()
            .find(|p| p.coin == c)
            .map(|p| p.position_value)
            .expect("position")
    };
    assert_eq!((value(BTC), value(ETH)), (dec!(5911.9), dec!(3000)));
    assert_eq!(
        s.withdrawable,
        s.cross_margin_summary.account_value - dec!(591.19) - dec!(1000)
    );
    // The account-wide max(1147.7975, 891.19) would have left 443.39 more.
}
