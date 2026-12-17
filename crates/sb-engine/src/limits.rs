//! Exchange-wide limits and the fee schedule: the price band and open-interest caps of
//! `docs/spec/trading-rules.md` section 4, and the volume, staking and referral fee discounts of
//! section 7. The single-order checks themselves sit in `Engine::check_static` /
//! `check_dynamic`; this module holds the parts that need more than one order or account.

use std::collections::BTreeSet;

use rust_decimal::Decimal;
use sb_core::Coin;

use crate::engine::{Account, Engine};
use crate::policy;
use crate::rules;
use crate::types::{CommandOutcome, Effect, OrderRequest, OrderStatus};

/// The rates that apply to an account's next fill (trading-rules 7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeRates {
    /// VIP tier, 0-6.
    pub tier: u32,
    /// `userCrossRate`: tier rate after the staking discount, before the referral discount.
    pub user_cross: Decimal,
    /// `userAddRate`, same convention.
    pub user_add: Decimal,
    /// Active staking discount.
    pub staking: Decimal,
    /// Its `bpsOfMaxSupply` (HYPE cutoff / 100000: 10 HYPE is 0.0001 bps of 1B).
    pub staking_bps: Decimal,
    /// Active referral discount.
    pub referral: Decimal,
    /// Rate charged on a taker fill.
    pub taker: Decimal,
    /// Rate charged on a maker fill.
    pub maker: Decimal,
}

impl Engine {
    /// The whole-request error of trading-rules 4.1 when any order's limit price is more than 80%
    /// away from its coin's reference price on the aggressive side
    /// ([`policy::outside_price_band`]). Perp orders of [`policy::PRICE_BAND_EXEMPT`] accounts
    /// are not checked.
    pub(crate) fn price_band_error<'a>(
        &self,
        account: &str,
        mut orders: impl Iterator<Item = &'a OrderRequest>,
    ) -> Option<CommandOutcome> {
        let exempt = policy::PRICE_BAND_EXEMPT
            .iter()
            .any(|a| a.eq_ignore_ascii_case(account));
        orders
            .any(|o| {
                if exempt && !self.is_spot(&o.coin) {
                    return false;
                }
                let m = self.markets.get(&o.coin);
                policy::band_reference_px(
                    m.and_then(|m| m.mark_px),
                    m.and_then(|m| m.oracle_px),
                    self.reference_px(&o.coin),
                )
                // A price that is not positive is the per-order `Order has invalid price.`.
                .is_some_and(|r| {
                    o.limit_px > Decimal::ZERO && policy::outside_price_band(o.side, o.limit_px, r)
                })
            })
            .then(|| CommandOutcome::Error(policy::ERR_PRICE_BAND.into()))
    }

    /// Replace the list of coins at their open-interest cap (trading-rules 4.3). Open orders in a
    /// coin that just joined the list and that would grow or flip their account's position are
    /// canceled with `openInterestCapCanceled`.
    pub(crate) fn set_open_interest_capped(&mut self, coins: Vec<Coin>, fx: &mut Vec<Effect>) {
        let coins: BTreeSet<Coin> = coins.into_iter().collect();
        let added: BTreeSet<Coin> = coins.difference(&self.oi_capped).cloned().collect();
        self.oi_capped = coins;
        if !policy::CANCEL_RESTING_ON_OI_CAP || added.is_empty() {
            return;
        }
        let doomed: Vec<_> = self
            .orders
            .values()
            .filter(|o| o.status.is_open() && !o.waiting && added.contains(&o.coin))
            .filter(|o| {
                let szi = self
                    .accounts
                    .get(&o.account)
                    .and_then(|a| a.positions.get(&o.coin))
                    .map_or(Decimal::ZERO, |p| p.szi);
                !o.reduce_only
                    && rules::position_increase(szi, o.side.sign() * o.sz) > Decimal::ZERO
            })
            .map(|o| o.oid)
            .collect();
        for oid in doomed {
            self.finish(oid, OrderStatus::OpenInterestCapCanceled, fx);
        }
    }

    /// Coins currently at their open-interest cap.
    pub fn open_interest_capped(&self) -> &BTreeSet<Coin> {
        &self.oi_capped
    }

    /// Fee rates of `acct` for a fill on UTC day `today` (trading-rules 7.1, 7.2): the VIP tier
    /// from the 14 completed days before today, then the staking discount, then the referral
    /// discount. Rebates (rates ≤ 0) are not discounted. Tier 0 uses the configured base rates.
    pub(crate) fn fee_rates(&self, acct: &Account, today: u64) -> FeeRates {
        let zero = Decimal::ZERO;
        let one = Decimal::ONE;
        let vlm: Decimal = acct
            .daily_vlm
            .range(policy::fee_tier_window(today))
            .map(|(_, (taker, maker))| *taker + *maker)
            .sum();
        let mut tier = 0;
        let (mut cross, mut add) = (self.config.taker_fee_rate, self.config.maker_fee_rate);
        for (i, (cutoff, t, m)) in policy::VIP_TIERS.iter().enumerate() {
            if vlm > *cutoff {
                tier = i as u32 + 1;
                (cross, add) = (*t, *m);
            }
        }
        let (staking, staking_bps) = policy::STAKING_TIERS
            .iter()
            .rev()
            .find(|(hype, _)| acct.hype_staked > *hype)
            .map_or((zero, zero), |(hype, d)| {
                (*d, *hype / Decimal::from(100_000))
            });
        let discount = |rate: Decimal, d: Decimal| {
            if rate > zero { rate * (one - d) } else { rate }
        };
        let user_cross = discount(cross, staking);
        let user_add = discount(add, staking);
        let referral = if policy::referral_active(acct.referred, acct.cum_vlm) {
            policy::REFERRAL_DISCOUNT
        } else {
            zero
        };
        FeeRates {
            tier,
            user_cross,
            user_add,
            staking,
            staking_bps,
            referral,
            taker: discount(user_cross, referral),
            maker: discount(user_add, referral),
        }
    }
}
