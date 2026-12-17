//! Price band, maximum order value, open-interest caps, `always_place` on modify, and fee tiers
//! with staking and referral discounts (`docs/spec/trading-rules.md` sections 4 and 7,
//! `docs/spec/exchange.md` 11.5). Every number is worked out by hand from the spec.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::Side;
use sb_engine::*;

const BAND: &str = "Order price cannot be more than 80% away from the reference price";
const OI_INCREASE: &str = "Order would increase open interest while open interest is capped";
const OI_AGGRESSIVE: &str =
    "Order rejected due to price more aggressive than oracle while at open interest cap";
const MS_PER_DAY: u64 = 86_400_000;

fn order_cmd(orders: Vec<OrderRequest>) -> Command {
    Command::Order {
        orders,
        grouping: Grouping::Na,
        builder: None,
    }
}

/// The error message and oid of a rejected single order.
fn rejected(h: &mut H, account: &str, order: OrderRequest) -> (String, Oid) {
    match h.place(account, order).0 {
        PlaceStatus::Error {
            message,
            oid: Some(oid),
        } => (message, oid),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn modify(h: &mut H, target: OrderRef, order: OrderRequest, always_place: bool) -> PlaceStatus {
    match h
        .cmd(
            A,
            Command::Modify(ModifyRequest {
                target,
                order,
                always_place,
            }),
        )
        .0
    {
        CommandOutcome::Modify(mut v) if v.len() == 1 => v.remove(0),
        other => panic!("unexpected outcome {other:?}"),
    }
}

// =============================================================================================
// 4.1 Price band: mark 59119. Below, 80% of the mark (47295.2) gives 11823.8; above, the order
// price may be up to 5x the mark ("80% away" measured from the order price): 295595
// =============================================================================================

#[test]
fn price_band_is_eighty_percent_of_the_mark_and_rejects_the_whole_request() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    // The passive side is not bounded: a sell far above the asks and a buy far below the bids
    // rest (mainnet rests SOL bids at 0.09x).
    h.resting(
        A,
        limit(BTC, Side::Ask, dec!(600000), dec!(0.001), Tif::Gtc),
    );
    h.resting(A, limit(BTC, Side::Bid, dec!(5000), dec!(0.002), Tif::Gtc));
    // The aggressive side: a buy up to 5x the mark (59119) passes the band, above it is refused;
    // a sell must stay strictly above 0.2x.
    assert!(!policy::outside_price_band(
        Side::Bid,
        dec!(295595),
        dec!(59119)
    ));
    assert!(!policy::outside_price_band(
        Side::Ask,
        dec!(11824),
        dec!(59119)
    ));
    for (side, px) in [(Side::Bid, dec!(295596)), (Side::Ask, dec!(11823))] {
        let (o, fx) = h.cmd(
            A,
            order_cmd(vec![limit(BTC, side, px, dec!(0.001), Tif::Gtc)]),
        );
        assert_eq!(o, CommandOutcome::Error(BAND.into()), "{px}");
        assert!(
            updates_of(&fx).is_empty(),
            "a pre-validation error records no order"
        );
    }
    // One bad order fails the whole batch: the good one is not placed either.
    let open_before = h.e.open_orders(A).len();
    let (o, _) = h.cmd(
        A,
        order_cmd(vec![
            limit(BTC, Side::Bid, dec!(59000), dec!(0.001), Tif::Gtc),
            limit(BTC, Side::Ask, dec!(10000), dec!(0.001), Tif::Gtc),
        ]),
    );
    assert_eq!(o, CommandOutcome::Error(BAND.into()));
    assert_eq!(h.e.open_orders(A).len(), open_before);
    // Modify is checked the same way, and the original stays.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.001), Tif::Gtc));
    let (o, _) = h.cmd(
        A,
        Command::BatchModify {
            modifies: vec![ModifyRequest {
                target: OrderRef::Oid(oid),
                order: limit(BTC, Side::Bid, dec!(300000), dec!(0.001), Tif::Gtc),
                always_place: false,
            }],
        },
    );
    assert_eq!(o, CommandOutcome::Error(BAND.into()));
    assert_eq!(h.status(A, oid), OrderStatus::Open);
}

#[test]
fn price_band_reference_prefers_mark_then_oracle() {
    assert_eq!(
        policy::band_reference_px(Some(dec!(1)), Some(dec!(2)), Some(dec!(3))),
        Some(dec!(1))
    );
    assert_eq!(
        policy::band_reference_px(None, Some(dec!(2)), Some(dec!(3))),
        Some(dec!(2))
    );
    // A buy: up to 5x inclusive. A sell: above 0.2x, strictly (the node's lower edge).
    assert!(!policy::outside_price_band(Side::Bid, dec!(500), dec!(100)));
    assert!(policy::outside_price_band(
        Side::Bid,
        dec!(500.01),
        dec!(100)
    ));
    assert!(!policy::outside_price_band(
        Side::Ask,
        dec!(20.01),
        dec!(100)
    ));
    assert!(policy::outside_price_band(Side::Ask, dec!(20), dec!(100)));
    // The passive side is never outside.
    assert!(!policy::outside_price_band(Side::Bid, dec!(1), dec!(100)));
    assert!(!policy::outside_price_band(
        Side::Ask,
        dec!(100000),
        dec!(100)
    ));
}

/// The node's exemption test admits eight hard-coded accounts (HLP among them) without the band;
/// everyone else is still checked.
#[test]
fn hard_coded_accounts_skip_the_perp_price_band() {
    let mut h = H::new();
    let hlp = "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303";
    h.open(hlp, dec!(100000));
    h.open(A, dec!(100000));
    let far = || {
        order_cmd(vec![limit(
            BTC,
            Side::Bid,
            dec!(300000),
            dec!(0.001),
            Tif::Ioc,
        )])
    };
    assert_eq!(h.cmd(A, far()).0, CommandOutcome::Error(BAND.into()));
    assert_ne!(h.cmd(hlp, far()).0, CommandOutcome::Error(BAND.into()));
    assert!(policy::PRICE_BAND_EXEMPT.contains(&hlp));
}

// =============================================================================================
// 4.2 Maximum order value
// =============================================================================================

#[test]
fn max_order_value_by_asset_leverage() {
    // Rows of `maxMarketOrderNtls`; limit cap is 10x.
    for (lev, market, cap) in [
        (40, true, dec!(30000000)),
        (25, false, dec!(300000000)),
        (24, true, dec!(5000000)),
        (20, false, dec!(50000000)),
        (10, true, dec!(2000000)),
        (19, false, dec!(20000000)),
        (5, true, dec!(500000)),
        (3, false, dec!(5000000)),
    ] {
        assert_eq!(policy::max_order_value(lev, market), cap, "{lev} {market}");
    }
}

#[test]
fn max_order_value_rejects_with_the_cap() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    // BTC (40x): IOC cap $30M. 508 x 59119 = 30032452 is over; 507 x 59119 = 29973333 is not,
    // so it reaches the margin check instead.
    let (msg, oid) = rejected(
        &mut h,
        A,
        limit(BTC, Side::Bid, dec!(59119), dec!(508), Tif::Ioc),
    );
    assert_eq!(msg, "Order value too large. Max is $30000000.");
    assert_eq!(h.status(A, oid), OrderStatus::Rejected);
    assert_eq!(
        h.err(A, limit(BTC, Side::Bid, dec!(59119), dec!(507), Tif::Ioc)),
        "Insufficient margin to place order. asset=0"
    );
    // GTC gets the limit cap, $300M: 5075 x 59119 = 300028925.
    assert_eq!(
        h.err(A, limit(BTC, Side::Ask, dec!(59119), dec!(5075), Tif::Gtc)),
        "Order value too large. Max is $300000000."
    );
    // ENA (10x): IOC cap $2M. 2000001 x 1 is over by a dollar.
    assert_eq!(
        h.err(A, limit("ENA", Side::Bid, dec!(1), dec!(2000001), Tif::Ioc)),
        "Order value too large. Max is $2000000."
    );
}

// =============================================================================================
// 5 / 13.3 Open-order cap
// =============================================================================================

/// "When an order is placed with at least 1000 other open orders by the same user, it will be
/// rejected if it is reduce-only or a trigger order" (rate-limits docs). With $5M of volume the
/// cap is 1001, so a plain limit order still fits where a trigger order does not.
#[test]
fn trigger_orders_are_refused_at_1000_open_orders() {
    let mut h = H::new();
    h.open(A, dec!(10000000));
    with_volume(&mut h, &[], Some(dec!(5000000)));
    for i in 0..1000u32 {
        let px = dec!(50000) - Decimal::from(i);
        h.resting(A, limit(BTC, Side::Bid, px, dec!(0.001), Tif::Gtc));
    }
    let stop_buy = OrderRequest {
        kind: OrderKind::Trigger {
            is_market: true,
            trigger_px: dec!(65000),
            tpsl: Tpsl::Sl,
        },
        ..limit(BTC, Side::Bid, dec!(65000), dec!(0.001), Tif::Gtc)
    };
    assert_eq!(h.err(A, stop_buy.clone()), policy::ERR_TOO_MANY_OPEN_ORDERS);
    let reduce_only = OrderRequest {
        reduce_only: true,
        ..limit(BTC, Side::Ask, dec!(60000), dec!(0.001), Tif::Gtc)
    };
    assert_eq!(h.err(A, reduce_only), policy::ERR_TOO_MANY_OPEN_ORDERS);
    // The 1001st plain order fits the volume-raised cap; the next one does not.
    h.resting(A, limit(BTC, Side::Bid, dec!(48000), dec!(0.001), Tif::Gtc));
    assert_eq!(
        h.err(A, limit(BTC, Side::Bid, dec!(47999), dec!(0.001), Tif::Gtc)),
        policy::ERR_TOO_MANY_OPEN_ORDERS
    );
    // Below 1000 open orders a trigger order rests again.
    let first = h.e.open_orders(A)[0].oid;
    let (o, _) = h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(BTC.into(), first)],
        },
    );
    assert_eq!(o, CommandOutcome::Cancel(vec![CancelStatus::Success]));
    let (o, _) = h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(BTC.into(), h.e.open_orders(A)[0].oid)],
        },
    );
    assert_eq!(o, CommandOutcome::Cancel(vec![CancelStatus::Success]));
    h.resting(A, stop_buy);
}

// =============================================================================================
// 4.3 Open-interest caps
// =============================================================================================

#[test]
fn open_interest_cap_blocks_increases_flips_and_aggressive_closes() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    // Long 0.1 @ 59119, a resting bid that would add to it and a reduce-only ask.
    h.place(A, limit(BTC, Side::Bid, dec!(62074), dec!(0.1), Tif::Ioc));
    let adds = h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc));
    let mut ro = limit(BTC, Side::Ask, dec!(60000), dec!(0.05), Tif::Gtc);
    ro.reduce_only = true;
    let reduces = h.resting(A, ro);

    let (o, _) = h.cmd(
        A,
        Command::SetOpenInterestCapped {
            coins: vec![BTC.into()],
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    assert_eq!(h.status(A, adds), OrderStatus::OpenInterestCapCanceled);
    assert_eq!(h.status(A, reduces), OrderStatus::Open);
    assert!(h.e.open_interest_capped().contains(BTC));

    // Growing the long.
    let (msg, oid) = rejected(
        &mut h,
        A,
        limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc),
    );
    assert_eq!(msg, OI_INCREASE);
    assert_eq!(
        h.status(A, oid),
        OrderStatus::PositionIncreaseAtOpenInterestCapRejected
    );
    // Flipping it: sell 0.3 against long 0.1.
    let (msg, oid) = rejected(
        &mut h,
        A,
        limit(BTC, Side::Ask, dec!(59150), dec!(0.3), Tif::Gtc),
    );
    assert_eq!(msg, OI_INCREASE);
    assert_eq!(
        h.status(A, oid),
        OrderStatus::PositionFlipAtOpenInterestCapRejected
    );
    // Closing below the oracle (59149.6) is too aggressive.
    let (msg, oid) = rejected(
        &mut h,
        A,
        limit(BTC, Side::Ask, dec!(59149), dec!(0.05), Tif::Gtc),
    );
    assert_eq!(msg, OI_AGGRESSIVE);
    assert_eq!(
        h.status(A, oid),
        OrderStatus::TooAggressiveAtOpenInterestCapRejected
    );
    // At or above the oracle it rests.
    h.resting(A, limit(BTC, Side::Ask, dec!(59150), dec!(0.05), Tif::Gtc));
    // Only the listed coins are capped.
    assert!(!h.e.open_interest_capped().contains(ETH));

    // Lifting the cap allows increases again.
    h.cmd(A, Command::SetOpenInterestCapped { coins: vec![] });
    h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc));
}

#[test]
fn open_interest_cap_list_creates_no_account() {
    let mut h = H::new();
    let (o, _) = h.cmd(
        "0x0000000000000000000000000000000000000000",
        Command::SetOpenInterestCapped {
            coins: vec!["CANTO".into()],
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    assert!(!h.e.has_account("0x0000000000000000000000000000000000000000"));
}

// =============================================================================================
// exchange.md 11.5: always_place
// =============================================================================================

#[test]
fn modify_with_always_place_places_even_when_the_target_is_gone() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let order = limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc);
    match modify(&mut h, OrderRef::Oid(999_999), order.clone(), false) {
        PlaceStatus::Error { message, oid: None } => {
            assert_eq!(message, "Cannot modify canceled or filled order")
        }
        other => panic!("{other:?}"),
    }
    let new = match modify(&mut h, OrderRef::Oid(999_999), order, true) {
        PlaceStatus::Resting { oid, .. } => oid,
        other => panic!("{other:?}"),
    };
    assert_eq!(h.status(A, new), OrderStatus::Open);
    // With always_place an executable replacement takes liquidity as sent.
    let old = h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc));
    let filled = modify(
        &mut h,
        OrderRef::Oid(old),
        limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Gtc),
        true,
    );
    assert!(matches!(filled, PlaceStatus::Filled { .. }), "{filled:?}");
}

#[test]
fn modify_without_always_place_must_be_passive() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let old = h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc));
    // Trigger and IOC replacements are refused; the original stays.
    let trigger = OrderRequest {
        kind: OrderKind::Trigger {
            is_market: true,
            trigger_px: dec!(60000),
            tpsl: Tpsl::Sl,
        },
        ..limit(BTC, Side::Bid, dec!(60000), dec!(0.01), Tif::Gtc)
    };
    for order in [
        trigger,
        limit(BTC, Side::Bid, dec!(59001), dec!(0.01), Tif::Ioc),
    ] {
        match modify(&mut h, OrderRef::Oid(old), order, false) {
            PlaceStatus::Error { message, oid: None } => assert_eq!(
                message,
                "Modify without always_place requires a non-trigger order with TIF Alo or Gtc."
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(h.status(A, old), OrderStatus::Open);
    }
    // A passive GTC is placed with its TIF overridden to ALO.
    let new = match modify(
        &mut h,
        OrderRef::Oid(old),
        limit(BTC, Side::Bid, dec!(59001), dec!(0.01), Tif::Gtc),
        false,
    ) {
        PlaceStatus::Resting { oid, .. } => oid,
        other => panic!("{other:?}"),
    };
    let row = h.e.order_status(A, &OrderRef::Oid(new)).expect("order");
    assert_eq!((row.tif, row.status), (Tif::Alo, OrderStatus::Open));
    // An executable GTC gets the post-only rejection (best bid 59118, best ask 59119).
    match modify(
        &mut h,
        OrderRef::Oid(new),
        limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Gtc),
        false,
    ) {
        PlaceStatus::Error { message, .. } => assert_eq!(
            message,
            "Post only order would have immediately matched, bbo was 59118@59119."
        ),
        other => panic!("{other:?}"),
    }
}

// =============================================================================================
// 7.1 / 7.2 Fee tiers, staking and referral discounts
// =============================================================================================

/// Rewrite one account's stored volume through a snapshot round trip (state is plain data).
fn with_volume(h: &mut H, days: &[(u64, Decimal)], cum_vlm: Option<Decimal>) {
    let mut v = serde_json::to_value(&h.e).expect("snapshot");
    let acct = &mut v["accounts"][A];
    let map: serde_json::Map<String, serde_json::Value> = days
        .iter()
        .map(|(d, x)| (d.to_string(), serde_json::json!([x.to_string(), "0"])))
        .collect();
    acct["daily_vlm"] = serde_json::Value::Object(map);
    if let Some(c) = cum_vlm {
        acct["cum_vlm"] = serde_json::json!(c.to_string());
    }
    h.e = serde_json::from_value(v).expect("restore");
}

/// Move the BTC market to UTC day `day` with the default book and mark.
fn btc_on_day(h: &mut H, day: u64) -> u64 {
    let t = day * MS_PER_DAY + 1000;
    h.ev(book(
        BTC,
        t,
        &[(dec!(59118), dec!(1.0)), (dec!(59117), dec!(2.0))],
        &[(dec!(59119), dec!(0.5)), (dec!(59120), dec!(1.0))],
    ));
    h.ev(ctx(BTC, t, dec!(59119), dec!(59149.6)));
    t
}

fn taker_fee_of_0_1_btc(h: &mut H) -> Decimal {
    let (_, fx) = h.place(A, limit(BTC, Side::Bid, dec!(62074), dec!(0.1), Tif::Ioc));
    let f = fills_of(&fx);
    assert_eq!((f.len(), f[0].px, f[0].sz), (1, dec!(59119), dec!(0.1)));
    f[0].fee
}

#[test]
fn volume_tier_uses_the_fourteen_completed_days_before_today() {
    // Section 7.5: 0.1 BTC at 59119 = 5911.90 notional; base taker 2.660355.
    let mut h = H::new();
    h.open(A, dec!(100000));
    let today = 20;
    // Exactly $5M is not "> $5M"; today's and day 5's volume (15 days back) do not count.
    with_volume(
        &mut h,
        &[
            (5, dec!(1000000000)),
            (6, dec!(5000000)),
            (20, dec!(1000000000)),
        ],
        None,
    );
    btc_on_day(&mut h, today);
    assert_eq!(h.e.fees(A).tier, 0);
    assert_eq!(taker_fee_of_0_1_btc(&mut h), dec!(2.660355));

    // One dollar more inside the window (day 6 = today - 14): tier 1, taker 0.0004, maker
    // 0.00012. 5911.90 x 0.0004 = 2.36476.
    let mut h = H::new();
    h.open(A, dec!(100000));
    with_volume(&mut h, &[(6, dec!(5000001))], None);
    btc_on_day(&mut h, today);
    let v = h.e.fees(A);
    assert_eq!(
        (v.tier, v.user_cross_rate, v.user_add_rate),
        (1, dec!(0.0004), dec!(0.00012))
    );
    assert_eq!(taker_fee_of_0_1_btc(&mut h), dec!(2.36476));
}

#[test]
fn staking_and_referral_discounts_compose_as_in_the_live_fills() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // Silver (> 1000 HYPE) and a referral code.
    let (o, _) = h.cmd(
        A,
        Command::SetFeeDiscounts {
            hype_staked: Some(dec!(1001)),
            referred: Some(true),
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    let v = h.e.fees(A);
    // `userFees` rates are after staking, before referral: 0.00045 x 0.85, 0.00015 x 0.85.
    assert_eq!(
        (
            v.user_cross_rate,
            v.user_add_rate,
            v.staking_discount,
            v.staking_bps_of_max_supply,
            v.referral_discount
        ),
        (
            dec!(0.0003825),
            dec!(0.0001275),
            dec!(0.15),
            dec!(0.01),
            dec!(0.04)
        )
    );
    // Section 7.2's HYPE taker fill: 2824.04733 x 0.00045 x 0.96 x 0.85 = 1.03699 (truncated).
    let taker = v.user_cross_rate * (Decimal::ONE - v.referral_discount);
    assert_eq!(taker, dec!(0.0003672));
    assert_eq!(rules::fee(dec!(2824.04733), taker), dec!(1.036990));
    // The same rate on an engine fill: 5911.90 x 0.0003672 = 2.170849 (truncated from
    // 2.17084968).
    assert_eq!(taker_fee_of_0_1_btc(&mut h), dec!(2.170849));
    // A maker fill: 0.01 BTC resting at 59118 behind the 1.0 shown, then a real sell of 1.01 at
    // 59118. 591.18 x 0.00015 x 0.85 x 0.96 = 591.18 x 0.0001224 = 0.072360432 -> 0.07236.
    let bid = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.01), Tif::Gtc));
    let fx = h.ev(trade(BTC, 2000, dec!(59118), dec!(1.01), Side::Ask));
    let f = fills_of(&fx);
    assert_eq!(
        (f.len(), f[0].oid, f[0].crossed, f[0].sz),
        (1, bid, false, dec!(0.01))
    );
    assert_eq!(f[0].fee, dec!(0.07236));
}

#[test]
fn diamond_tier_six_matches_the_live_user_fees() {
    // [LIVE] userCrossRate 0.000144 = 0.00024 x (1 - 0.4); userAddRate 0.0 stays 0.
    let mut h = H::new();
    h.open(A, dec!(100000));
    with_volume(&mut h, &[(10, dec!(7000000001))], None);
    btc_on_day(&mut h, 20);
    h.cmd(
        A,
        Command::SetFeeDiscounts {
            hype_staked: Some(dec!(500001)),
            referred: None,
        },
    );
    let v = h.e.fees(A);
    assert_eq!(
        (
            v.tier,
            v.user_cross_rate,
            v.user_add_rate,
            v.staking_discount
        ),
        (6, dec!(0.000144), dec!(0), dec!(0.4))
    );
    assert_eq!(v.staking_bps_of_max_supply, dec!(5));
}

#[test]
fn referral_discount_ends_after_twenty_five_million() {
    let set = |h: &mut H| {
        h.cmd(
            A,
            Command::SetFeeDiscounts {
                hype_staked: None,
                referred: Some(true),
            },
        );
    };
    let mut h = H::new();
    h.open(A, dec!(100000));
    with_volume(&mut h, &[], Some(dec!(24999999)));
    set(&mut h);
    assert_eq!(h.e.fees(A).referral_discount, dec!(0.04));
    // 2.660355 x 0.96 = 2.5539408 -> 2.553940 (section 7.5 rounds it to 2.553941).
    assert_eq!(taker_fee_of_0_1_btc(&mut h), dec!(2.55394));

    let mut h = H::new();
    h.open(A, dec!(100000));
    with_volume(&mut h, &[], Some(dec!(25000000)));
    set(&mut h);
    assert_eq!(h.e.fees(A).referral_discount, dec!(0));
    assert_eq!(taker_fee_of_0_1_btc(&mut h), dec!(2.660355));
}
