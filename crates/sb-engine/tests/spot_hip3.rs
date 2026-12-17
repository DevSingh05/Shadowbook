//! Spot pairs and builder-dex (HIP-3) perps (issue #21, the HIP-3 part of #6): token balances,
//! spot validation and fills, transfers between balances, per-dex collateral and HIP-3 fee
//! scaling, with the numbers worked out by hand in each test.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{AssetMeta, MarketEvent, Side, SpotPairMeta, SpotToken};
use sb_engine::*;

const HYPE: &str = "@107";
const PURR: &str = "PURR/USDC";
const XYZ: &str = "xyz:XYZ100";
const FLX: &str = "flx:TSLA";

fn token(name: &str, index: u32, sz_decimals: u32, wei_decimals: u32) -> SpotToken {
    SpotToken {
        index,
        name: name.into(),
        sz_decimals,
        wei_decimals,
    }
}

fn spot(coin: &str, index: u32, base: SpotToken) -> AssetMeta {
    let mut a = asset(coin, 10000 + index, base.sz_decimals, 1, &[]);
    a.spot = Some(SpotPairMeta {
        base,
        quote: token("USDC", 0, 8, 8),
    });
    a
}

/// `metas()` with the HIP-3 fields of the live `meta__dex_xyz` capture on `xyz:XYZ100`, a
/// builder-dex asset with a fee scale below 1, and two spot pairs of the `spotMeta` capture.
fn assets() -> Vec<AssetMeta> {
    let mut v = metas();
    let xyz = v.iter_mut().find(|a| a.coin == XYZ).expect("xyz");
    xyz.deployer_fee_scale = Some(dec!(1.0));
    xyz.growth_mode = true;
    let mut flx = asset(FLX, 120000, 3, 10, &[]);
    flx.deployer_fee_scale = Some(dec!(0.5));
    v.push(flx);
    v.push(spot(HYPE, 107, token("HYPE", 150, 2, 8)));
    v.push(spot(PURR, 0, token("PURR", 1, 0, 5)));
    v
}

fn usdc() -> TokenRef {
    TokenRef {
        name: "USDC".into(),
        index: 0,
    }
}

fn perp(dex: &str) -> Pool {
    Pool::Perp(dex.into())
}

fn harness() -> H {
    let mut h = H::new();
    h.ev(MarketEvent::Meta {
        time_ms: 1000,
        assets: assets(),
    });
    h.ev(book(
        HYPE,
        1000,
        &[(dec!(71.8), dec!(100))],
        &[(dec!(71.844), dec!(100)), (dec!(71.85), dec!(100))],
    ));
    h.ev(book(
        PURR,
        1000,
        &[(dec!(0.00123), dec!(100000))],
        &[(dec!(0.001235), dec!(100000))],
    ));
    h.ev(book(
        XYZ,
        1000,
        &[(dec!(25366), dec!(10))],
        &[(dec!(25375), dec!(10))],
    ));
    h.ev(ctx(XYZ, 1000, dec!(25370), dec!(25370)));
    h.ev(book(
        FLX,
        1000,
        &[(dec!(400.0), dec!(100))],
        &[(dec!(400.1), dec!(100))],
    ));
    h.ev(ctx(FLX, 1000, dec!(400.05), dec!(400.05)));
    h.open(A, dec!(10000));
    h
}

fn transfer(h: &mut H, from: Pool, to: Pool, amount: Decimal) -> CommandOutcome {
    h.cmd(
        A,
        Command::Transfer {
            from,
            to,
            token: usdc(),
            amount,
        },
    )
    .0
}

fn balance(h: &H, token: &str) -> (Decimal, Decimal, Decimal) {
    h.e.spot_balances(A)
        .into_iter()
        .find(|(n, _, _)| n == token)
        .map(|(_, b, hold)| (b.total, hold, b.entry_ntl))
        .unwrap_or_default()
}

fn one_fill(fx: &[Effect]) -> Fill {
    let fills = fills_of(fx);
    assert_eq!(fills.len(), 1, "{fills:?}");
    fills.into_iter().next().expect("fill")
}

#[test]
fn class_transfer_moves_usdc_between_perp_and_spot() {
    let mut h = harness();
    assert_eq!(
        transfer(&mut h, perp(""), Pool::Spot, dec!(10000.01)),
        CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into())
    );
    assert_eq!(
        transfer(&mut h, perp(""), Pool::Spot, dec!(1000)),
        CommandOutcome::Default
    );
    assert_eq!(balance(&h, "USDC"), (dec!(1000), dec!(0), dec!(0)));
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.account_value, dec!(9000));
    assert_eq!(s.withdrawable, dec!(9000));
    assert_eq!(
        transfer(&mut h, Pool::Spot, perp(""), dec!(1000.5)),
        CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into())
    );
    assert_eq!(
        transfer(&mut h, Pool::Spot, perp(""), dec!(250)),
        CommandOutcome::Default
    );
    assert_eq!(balance(&h, "USDC").0, dec!(750));
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(9250)
    );
}

#[test]
fn spot_buy_and_sell_pay_fees_in_the_token_received() {
    let mut h = harness();
    transfer(&mut h, perp(""), Pool::Spot, dec!(1000));

    // Buy 10 HYPE as taker: 10 × 71.844 = 718.44 USDC; fee 10 × 0.0007 = 0.007 HYPE.
    let (st, fx) = h.place(A, limit(HYPE, Side::Bid, dec!(72), dec!(10), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(10)));
    let f = one_fill(&fx);
    assert_eq!(
        (f.px, f.sz, f.fee, f.fee_token.as_str(), f.dir.as_str()),
        (dec!(71.844), dec!(10), dec!(0.007), "HYPE", "Buy")
    );
    assert_eq!(
        (f.start_position, f.closed_pnl, f.crossed),
        (dec!(0), dec!(0), true)
    );
    assert_eq!(f.builder_fee, None);
    assert_eq!(balance(&h, "USDC"), (dec!(281.56), dec!(0), dec!(0)));
    assert_eq!(balance(&h, "HYPE"), (dec!(9.993), dec!(0), dec!(718.44)));
    // Spot never touches the perp clearinghouse.
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.account_value, dec!(9000));
    assert!(s.asset_positions.is_empty());

    // Sell 5 at the bid 71.8: 359 USDC; fee 359 × 0.0007 = 0.2513 USDC. The sold share of the
    // entry is 718.44 × 5 / 9.993 = 359.47163014 (8 decimals), so closedPnl = -0.47163014.
    let (_, fx) = h.place(A, limit(HYPE, Side::Ask, dec!(71), dec!(5), Tif::Ioc));
    let f = one_fill(&fx);
    assert_eq!(
        (f.px, f.fee, f.fee_token.as_str(), f.dir.as_str()),
        (dec!(71.8), dec!(0.2513), "USDC", "Sell")
    );
    assert_eq!(
        (f.start_position, f.closed_pnl),
        (dec!(9.993), dec!(-0.47163014))
    );
    assert_eq!(balance(&h, "USDC"), (dec!(640.3087), dec!(0), dec!(0)));
    assert_eq!(
        balance(&h, "HYPE"),
        (dec!(4.993), dec!(0), dec!(358.96836986))
    );
    // Rows are listed by token index: USDC (0) before HYPE (150).
    let names: Vec<String> =
        h.e.spot_balances(A)
            .into_iter()
            .map(|(n, _, _)| n)
            .collect();
    assert_eq!(names, ["USDC", "HYPE"]);
    // Spot volume counts toward the request and open-order allowances like perp volume.
    assert_eq!(h.e.rate_limit(A).cum_vlm, dec!(1077.44));
}

#[test]
fn spot_builder_fee_is_charged_on_sells_only() {
    let mut h = harness();
    transfer(&mut h, perp(""), Pool::Spot, dec!(1000));
    let builder = Some(BuilderFee {
        builder: B.into(),
        fee: 1000, // 1%, the spot cap
    });
    let order = |side, px, sz| Command::Order {
        orders: vec![limit(HYPE, side, px, sz, Tif::Ioc)],
        grouping: Grouping::Na,
        builder: builder.clone(),
    };
    let (_, fx) = h.cmd(A, order(Side::Bid, dec!(72), dec!(10)));
    assert_eq!(one_fill(&fx).builder_fee, None);
    // 5 × 71.8 = 359; 1% = 3.59 USDC on top of the 0.2513 fee.
    let (_, fx) = h.cmd(A, order(Side::Ask, dec!(71), dec!(5)));
    assert_eq!(one_fill(&fx).builder_fee, Some(dec!(3.59)));
    assert_eq!(
        balance(&h, "USDC").0,
        dec!(281.56) + dec!(359) - dec!(0.2513) - dec!(3.59)
    );
    // Above 1% is refused.
    let (o, _) = h.cmd(
        A,
        Command::Order {
            orders: vec![limit(HYPE, Side::Ask, dec!(71), dec!(1), Tif::Ioc)],
            grouping: Grouping::Na,
            builder: Some(BuilderFee {
                builder: B.into(),
                fee: 1001,
            }),
        },
    );
    assert!(
        matches!(&o, CommandOutcome::Order(s) if matches!(&s[0], PlaceStatus::Error { message, .. } if message == policy::ERR_BUILDER_FEE_TOO_HIGH)),
        "{o:?}"
    );
}

#[test]
fn spot_validation_uses_base_size_decimals_and_eight_price_decimals() {
    let mut h = harness();
    transfer(&mut h, perp(""), Pool::Spot, dec!(1000));
    // HYPE szDecimals 2: 0.001 is off-lot.
    assert_eq!(
        h.err(A, limit(HYPE, Side::Bid, dec!(71), dec!(10.001), Tif::Gtc)),
        policy::ERR_INVALID_SIZE
    );
    // Five significant figures still apply.
    assert_eq!(
        h.err(A, limit(HYPE, Side::Bid, dec!(71.8001), dec!(1), Tif::Gtc)),
        "Price must be divisible by tick size."
    );
    // PURR szDecimals 0: spot allows 8 − 0 = 8 price decimals, so 0.0012345 (7 decimals) is a
    // valid spot price where a perp would allow only 6. 10000 × 0.0012345 = 12.345 USDC. (The
    // test book quotes PURR near 0.00123 to stay inside the price band.)
    let oid = h.resting(
        A,
        limit(PURR, Side::Bid, dec!(0.0012345), dec!(10000), Tif::Gtc),
    );
    assert_eq!(h.status(A, oid), OrderStatus::Open);
    assert_eq!(balance(&h, "USDC").1, dec!(12.345));
    // 0.00123456 has six significant figures.
    assert_eq!(
        h.err(
            A,
            limit(PURR, Side::Bid, dec!(0.00123456), dec!(10000), Tif::Gtc)
        ),
        "Price must be divisible by tick size."
    );
    // The minimum is 10 of the quote token: 0.1 × 71.8 = 7.18.
    let order = limit(HYPE, Side::Bid, dec!(71.8), dec!(0.1), Tif::Gtc);
    assert_eq!(h.err(A, order), "Order must have minimum value of 10 USDC.");
    let last = h.e.historical_orders(A, 1).pop().expect("row");
    assert_eq!(last.status, OrderStatus::MinTradeNtlRejected);
    // Spot has nothing to reduce.
    let mut ro = limit(HYPE, Side::Ask, dec!(80), dec!(1), Tif::Gtc);
    ro.reduce_only = true;
    // Spot has nothing to reduce: the node's own text for it.
    assert_eq!(h.err(A, ro), "Reduce-only is invalid for spot trading.");
}

#[test]
fn spot_orders_hold_balance_and_are_refused_beyond_it() {
    let mut h = harness();
    transfer(&mut h, perp(""), Pool::Spot, dec!(1000));
    // 14 × 72 = 1008 USDC > 1000.
    assert_eq!(
        h.err(A, limit(HYPE, Side::Bid, dec!(72), dec!(14), Tif::Ioc)),
        policy::ERR_INSUFFICIENT_SPOT_BALANCE
    );
    let last = h.e.historical_orders(A, 1).pop().expect("row");
    assert_eq!(last.status, OrderStatus::InsufficientSpotBalanceRejected);
    // A resting bid holds size × limit price of USDC: 10 × 70 = 700.
    let bid = h.resting(A, limit(HYPE, Side::Bid, dec!(70), dec!(10), Tif::Gtc));
    assert_eq!(balance(&h, "USDC"), (dec!(1000), dec!(700), dec!(0)));
    // 300 left: 5 × 71.85 = 359.25 is too much, and so is a transfer of 300.01.
    assert_eq!(
        h.err(A, limit(HYPE, Side::Bid, dec!(71.85), dec!(5), Tif::Ioc)),
        policy::ERR_INSUFFICIENT_SPOT_BALANCE
    );
    assert_eq!(
        transfer(&mut h, Pool::Spot, perp(""), dec!(300.01)),
        CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into())
    );
    h.cmd(
        A,
        Command::Cancel {
            cancels: vec![(HYPE.into(), bid)],
        },
    );
    assert_eq!(balance(&h, "USDC").1, dec!(0));
    // Buy 10 (9.993 after the fee), then a resting ask of 4 holds 4 HYPE: 5.993 are free.
    h.place(A, limit(HYPE, Side::Bid, dec!(72), dec!(10), Tif::Ioc));
    h.resting(A, limit(HYPE, Side::Ask, dec!(80), dec!(4), Tif::Gtc));
    assert_eq!(balance(&h, "HYPE").1, dec!(4));
    assert_eq!(
        h.err(A, limit(HYPE, Side::Ask, dec!(80), dec!(6), Tif::Gtc)),
        policy::ERR_INSUFFICIENT_SPOT_BALANCE
    );
    h.resting(A, limit(HYPE, Side::Ask, dec!(80), dec!(5.99), Tif::Gtc));
    assert_eq!(balance(&h, "HYPE"), (dec!(9.993), dec!(9.99), dec!(718.44)));
}

#[test]
fn spot_maker_fill_pays_the_maker_rate() {
    let mut h = harness();
    transfer(&mut h, perp(""), Pool::Spot, dec!(1000));
    // Rest a bid at the touch, then trades at 71.8 eat the 100 ahead of it and 10 more.
    let oid = h.resting(A, limit(HYPE, Side::Bid, dec!(71.8), dec!(10), Tif::Gtc));
    let fx = h.ev(trade(HYPE, 2000, dec!(71.8), dec!(110), Side::Ask));
    let f = one_fill(&fx);
    assert!(!f.crossed);
    // 10 × 0.0004 = 0.004 HYPE.
    assert_eq!(
        (f.sz, f.fee, f.fee_token.as_str()),
        (dec!(10), dec!(0.004), "HYPE")
    );
    assert_eq!(h.status(A, oid), OrderStatus::Filled);
    assert_eq!(balance(&h, "USDC"), (dec!(282), dec!(0), dec!(0)));
    assert_eq!(balance(&h, "HYPE"), (dec!(9.996), dec!(0), dec!(718)));
}

#[test]
fn a_builder_dex_has_its_own_collateral() {
    let mut h = harness();
    // Nothing on the xyz dex yet: the main balance does not margin it.
    assert_eq!(
        h.err(A, limit(XYZ, Side::Bid, dec!(25400), dec!(0.1), Tif::Ioc)),
        "Insufficient margin to place order. asset=110000"
    );
    assert_eq!(
        transfer(&mut h, perp(""), perp("xyz"), dec!(1000)),
        CommandOutcome::Default
    );
    // 0.1 × 25375 = 2537.5; taker 0.00045 × 2 (deployerFeeScale 1.0) × 0.1 (growth mode)
    // = 0.00009, fee 0.228375.
    let (_, fx) = h.place(A, limit(XYZ, Side::Bid, dec!(25400), dec!(0.1), Tif::Ioc));
    let f = one_fill(&fx);
    assert_eq!(
        (f.px, f.fee, f.fee_token.as_str(), f.dir.as_str()),
        (dec!(25375), dec!(0.228375), "USDC", "Open Long")
    );
    let x = h.e.clearinghouse_state_in(A, "xyz");
    assert_eq!(x.margin_summary.total_raw_usd, dec!(-1537.728375));
    // Mark 25370: 2537.0 of notional, account value 999.271625.
    assert_eq!(x.margin_summary.account_value, dec!(999.271625));
    assert_eq!(x.asset_positions.len(), 1);
    assert_eq!(x.asset_positions[0].coin, XYZ);
    // Transfer requirement on a builder dex: the initial margin, 2537 / 20 = 126.85, with no 10%
    // floor (policy `transfer_margin`).
    assert_eq!(x.withdrawable, dec!(872.421625));
    // The first dex shows only its own balance and no positions.
    let main = h.e.clearinghouse_state(A);
    assert_eq!(main.margin_summary.account_value, dec!(9000));
    assert!(main.asset_positions.is_empty());
    assert_eq!(main.withdrawable, dec!(9000));
    // Sending back is limited by the transfer requirement.
    assert_eq!(
        transfer(&mut h, perp("xyz"), perp(""), dec!(872.43)),
        CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into())
    );
    assert_eq!(
        transfer(&mut h, perp("xyz"), perp(""), dec!(872)),
        CommandOutcome::Default
    );
    assert_eq!(
        h.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(9872)
    );
}

#[test]
fn hip3_fee_scale_below_one_and_maker_rates() {
    let mut h = harness();
    transfer(&mut h, perp(""), perp("flx"), dec!(1000));
    // flx:TSLA, deployerFeeScale 0.5, no growth mode: taker 0.00045 × 1.5 = 0.000675.
    // 1 × 400.1 = 400.1 → 0.2700675, truncated to 0.270067.
    let (_, fx) = h.place(A, limit(FLX, Side::Bid, dec!(401), dec!(1), Tif::Ioc));
    assert_eq!(one_fill(&fx).fee, dec!(0.270067));
    // xyz maker: 0.00015 × 2 × 0.1 = 0.00003. 0.1 × 25366 = 2536.6 → 0.076098.
    transfer(&mut h, perp(""), perp("xyz"), dec!(1000));
    h.resting(A, limit(XYZ, Side::Bid, dec!(25366), dec!(0.1), Tif::Gtc));
    let fx = h.ev(trade(XYZ, 2000, dec!(25366), dec!(10.1), Side::Ask));
    let f = one_fill(&fx);
    assert!(!f.crossed);
    assert_eq!(f.fee, dec!(0.076098));
    // Each dex's balance pays its own fees.
    assert_eq!(
        h.e.clearinghouse_state_in(A, "flx")
            .margin_summary
            .total_raw_usd,
        dec!(1000) - dec!(400.1) - dec!(0.270067)
    );
    assert_eq!(
        h.e.clearinghouse_state_in(A, "xyz")
            .margin_summary
            .total_raw_usd,
        dec!(1000) - dec!(2536.6) - dec!(0.076098)
    );
}

#[test]
fn hip3_fee_rate_formula() {
    // trading-rules 7.4: `< 1` → × (1 + scale); `≥ 1` → × (2 × scale); rebates unscaled by the
    // deployer, growth mode × 0.1 on everything.
    assert_eq!(
        policy::market_fee_rate(dec!(0.00045), None, false),
        dec!(0.00045)
    );
    assert_eq!(
        policy::market_fee_rate(dec!(0.00045), Some(dec!(1.0)), true),
        dec!(0.00009)
    );
    assert_eq!(
        policy::market_fee_rate(dec!(0.00045), Some(dec!(0.25)), false),
        dec!(0.0005625)
    );
    assert_eq!(
        policy::market_fee_rate(dec!(0.00045), Some(dec!(1.5)), false),
        dec!(0.00135)
    );
    assert_eq!(
        policy::market_fee_rate(dec!(-0.00002), Some(dec!(1.0)), true),
        dec!(-0.000002)
    );
}

#[test]
fn an_outcome_side_bought_with_unified_usdc_can_be_sold_back() {
    let mut h = harness();
    let mut side = spot("#538920", 0, token("+538920", 100_538_920, 0, 0));
    side.asset_id = 100_538_920;
    let mut all = assets();
    all.push(side);
    h.ev(MarketEvent::Meta {
        time_ms: 1001,
        assets: all,
    });
    h.ev(book(
        "#538920",
        1001,
        &[(dec!(0.25), dec!(1000))],
        &[(dec!(0.256), dec!(1000))],
    ));
    let (o, _) = h.cmd(
        A,
        Command::SetAbstraction {
            mode: Abstraction::Unified,
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    let (st, _) = h.place(
        A,
        limit("#538920", Side::Bid, dec!(0.27), dec!(59), Tif::Ioc),
    );
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert_eq!(balance(&h, "+538920").0, dec!(59));
    let (st, _) = h.place(
        A,
        limit("#538920", Side::Ask, dec!(0.24), dec!(59), Tif::Ioc),
    );
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert_eq!(balance(&h, "+538920").0, dec!(0));
}

#[test]
fn a_settled_outcome_pays_each_side_and_stops_trading() {
    let mut h = harness();
    let mut all = assets();
    for side in 0..2u32 {
        let enc = 538_920 + side;
        let mut a = spot(
            &format!("#{enc}"),
            0,
            token(&format!("+{enc}"), 100_000_000 + enc, 0, 0),
        );
        a.asset_id = 100_000_000 + enc;
        all.push(a);
    }
    h.ev(MarketEvent::Meta {
        time_ms: 1001,
        assets: all,
    });
    h.ev(book(
        "#538920",
        1001,
        &[(dec!(0.25), dec!(1000))],
        &[(dec!(0.26), dec!(1000))],
    ));
    h.ev(book(
        "#538921",
        1001,
        &[(dec!(0.74), dec!(1000))],
        &[(dec!(0.75), dec!(1000))],
    ));
    assert_eq!(
        transfer(&mut h, perp(""), Pool::Spot, dec!(1000)),
        CommandOutcome::Default
    );
    for (coin, px, sz) in [
        ("#538920", dec!(0.26), dec!(100)),
        ("#538921", dec!(0.75), dec!(40)),
    ] {
        let (st, _) = h.place(A, limit(coin, Side::Bid, px, sz, Tif::Ioc));
        assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    }
    // A share pays at most 1 USDC: a price of 1 or more is refused (within 80% of 0.745, so
    // only the outcome bound stops it; it would otherwise cross the 0.75 ask).
    for px in [dec!(1), dec!(1.2)] {
        let msg = h.err(A, limit("#538921", Side::Bid, px, dec!(1), Tif::Gtc));
        assert_eq!(msg, "Order has invalid price.", "{px}");
    }
    // A resting bid that settlement must cancel.
    let (st, _) = h.place(
        A,
        limit("#538920", Side::Bid, dec!(0.2), dec!(100), Tif::Gtc),
    );
    assert!(matches!(st, PlaceStatus::Resting { .. }), "{st:?}");
    // 100 × 0.26 + 40 × 0.75 = 56 spent. Opening is free: all 100 shares arrive (the spot rate
    // would take 0.045 of a share, which truncates to 0 anyway; see the large buy below).
    assert_eq!(balance(&h, "USDC").0, dec!(944));
    assert_eq!(balance(&h, "+538920").0, dec!(100));

    // Listed and held: a restarted server hands it to the feed to watch.
    assert!(h.e.open_outcomes().contains(&53_892));

    // Yes settles at 0.3: 100 × 0.3 + 40 × 0.7 = 58 USDC back, less the taker rate on each
    // payout (this market has no deployerFeeScale: × 1): 30 × 0.0007 + 28 × 0.0007 = 0.0406.
    let fx = h.ev(MarketEvent::OutcomeSettled {
        time_ms: 2000,
        outcome: 53_892,
        settle_fraction: dec!(0.3),
    });
    assert_eq!(balance(&h, "USDC").0, dec!(1001.9594));
    // Paid as one taker "Settlement" fill per side, as mainnet records it.
    let settled: Vec<(String, Decimal, Decimal, Decimal, bool)> = fills_of(&fx)
        .into_iter()
        .map(|f| {
            (
                f.coin,
                f.px,
                f.sz,
                f.fee,
                f.crossed && f.dir == "Settlement",
            )
        })
        .collect();
    assert_eq!(
        settled,
        vec![
            ("#538920".into(), dec!(0.3), dec!(100), dec!(0.021), true),
            ("#538921".into(), dec!(0.7), dec!(40), dec!(0.0196), true),
        ]
    );
    assert_eq!(balance(&h, "+538920").0, dec!(0));
    assert_eq!(balance(&h, "+538921").0, dec!(0));
    assert!(
        !h.e.open_outcomes().contains(&53_892),
        "settled: nothing to watch"
    );
    assert!(
        updates_of(&fx)
            .iter()
            .any(|o| o.status == OrderStatus::DelistedCanceled),
        "the resting bid is canceled"
    );
    let msg = h.err(
        A,
        limit("#538920", Side::Bid, dec!(0.2), dec!(100), Tif::Gtc),
    );
    assert!(!msg.is_empty());
}

#[test]
fn opening_an_outcome_position_pays_no_fee() {
    let mut h = harness();
    let mut side = spot("#538920", 0, token("+538920", 100_538_920, 0, 0));
    side.asset_id = 100_538_920;
    let mut all = assets();
    all.push(side);
    h.ev(MarketEvent::Meta {
        time_ms: 1001,
        assets: all,
    });
    h.ev(book(
        "#538920",
        1001,
        &[(dec!(0.25), dec!(100000))],
        &[(dec!(0.26), dec!(100000))],
    ));
    transfer(&mut h, perp(""), Pool::Spot, dec!(9000));
    // 10000 shares: at the spot taker rate the fee would be several whole shares.
    let (_, fx) = h.place(
        A,
        limit("#538920", Side::Bid, dec!(0.26), dec!(10000), Tif::Ioc),
    );
    assert_eq!(one_fill(&fx).fee, dec!(0));
    assert_eq!(balance(&h, "+538920").0, dec!(10000));
    // Closing pays the spot taker rate, in USDC: 2500 × 0.0007.
    let (_, fx) = h.place(
        A,
        limit("#538920", Side::Ask, dec!(0.25), dec!(10000), Tif::Ioc),
    );
    assert_eq!(one_fill(&fx).fee, dec!(1.75));
}

/// A market with `deployerFeeScale` 1.0 charges closes twice the spot rate (mainnet fills on
/// such markets pay 2 × the user's spot taker rate), on sells and at settlement alike.
#[test]
fn a_deployer_fee_scale_doubles_the_closing_fee() {
    let mut h = harness();
    let mut all = assets();
    for enc in [538_920u32, 538_921] {
        let mut side = spot(
            &format!("#{enc}"),
            0,
            token(&format!("+{enc}"), 100_000_000 + enc, 0, 0),
        );
        side.asset_id = 100_000_000 + enc;
        side.deployer_fee_scale = Some(dec!(1.0));
        all.push(side);
    }
    h.ev(MarketEvent::Meta {
        time_ms: 1001,
        assets: all,
    });
    h.ev(book(
        "#538920",
        1001,
        &[(dec!(0.25), dec!(100000))],
        &[(dec!(0.26), dec!(100000))],
    ));
    transfer(&mut h, perp(""), Pool::Spot, dec!(9000));
    h.place(
        A,
        limit("#538920", Side::Bid, dec!(0.26), dec!(2000), Tif::Ioc),
    );
    // Sell 1000 at 0.25: 250 × 0.0007 × 2.
    let (_, fx) = h.place(
        A,
        limit("#538920", Side::Ask, dec!(0.25), dec!(1000), Tif::Ioc),
    );
    assert_eq!(one_fill(&fx).fee, dec!(0.35));
    // The other 1000 settle at 1: 1000 × 0.0007 × 2.
    let fx = h.ev(MarketEvent::OutcomeSettled {
        time_ms: 2000,
        outcome: 53_892,
        settle_fraction: dec!(1),
    });
    assert_eq!(one_fill(&fx).fee, dec!(1.4));
    assert_eq!(one_fill(&fx).dir, "Settlement");
}

/// A question with fallback outcome 10 and named outcomes 11 and 12, all USDC-quoted.
fn question_harness() -> H {
    let mut h = harness();
    let mut all = assets();
    for enc in [100u32, 101, 110, 111, 120, 121] {
        let mut a = spot(
            &format!("#{enc}"),
            0,
            token(&format!("+{enc}"), 100_000_000 + enc, 0, 0),
        );
        a.asset_id = 100_000_000 + enc;
        all.push(a);
    }
    h.ev(MarketEvent::Meta {
        time_ms: 1001,
        assets: all,
    });
    h.ev(book(
        "#110",
        1001,
        &[(dec!(0.4), dec!(1000))],
        &[(dec!(0.5), dec!(1000))],
    ));
    assert_eq!(
        transfer(&mut h, perp(""), Pool::Spot, dec!(100)),
        CommandOutcome::Default
    );
    h
}

fn convert(h: &mut H, op: OutcomeOp) -> CommandOutcome {
    h.cmd(A, Command::UserOutcome { op }).0
}

fn shares(h: &H, token: &str) -> Decimal {
    balance(h, token).0
}

#[test]
fn split_merge_negate_and_merge_question_keep_the_value_held() {
    let mut h = question_harness();
    let err = |m: &str| CommandOutcome::Error(m.into());
    // Split 10 of outcome 11: 10 USDC becomes 10 Yes and 10 No.
    let split = |amount| OutcomeOp::Split {
        outcome: 11,
        amount,
    };
    assert_eq!(convert(&mut h, split(dec!(10))), CommandOutcome::Default);
    assert_eq!(shares(&h, "USDC"), dec!(90));
    assert_eq!(
        (shares(&h, "+110"), shares(&h, "+111")),
        (dec!(10), dec!(10))
    );
    assert_eq!(
        convert(&mut h, split(dec!(2.5))),
        err(outcome::ERR_OUTCOME_AMOUNT)
    );
    assert_eq!(
        convert(&mut h, split(dec!(91))),
        err(outcome::ERR_OUTCOME_BALANCE)
    );
    assert_eq!(
        convert(
            &mut h,
            OutcomeOp::Split {
                outcome: 99,
                amount: dec!(1)
            }
        ),
        err(outcome::ERR_OUTCOME_UNKNOWN)
    );

    // Merge every pair back.
    let merge = |amount| OutcomeOp::Merge {
        outcome: 11,
        amount,
    };
    assert_eq!(convert(&mut h, merge(None)), CommandOutcome::Default);
    // 10 pairs back as two "Merge Outcome" fills at 0.5, each paying the taker rate on 5:
    // 100 − 2 × 0.0035.
    assert_eq!(shares(&h, "USDC"), dec!(99.993));
    let merged: Vec<(String, Decimal, Decimal, Decimal)> =
        h.e.fills(A, 100)
            .into_iter()
            .rev()
            .filter(|f| f.dir == "Merge Outcome")
            .map(|f| (f.coin.clone(), f.px, f.sz, f.fee))
            .collect();
    assert_eq!(
        merged,
        vec![
            ("#110".into(), dec!(0.5), dec!(10), dec!(0.0035)),
            ("#111".into(), dec!(0.5), dec!(10), dec!(0.0035)),
        ]
    );
    assert_eq!((shares(&h, "+110"), shares(&h, "+111")), (dec!(0), dec!(0)));
    assert_eq!(
        convert(&mut h, merge(Some(dec!(1)))),
        err(outcome::ERR_OUTCOME_BALANCE)
    );

    // Negate 4 No of outcome 11: 4 Yes of outcome 12 and of the fallback 10.
    assert_eq!(convert(&mut h, split(dec!(10))), CommandOutcome::Default);
    let negate = OutcomeOp::Negate {
        outcome: 11,
        others: vec![12, 10],
        amount: dec!(4),
    };
    assert_eq!(convert(&mut h, negate), CommandOutcome::Default);
    assert_eq!(shares(&h, "+111"), dec!(6));
    assert_eq!((shares(&h, "+120"), shares(&h, "+100")), (dec!(4), dec!(4)));

    // Merge the question: 4 complete Yes sets (10, 11, 12) become 4 USDC.
    let mq = OutcomeOp::MergeQuestion {
        legs: vec![10, 11, 12],
        amount: None,
    };
    assert_eq!(convert(&mut h, mq), CommandOutcome::Default);
    // No fee measured on a question merge yet (none in the mainnet fills sampled).
    assert_eq!(shares(&h, "USDC"), dec!(93.993));
    assert_eq!(
        (shares(&h, "+100"), shares(&h, "+110"), shares(&h, "+120")),
        (dec!(0), dec!(6), dec!(0))
    );
    // 93.993 USDC, 6 Yes and 6 No of outcome 11: 99.993 at settlement (before its fee),
    // whichever way it goes.

    // Shares held by a resting sell cannot be converted: with 36 Yes, 20 resting at 0.6
    // (12 USDC) leave 16 to merge.
    assert_eq!(convert(&mut h, split(dec!(30))), CommandOutcome::Default);
    let (st, _) = h.place(A, limit("#110", Side::Ask, dec!(0.6), dec!(20), Tif::Gtc));
    assert!(matches!(st, PlaceStatus::Resting { .. }), "{st:?}");
    assert_eq!(
        convert(&mut h, merge(Some(dec!(17)))),
        err(outcome::ERR_OUTCOME_BALANCE)
    );
    assert_eq!(convert(&mut h, merge(None)), CommandOutcome::Default);
    assert_eq!(
        (shares(&h, "+110"), shares(&h, "+111")),
        (dec!(20), dec!(20))
    );
    // 16 pairs merged: +16, less 16 × 0.0007.
    assert_eq!(shares(&h, "USDC"), dec!(79.9818));
}

#[test]
fn taking_one_outcome_side_uses_up_the_mirrored_depth_of_the_other() {
    let mut h = question_harness();
    // Outcome 11's books as mainnet mirrors them: Yes 0.4 / 0.5, No 0.5 / 0.6.
    h.ev(book(
        "#110",
        1002,
        &[(dec!(0.4), dec!(100))],
        &[(dec!(0.5), dec!(100))],
    ));
    h.ev(book(
        "#111",
        1002,
        &[(dec!(0.5), dec!(100))],
        &[(dec!(0.6), dec!(100))],
    ));
    // Buying 60 Yes at 0.5 takes the liquidity that is also the No bid at 0.5.
    let (st, _) = h.place(A, limit("#110", Side::Bid, dec!(0.5), dec!(60), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert_eq!(
        convert(
            &mut h,
            OutcomeOp::Split {
                outcome: 11,
                amount: dec!(50)
            }
        ),
        CommandOutcome::Default
    );
    // Selling 50 No into that bid finds only the 40 left.
    let (_, fx) = h.place(A, limit("#111", Side::Ask, dec!(0.5), dec!(50), Tif::Ioc));
    let sold: Decimal = fills_of(&fx).iter().map(|f| f.sz).sum();
    assert_eq!(sold, dec!(40));
}

/// A token traded only against another quote (mainnet: `STHYPE` against `USDH`) is valued
/// through that quote's USDC pair.
#[test]
fn a_token_without_a_usdc_pair_is_valued_through_its_quote() {
    let mut v = assets();
    let usdh = token("USDH", 360, 2, 8);
    v.push(spot("@230", 230, usdh.clone()));
    let mut sthype = asset("@297", 10297, 2, 1, &[]);
    sthype.spot = Some(SpotPairMeta {
        base: token("STHYPE", 400, 2, 8),
        quote: usdh,
    });
    v.push(sthype);
    let mut h = H::new();
    h.ev(MarketEvent::Meta {
        time_ms: 1000,
        assets: v,
    });
    h.ev(book(
        "@230",
        1000,
        &[(dec!(0.999), dec!(1000))],
        &[(dec!(1.001), dec!(1000))],
    ));
    h.ev(book(
        "@297",
        1000,
        &[(dec!(60), dec!(100))],
        &[(dec!(62), dec!(100))],
    ));
    let usdh_px = h.e.token_px("USDH").expect("USDH has a USDC pair");
    let sthype_px = h.e.token_px("STHYPE").expect("valued through USDH");
    assert_eq!(sthype_px, h.e.reference_px("@297").unwrap() * usdh_px);
    assert_eq!(h.e.token_px("NOPE"), None);
}

/// A pair of two quote tokens pays a fifth of the spot rates (trading-rules 7.4; mainnet fills on
/// USDT0/USDC charge 0.00014 to a base-tier taker).
#[test]
fn a_stable_pair_pays_a_fifth_of_the_spot_fee() {
    let mut v = assets();
    let usdt0 = token("USDT0", 268, 2, 8);
    v.push(spot("@166", 166, usdt0.clone()));
    let mut rubt = asset("@273", 10273, 2, 1, &[]);
    rubt.spot = Some(SpotPairMeta {
        base: token("RUBT", 500, 2, 8),
        quote: usdt0,
    });
    v.push(rubt);
    let mut h = H::new();
    h.ev(MarketEvent::Meta {
        time_ms: 1000,
        assets: v,
    });
    h.ev(book(
        "@166",
        1000,
        &[(dec!(0.9988), dec!(100000))],
        &[(dec!(0.9989), dec!(100000))],
    ));
    h.open(A, dec!(10000));
    transfer(&mut h, perp(""), Pool::Spot, dec!(2000));
    let (_, fx) = h.place(
        A,
        limit("@166", Side::Bid, dec!(0.9989), dec!(1000), Tif::Ioc),
    );
    let f = fills_of(&fx).remove(0);
    // 1000 USDT0 bought as taker: 1000 × 0.0007 × 0.2 = 0.14 USDT0.
    assert_eq!((f.fee, f.fee_token.as_str()), (dec!(0.14), "USDT0"));
}

/// Unified account: one cross check over the first dex, every USDC builder dex and the spot USDC
/// held by orders (policy `UNIFIED_CROSS_POOL`, trading-rules 11.2a).
#[test]
fn a_unified_account_is_liquidated_on_its_whole_usdc_balance() {
    let mut h = harness();
    assert_eq!(
        transfer(&mut h, perp(""), perp("xyz"), dec!(1000)),
        CommandOutcome::Default
    );
    let (o, _) = h.cmd(
        A,
        Command::SetAbstraction {
            mode: Abstraction::Unified,
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    // A resting spot bid holds 700 USDC on the spot side.
    let (st, _) = h.place(A, limit(HYPE, Side::Bid, dec!(70), dec!(10), Tif::Gtc));
    let PlaceStatus::Resting { oid: bid, .. } = st else {
        panic!("{st:?}")
    };
    assert_eq!(balance(&h, "USDC").0, dec!(700));
    // Short 0.1 on xyz at the bid, 25366, cross.
    let (st, _) = h.place(A, limit(XYZ, Side::Ask, dec!(25300), dec!(0.1), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");

    let main = h.e.clearinghouse_state(A);
    let x = h.e.clearinghouse_state_in(A, "xyz");
    assert_eq!(main.cross_margin_summary.account_value, dec!(8300));
    // Margin available: 8300 + 700 + the xyz cross value − the xyz maintenance.
    let available =
        dec!(9000) + x.cross_margin_summary.account_value - x.cross_maintenance_margin_used;
    let meta = assets().into_iter().find(|a| a.coin == XYZ).expect("xyz");
    let liq = rules::liquidation_px(&meta, dec!(-0.1), dec!(25370), available).expect("short");
    assert_eq!(x.asset_positions[0].liquidation_px, Some(liq));
    // The xyz balance alone would put it near 35000; the pool puts it past 120000.
    assert!(liq > dec!(120000), "{liq}");

    // Just short of it nothing happens; past it the pooled check fails, the spot bid is canceled
    // with the perp orders, and the position is closed.
    let below = (liq - dec!(100)).round_dp(0);
    h.e.set_mark(XYZ, below);
    assert_eq!(h.status(A, bid), OrderStatus::Open);
    let above = (liq + dec!(100)).round_dp(0);
    let fx = h.e.set_mark(XYZ, above);
    assert!(
        fx.iter().any(|e| matches!(e, Effect::Liquidation { .. })),
        "{fx:?}"
    );
    assert_eq!(h.status(A, bid), OrderStatus::LiquidatedCanceled);
}

/// A standard account keeps one check per dex: the same position on xyz is liquidated on the
/// xyz balance alone.
#[test]
fn a_standard_account_is_liquidated_per_dex() {
    let mut h = harness();
    assert_eq!(
        transfer(&mut h, perp(""), perp("xyz"), dec!(1000)),
        CommandOutcome::Default
    );
    let (st, _) = h.place(A, limit(XYZ, Side::Ask, dec!(25300), dec!(0.1), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    let x = h.e.clearinghouse_state_in(A, "xyz");
    let available = x.cross_margin_summary.account_value - x.cross_maintenance_margin_used;
    let meta = assets().into_iter().find(|a| a.coin == XYZ).expect("xyz");
    let liq = rules::liquidation_px(&meta, dec!(-0.1), dec!(25370), available).expect("short");
    assert_eq!(x.asset_positions[0].liquidation_px, Some(liq));
    assert!(liq < dec!(40000), "{liq}");
}
