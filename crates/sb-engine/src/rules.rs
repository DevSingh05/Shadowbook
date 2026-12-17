//! Pure rule functions: tick and lot validation, fees, margin tiers, position accounting and the
//! liquidation-price formula. No state. Section numbers refer to `docs/spec/trading-rules.md`.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{AssetMeta, Px, Side, Sz, Usd};

use crate::policy;

/// Price decimals allowed on perps before subtracting `szDecimals` (section 3).
pub const MAX_DECIMALS_PERP: u32 = 6;
/// Price decimals allowed on spot before subtracting the base token's `szDecimals` (section 3).
pub const MAX_DECIMALS_SPOT: u32 = 8;
/// Significant figures allowed in a non-integer price (section 3).
pub const MAX_SIG_FIGS: u32 = 5;

/// Number of decimal digits in `d`'s mantissa once trailing zeros are stripped.
fn mantissa_digits(d: Decimal) -> u32 {
    let mut m = d.normalize().mantissa().unsigned_abs();
    let mut n = 0;
    while m > 0 {
        m /= 10;
        n += 1;
    }
    n
}

/// Tick rule (section 3): at most 5 significant figures and at most `6 − szDecimals` decimals;
/// integer prices are always valid. The caller checks that the price is positive.
pub fn is_valid_price(px: Px, sz_decimals: u32) -> bool {
    is_valid_price_in(px, sz_decimals, MAX_DECIMALS_PERP)
}

/// The tick rule with the market's `MAX_DECIMALS` ([`MAX_DECIMALS_PERP`] or
/// [`MAX_DECIMALS_SPOT`]).
pub fn is_valid_price_in(px: Px, sz_decimals: u32, max_decimals: u32) -> bool {
    let n = px.normalize();
    if n.scale() == 0 {
        return true;
    }
    n.scale() <= max_decimals.saturating_sub(sz_decimals) && mantissa_digits(n) <= MAX_SIG_FIGS
}

/// Lot rule (section 3): at most `szDecimals` decimals.
pub fn is_valid_size(sz: Sz, sz_decimals: u32) -> bool {
    sz.normalize().scale() <= sz_decimals
}

/// Exchange fee for a fill of notional `ntl` at `rate`, truncated to 6 decimals (section 7.2).
pub fn fee(ntl: Usd, rate: Decimal) -> Usd {
    policy::round_fee(ntl * rate)
}

/// Builder fee for a fill: `f` is in tenths of a basis point (section 7.3).
pub fn builder_fee(ntl: Usd, f: u32) -> Usd {
    policy::round_fee(ntl * Decimal::from(f) / dec!(100000))
}

/// One margin tier with its derived maintenance figures (section 10.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tier {
    /// Notional at which the tier starts.
    pub lower_bound: Usd,
    /// Maximum leverage inside the tier.
    pub max_leverage: u32,
    /// Maintenance margin rate, `1 / (2 × max_leverage)`.
    pub mmr: Decimal,
    /// Maintenance deduction that keeps the margin continuous across tiers.
    pub deduction: Usd,
}

/// The asset's tiers with `mmr` and `deduction` filled in. An asset without an explicit table has
/// one tier at its maximum leverage (the implicit tables with id < 50).
pub fn tiers(meta: &AssetMeta) -> Vec<Tier> {
    let mmr = |lev: u32| Decimal::ONE / Decimal::from(2 * u64::from(lev.max(1)));
    if meta.margin_tiers.is_empty() {
        return vec![Tier {
            lower_bound: Decimal::ZERO,
            max_leverage: meta.max_leverage,
            mmr: mmr(meta.max_leverage),
            deduction: Decimal::ZERO,
        }];
    }
    let mut out: Vec<Tier> = Vec::with_capacity(meta.margin_tiers.len());
    for t in &meta.margin_tiers {
        let rate = mmr(t.max_leverage);
        let deduction = match out.last() {
            Some(prev) => prev.deduction + t.lower_bound * (rate - prev.mmr),
            None => Decimal::ZERO,
        };
        out.push(Tier {
            lower_bound: t.lower_bound,
            max_leverage: t.max_leverage,
            mmr: rate,
            deduction,
        });
    }
    out
}

/// The tier a position of notional `ntl` is in.
pub fn tier_for(meta: &AssetMeta, ntl: Usd) -> Tier {
    let all = tiers(meta);
    let mut pick = 0;
    for (i, t) in all.iter().enumerate() {
        if ntl >= t.lower_bound {
            pick = i;
        }
    }
    all.into_iter().nth(pick).unwrap_or(Tier {
        lower_bound: Decimal::ZERO,
        max_leverage: meta.max_leverage,
        mmr: Decimal::ONE / Decimal::from(2 * u64::from(meta.max_leverage.max(1))),
        deduction: Decimal::ZERO,
    })
}

/// Maintenance margin of a position of notional `ntl` (section 10.1):
/// `ntl × mmr − maintenance_deduction`.
pub fn maintenance_margin(meta: &AssetMeta, ntl: Usd) -> Usd {
    let t = tier_for(meta, ntl);
    // Divide instead of multiplying by the rate so that 1/6 and 1/30 do not leave rounding dust.
    ntl / Decimal::from(2 * u64::from(t.max_leverage.max(1))) - t.deduction
}

/// Liquidation price of one position (section 11.2): the price `P` at which the margin available
/// at the mark is used up, with this position's maintenance margin taken in the tier `P` falls in,
/// deduction included:
///
/// `avail + MM(mark) + szi × (P − mark) = |szi| × P × l_t − d_t`, so
/// `P = (avail + MM(mark) − szi × mark + d_t) / (|szi| × l_t − szi)`.
///
/// Within one tier this is the documented `mark − side × avail / |szi| / (1 − l × side)`. Across a
/// boundary the deduction matters: [LIVE] a JUP short of 943,340 (`marginTable` 51, 5x above
/// 3,000,000) whose liquidation lands in the second tier shows `liquidationPx` `3.6178670921`;
/// this gives 3.61786709206, the rate alone 3.4819 (`clearinghouseState`, 2026-12-17). `None`
/// when the result is not positive or the position is flat.
pub fn liquidation_px(meta: &AssetMeta, szi: Sz, mark_px: Px, margin_available: Usd) -> Option<Px> {
    if szi.is_zero() {
        return None;
    }
    let sz = szi.abs();
    let base = margin_available + maintenance_margin(meta, sz * mark_px) - szi * mark_px;
    let all = tiers(meta);
    let solve = |t: &Tier| {
        let denom = sz * t.mmr - szi;
        (!denom.is_zero()).then(|| (base + t.deduction) / denom)
    };
    // The tier whose notional range holds its own solution; failing that (a gap between tiers),
    // the tier of the notional at the first solution.
    let mut pick = None;
    for (i, t) in all.iter().enumerate() {
        let Some(px) = solve(t) else { continue };
        let ntl = sz * px;
        let upper = all.get(i + 1).map(|n| n.lower_bound);
        if ntl >= t.lower_bound && upper.is_none_or(|u| ntl < u) {
            pick = Some(px);
            break;
        }
    }
    let px = pick.or_else(|| {
        let first = solve(&tier_for(meta, sz * mark_px))?;
        solve(&tier_for(meta, sz * first.max(Decimal::ZERO)))
    })?;
    (px > Decimal::ZERO).then_some(px)
}

/// Decimals of the cost basis left behind by a partial close: the venue keeps it in micro-USDC,
/// truncated (`ntl × remaining / size`, toward zero), which reproduced six of six live positions
/// where exact, half-even and half-up division did not (tickwright closed-pnl-rounding note).
const COST_BASIS_DP: u32 = 6;

/// Decimals of a perp's displayed `entryPx`: `6 − szDecimals`, truncated toward zero (108 of 108
/// observed positions; rounding matched 57).
pub fn entry_px_dp(sz_decimals: u32) -> u32 {
    6u32.saturating_sub(sz_decimals)
}

/// What one fill does to a position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionChange {
    /// Signed size after the fill.
    pub szi: Sz,
    /// Cost basis after the fill: `|szi| × entry price`.
    pub entry_ntl: Usd,
    /// Realised PnL of the closed part, gross of fees.
    pub closed_pnl: Usd,
    /// Fill direction string.
    pub dir: String,
    /// The fill opened a position from flat or flipped it (resets `cumFunding.sinceOpen`).
    pub reopened: bool,
}

/// Position accounting for one fill (section 12): the entry price moves only on the part that
/// grows the position; the closed part realises `side × (px − entry) × closed`, where `entry` is
/// the displayed entry price (truncated to `entry_dp` decimals), as on the venue: 6,308 of 6,382
/// live closing fills matched that, not the exact average. `closed_pnl` is what fills report; the
/// cash a fill moves is the trade flow itself, so it does not depend on this rounding.
pub fn apply_fill(
    szi: Sz,
    entry_ntl: Usd,
    side: Side,
    px: Px,
    sz: Sz,
    entry_dp: u32,
) -> PositionChange {
    let zero = Decimal::ZERO;
    let delta = side.sign() * sz;
    let new = szi + delta;
    let reducing = !szi.is_zero() && (szi > zero) != (delta > zero);
    let closed = if reducing { sz.min(szi.abs()) } else { zero };
    let opened = sz - closed;
    let pos_sign = if szi > zero {
        Decimal::ONE
    } else {
        Decimal::NEGATIVE_ONE
    };
    // Cost basis the closed part takes with it: all of it on a full close, else what is left
    // over after the remaining part keeps its truncated share.
    let removed = if !reducing {
        zero
    } else if closed == szi.abs() {
        entry_ntl
    } else {
        let kept = (entry_ntl * (szi.abs() - closed) / szi.abs())
            .round_dp_with_strategy(COST_BASIS_DP, rust_decimal::RoundingStrategy::ToZero);
        entry_ntl - kept
    };
    let closed_pnl = if reducing {
        let entry = (entry_ntl / szi.abs())
            .round_dp_with_strategy(entry_dp, rust_decimal::RoundingStrategy::ToZero);
        pos_sign * (px - entry) * closed
    } else {
        zero
    };
    let mut ntl = entry_ntl - removed;
    ntl += px * opened;
    let long = |l: bool| if l { "Long" } else { "Short" };
    let dir = if !reducing {
        format!("Open {}", long(side.is_buy()))
    } else if opened > zero {
        policy::flip_dir(szi > zero).to_string()
    } else {
        format!("Close {}", long(szi > zero))
    };
    PositionChange {
        szi: new,
        entry_ntl: ntl,
        closed_pnl,
        dir,
        reopened: opened > zero && (szi.is_zero() || reducing),
    }
}

/// How much an order of signed size `delta` would grow the absolute position `szi`.
pub fn position_increase(szi: Sz, delta: Sz) -> Sz {
    ((szi + delta).abs() - szi.abs()).max(Decimal::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sb_core::MarginTier;

    fn meta(max: u32, tiers: &[(Decimal, u32)]) -> AssetMeta {
        AssetMeta {
            coin: "X".into(),
            asset_id: 0,
            sz_decimals: 5,
            max_leverage: max,
            margin_tiers: tiers
                .iter()
                .map(|(lb, l)| MarginTier {
                    lower_bound: *lb,
                    max_leverage: *l,
                })
                .collect(),
            only_isolated: false,
            no_cross: false,
            is_delisted: false,
            spot: None,
            deployer_fee_scale: None,
            growth_mode: false,
            collateral_token: 0,
        }
    }

    #[test]
    fn tick_rule_matches_the_docs_examples() {
        // szDecimals 0: up to 6 decimals.
        assert!(is_valid_price(dec!(1234.5), 0));
        assert!(!is_valid_price(dec!(1234.56), 0));
        assert!(is_valid_price(dec!(0.001234), 0));
        assert!(!is_valid_price(dec!(0.0012345), 0));
        // szDecimals 1: up to 5 decimals.
        assert!(is_valid_price(dec!(0.01234), 1));
        assert!(!is_valid_price(dec!(0.012345), 1));
        // Integers are always valid; a sixth significant figure with decimals is not.
        assert!(is_valid_price(dec!(123456), 0));
        assert!(!is_valid_price(dec!(12345.6), 0));
        // BTC (szDecimals 5): one decimal allowed, but 5 sig figs force whole dollars at 59k.
        assert!(is_valid_price(dec!(59119.0), 5));
        assert!(!is_valid_price(dec!(59119.5), 5));
        assert!(is_valid_price(dec!(9999.5), 5));
        assert!(!is_valid_price(dec!(999.55), 5));
    }

    #[test]
    fn lot_rule() {
        assert!(is_valid_size(dec!(0.00001), 5));
        assert!(!is_valid_size(dec!(0.000001), 5));
        assert!(is_valid_size(dec!(1.50), 1));
        assert!(!is_valid_size(dec!(1.5), 0));
    }

    #[test]
    fn fees_of_section_7() {
        // 7.5: market buy 0.1 BTC at 59119.0.
        let ntl = dec!(0.1) * dec!(59119.0);
        assert_eq!(fee(ntl, dec!(0.00045)), dec!(2.660355));
        assert_eq!(fee(ntl, dec!(0.00015)), dec!(0.886785));
        assert_eq!(builder_fee(ntl, 10), dec!(0.591190));
        // 7.2: the maker row truncates rather than rounds (0.1040399.. -> 0.104039).
        assert_eq!(fee(dec!(849.9999), dec!(0.0001224)), dec!(0.104039));
        // 7.2: HYPE taker row.
        assert_eq!(
            fee(dec!(39.29) * dec!(71.877), dec!(0.0003672)),
            dec!(1.036990)
        );
    }

    #[test]
    fn margin_tiers_of_section_10() {
        let btc = meta(40, &[(dec!(0), 40), (dec!(150000000), 20)]);
        let t = tiers(&btc);
        assert_eq!(t[0].mmr, dec!(0.0125));
        assert_eq!(t[1].mmr, dec!(0.025));
        assert_eq!(t[1].deduction, dec!(1875000));
        assert_eq!(maintenance_margin(&btc, dec!(5911.90)), dec!(73.89875));
        // Continuous at the boundary.
        assert_eq!(maintenance_margin(&btc, dec!(150000000)), dec!(1875000));
        assert_eq!(tier_for(&btc, dec!(200000000)).max_leverage, 20);

        let small = meta(10, &[(dec!(0), 10), (dec!(3000000), 5)]);
        assert_eq!(tiers(&small)[1].deduction, dec!(150000));
        // Implicit table: one tier at the asset's leverage.
        let implicit = meta(3, &[]);
        assert_eq!(tiers(&implicit).len(), 1);
        assert_eq!(maintenance_margin(&implicit, dec!(600)), dec!(100));
    }

    #[test]
    fn liquidation_price_of_section_11() {
        let btc = meta(40, &[(dec!(0), 40), (dec!(150000000), 20)]);
        // 11.4: long 0.1 at mark 59119, account value 997.339645, maintenance 73.89875.
        let px = liquidation_px(
            &btc,
            dec!(0.1),
            dec!(59119),
            dec!(997.339645) - dec!(73.89875),
        );
        assert_eq!(px.map(|p| p.round_dp(4)), Some(dec!(49767.6998)));
        // 11.2: live cross short.
        let px = liquidation_px(
            &btc,
            dec!(-0.12459),
            dec!(59154.0),
            dec!(3088.68923) - dec!(7369.99686) / dec!(80),
        );
        assert_eq!(px.map(|p| p.round_dp(10)), Some(dec!(82908.4718568262)));
        // A long backed by more collateral than its notional has no liquidation price.
        assert_eq!(
            liquidation_px(&btc, dec!(0.1), dec!(59119), dec!(10000)),
            None
        );
        assert_eq!(liquidation_px(&btc, dec!(0), dec!(59119), dec!(10)), None);
    }

    #[test]
    fn position_accounting() {
        // Open long, add at a higher price: entry is size weighted.
        let a = apply_fill(dec!(0), dec!(0), Side::Bid, dec!(100), dec!(1), 6);
        assert_eq!(
            (a.dir.as_str(), a.closed_pnl, a.reopened),
            ("Open Long", dec!(0), true)
        );
        let b = apply_fill(a.szi, a.entry_ntl, Side::Bid, dec!(110), dec!(1), 6);
        assert_eq!(
            (b.szi, b.entry_ntl, b.reopened),
            (dec!(2), dec!(210), false)
        );
        // Reduce: entry price unchanged, PnL on the closed part.
        let c = apply_fill(b.szi, b.entry_ntl, Side::Ask, dec!(120), dec!(0.5), 6);
        assert_eq!(c.dir, "Close Long");
        assert_eq!(c.closed_pnl, dec!(7.5));
        assert_eq!(c.entry_ntl / c.szi, dec!(105));
        // Flip: closes 1.5 and opens 0.5 short at the fill price.
        let d = apply_fill(c.szi, c.entry_ntl, Side::Ask, dec!(100), dec!(2), 6);
        assert_eq!(d.dir, "Long > Short");
        assert_eq!(
            (d.szi, d.entry_ntl, d.closed_pnl),
            (dec!(-0.5), dec!(50), dec!(-7.5))
        );
        assert!(d.reopened);
        // 7.2: closing 39.29 short entered at 93.000 at 71.877.
        let e = apply_fill(
            dec!(-39.29),
            dec!(39.29) * dec!(93),
            Side::Bid,
            dec!(71.877),
            dec!(39.29),
            6,
        );
        assert_eq!(
            (e.dir.as_str(), e.closed_pnl, e.szi),
            ("Close Short", dec!(829.92267), dec!(0))
        );
        let f = apply_fill(dec!(-1), dec!(100), Side::Bid, dec!(90), dec!(3), 6);
        assert_eq!(
            (f.dir.as_str(), f.szi, f.closed_pnl),
            ("Short > Long", dec!(2), dec!(10))
        );
    }

    #[test]
    fn position_increase_ignores_the_closing_part() {
        assert_eq!(position_increase(dec!(1), dec!(-0.4)), dec!(0));
        assert_eq!(position_increase(dec!(1), dec!(-3)), dec!(1));
        assert_eq!(position_increase(dec!(-1), dec!(-2)), dec!(2));
        assert_eq!(position_increase(dec!(0), dec!(2)), dec!(2));
    }
}
