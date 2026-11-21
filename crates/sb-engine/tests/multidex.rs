//! Money across clearinghouses (pre-beta bug hunt): funding, liquidation and transfers on a
//! builder (HIP-3) dex must touch that dex's balance only, and cash must be conserved.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

const XYZ: &str = "xyz:XYZ100";

fn usdc() -> TokenRef {
    TokenRef {
        name: "USDC".into(),
        index: 0,
    }
}

fn transfer(h: &mut H, from: &str, to: &str, amount: Decimal) -> CommandOutcome {
    let pool = |d: &str| {
        if d == "spot" {
            Pool::Spot
        } else {
            Pool::Perp(d.into())
        }
    };
    h.cmd(
        A,
        Command::Transfer {
            from: pool(from),
            to: pool(to),
            token: usdc(),
            amount,
        },
    )
    .0
}

/// BTC (first dex) and xyz:XYZ100 (builder dex) books; A has 10000, 2000 of it on xyz.
fn harness() -> H {
    let mut h = H::new();
    h.ev(book(
        XYZ,
        1000,
        &[(dec!(25366), dec!(10))],
        &[(dec!(25375), dec!(10))],
    ));
    h.ev(ctx(XYZ, 1000, dec!(25370), dec!(25370)));
    h.open(A, dec!(10000));
    h.open(B, dec!(10000));
    assert_eq!(
        transfer(&mut h, "", "xyz", dec!(2000)),
        CommandOutcome::Default
    );
    h
}

fn raw(h: &H, dex: &str) -> Decimal {
    h.e.clearinghouse_state_in(A, dex)
        .margin_summary
        .total_raw_usd
}

#[test]
fn hip3_funding_settles_in_the_builder_dex_balance() {
    let mut h = harness();
    h.place(A, limit(XYZ, Side::Bid, dec!(25400), dec!(0.1), Tif::Ioc));
    let (main, xyz) = (raw(&h, ""), raw(&h, "xyz"));
    let fx = h.ev(MarketEvent::FundingSettlement {
        coin: XYZ.into(),
        time_ms: 3_600_000,
        rate: dec!(0.0001),
        oracle_px: dec!(25370),
    });
    // Long 0.1 at oracle 25370, rate 0.0001: pays 0.2537.
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::Funding { payment, .. } if payment.usdc == dec!(-0.2537)))
    );
    assert_eq!(raw(&h, "xyz"), xyz - dec!(0.2537));
    assert_eq!(raw(&h, ""), main);
}

#[test]
fn a_builder_dex_liquidation_leaves_the_first_dex_alone() {
    let mut h = harness();
    // A first-dex BTC long and resting order, and an xyz long.
    h.place(A, limit(BTC, Side::Bid, dec!(59200), dec!(0.1), Tif::Ioc));
    let btc_oid = h.resting(A, limit(BTC, Side::Bid, dec!(50000), dec!(0.01), Tif::Gtc));
    h.place(A, limit(XYZ, Side::Bid, dec!(25400), dec!(0.5), Tif::Ioc));
    let main_before = h.e.clearinghouse_state(A);
    // xyz mark collapses: equity 2000 - fee - 0.5 × 15375 < 0 -> backstop.
    h.ev(ctx(XYZ, 2000, dec!(10000), dec!(10000)));
    let x = h.e.clearinghouse_state_in(A, "xyz");
    assert!(x.asset_positions.is_empty(), "{x:?}");
    assert_eq!(x.margin_summary.account_value, dec!(0));
    let main = h.e.clearinghouse_state(A);
    assert_eq!(
        main.margin_summary.total_raw_usd,
        main_before.margin_summary.total_raw_usd
    );
    assert_eq!(main.asset_positions.len(), 1);
    assert_eq!(h.status(A, btc_oid), OrderStatus::Open);
}

#[test]
fn a_first_dex_liquidation_leaves_the_builder_dex_alone() {
    let mut h = harness();
    h.cmd(
        A,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 40,
        },
    );
    h.place(A, limit(BTC, Side::Bid, dec!(59200), dec!(0.5), Tif::Ioc));
    h.place(A, limit(XYZ, Side::Bid, dec!(25400), dec!(0.1), Tif::Ioc));
    let xyz_oid = h.resting(A, limit(XYZ, Side::Bid, dec!(20000), dec!(0.01), Tif::Gtc));
    let xyz_before = raw(&h, "xyz");
    h.ev(ctx(BTC, 2000, dec!(30000), dec!(30000)));
    let main = h.e.clearinghouse_state(A);
    assert!(main.asset_positions.is_empty(), "{main:?}");
    assert_eq!(raw(&h, "xyz"), xyz_before);
    assert_eq!(
        h.e.clearinghouse_state_in(A, "xyz").asset_positions.len(),
        1
    );
    assert_eq!(h.status(A, xyz_oid), OrderStatus::Open);
}
