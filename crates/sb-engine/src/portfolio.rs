//! What `portfolio` and the leaderboard value an account at, and the volume they count.
//!
//! Mainnet's `portfolio` (2026-12-16) answers two series per window. The `perp*` windows value
//! every perp dex clearinghouse of the account: a first-dex value of 15000.794492 and an `xyz`
//! value of 0.009352 sampled as 15000.803844. The plain windows add the spot balances (USDC and
//! every token at its price) and the equity of vault shares: an account with no perp and
//! 317971.66 in HLP is worth 337899.83 there. The volume is the sum over the
//! account's fills, taker and maker, of `px × sz` rounded down to the cent: 147 fills of one
//! week summed that way give 694478.06, mainnet's `vlm`, where the unrounded sum is 694478.73.

use rust_decimal::{Decimal, RoundingStrategy};
use sb_core::{Px, Usd};

use crate::engine::{Account, Engine, coin_dex};

/// A fill's contribution to `portfolio` volume: its notional rounded down to the cent.
pub fn fill_vlm(ntl: Decimal) -> Decimal {
    ntl.round_dp_with_strategy(2, RoundingStrategy::ToZero)
}

impl Engine {
    /// Value of every perp dex clearinghouse of the account (the first dex and each builder dex
    /// it holds collateral or positions on, each in its collateral token at face value).
    pub fn perp_value(&self, address: &str) -> Usd {
        self.accounts
            .get(address)
            .map_or(Decimal::ZERO, |a| self.perp_value_of(a))
    }

    /// Spot balances in USDC: USDC itself and every token with a USDC pair at that pair's
    /// reference price (HIP-4 outcome shares included). A token with no price counts 0.
    pub fn spot_value(&self, address: &str) -> Usd {
        self.accounts
            .get(address)
            .map_or(Decimal::ZERO, |a| self.spot_value_of(a))
    }

    /// The account's whole value: perp dexes, spot and the equity of the vault shares it holds.
    /// Sub-accounts are separate accounts and not included.
    pub fn total_value(&self, address: &str) -> Usd {
        let vaults: Decimal = self
            .vault_equities_of(address)
            .iter()
            .map(|(_, v, _)| *v)
            .sum();
        self.perp_value(address) + self.spot_value(address) + vaults
    }

    /// USDC price of a spot token: 1 for USDC, else its USDC pair's reference price. A token
    /// with no USDC pair is priced through a pair quoted in another token that has one: on
    /// mainnet `AXL` and `STHYPE` trade only against `USDH`, `RUBT` only against `USDT0`
    /// (`spotMeta`, 2026-12-16), and each of those quotes has a USDC pair.
    pub fn token_px(&self, token: &str) -> Option<Px> {
        if token == "USDC" {
            return Some(Decimal::ONE);
        }
        let pair_px = |quote: &str| {
            self.assets
                .iter()
                .find(|(_, m)| {
                    m.spot
                        .as_ref()
                        .is_some_and(|p| p.base.name == token && p.quote.name == quote)
                })
                .and_then(|(coin, _)| self.reference_px(coin))
        };
        if let Some(px) = pair_px("USDC") {
            return Some(px);
        }
        self.assets.values().find_map(|m| {
            let p = m.spot.as_ref().filter(|p| p.base.name == token)?;
            let quote = p.quote.name.as_str();
            let quote_usdc = self
                .assets
                .iter()
                .find(|(_, q)| {
                    q.spot
                        .as_ref()
                        .is_some_and(|qp| qp.base.name == quote && qp.quote.name == "USDC")
                })
                .and_then(|(coin, _)| self.reference_px(coin))?;
            Some(pair_px(quote)? * quote_usdc)
        })
    }

    pub(crate) fn perp_value_of(&self, acct: &Account) -> Usd {
        let mut dexes: Vec<&str> = vec![""];
        dexes.extend(acct.dex_cash.keys().map(String::as_str));
        dexes.extend(acct.positions.keys().map(|c| coin_dex(c)));
        dexes.sort_unstable();
        dexes.dedup();
        dexes
            .into_iter()
            .map(|d| self.totals_in(acct, d).account_value())
            .sum()
    }

    pub(crate) fn spot_value_of(&self, acct: &Account) -> Usd {
        acct.spot
            .iter()
            .filter(|(_, b)| !b.total.is_zero())
            .filter_map(|(token, b)| self.token_px(token).map(|px| b.total * px))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn fill_volume_is_rounded_down_to_the_cent() {
        assert_eq!(fill_vlm(dec!(1234.56789)), dec!(1234.56));
        assert_eq!(fill_vlm(dec!(0.009)), dec!(0));
        assert_eq!(fill_vlm(dec!(60001.0)), dec!(60001.00));
    }
}
