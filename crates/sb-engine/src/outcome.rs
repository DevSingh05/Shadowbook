//! HIP-4 `userOutcome` conversions: shares made and unmade without a counterparty.
//!
//! Each outcome `o` has two sides, `+10o` (side 0, Yes) and `+10o+1` (side 1, No), quoted in USDC
//! (only USDC-quoted outcomes are loaded, see `sb_feed::meta::assets_from_outcome_meta`):
//!
//! - **split** `amount` of `o`: `amount` USDC becomes `amount` Yes plus `amount` No;
//! - **merge** `amount` (or the most possible) of `o`: as many Yes and No become USDC;
//! - **negate** `amount` No of a question's named outcome `o`: becomes `amount` Yes of every
//!   other leg of the question (the other named outcomes and the fallback);
//! - **merge question** `amount` (or the most possible): one Yes of every leg becomes 1 USDC.
//!
//! Exactly one leg of a question settles Yes, so each conversion keeps the value of what is held.
//! Amounts are whole shares. Shares held by open sell orders cannot be converted.
//!
//! Entry notional (`entryNtl`) follows the shares: a split charges each side half the USDC, a
//! merge or negate moves the burnt shares' average cost.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::engine::{Account, Engine};
use crate::types::*;

/// One `userOutcome` conversion. The server resolves a question into its legs, so the command
/// carries everything the engine needs and replays without `outcomeMeta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeOp {
    /// USDC into a Yes and a No share of `outcome`.
    Split {
        /// Outcome id.
        outcome: u64,
        /// Shares of each side to make.
        amount: Decimal,
    },
    /// A Yes and a No share of `outcome` back into USDC; `None` merges all pairs held.
    Merge {
        /// Outcome id.
        outcome: u64,
        /// Pairs to merge.
        amount: Option<Decimal>,
    },
    /// No shares of `outcome` into Yes shares of each of `others`.
    Negate {
        /// The named outcome whose No is burnt.
        outcome: u64,
        /// Every other leg of the question: the other named outcomes and the fallback.
        others: Vec<u64>,
        /// Shares.
        amount: Decimal,
    },
    /// One Yes of every leg into 1 USDC; `None` merges every complete set held.
    MergeQuestion {
        /// Every leg of the question: its named outcomes and the fallback.
        legs: Vec<u64>,
        /// Sets to merge.
        amount: Option<Decimal>,
    },
}

/// Not enough free shares (or USDC) for the conversion. Wording is Shadowbook's own.
pub const ERR_OUTCOME_BALANCE: &str = "Insufficient balance for outcome conversion.";
/// An amount that is not a positive whole number of shares. Wording is Shadowbook's own.
pub const ERR_OUTCOME_AMOUNT: &str = "Invalid outcome amount.";
/// An outcome that is not listed (or not quoted in USDC). Wording is Shadowbook's own.
pub const ERR_OUTCOME_UNKNOWN: &str = "Unknown outcome.";

const USDC: &str = "USDC";

/// Shares of each token: `(token, amount)`.
type Shares = Vec<(String, Decimal)>;

/// The other side of an outcome coin: `#520` and `#521` are Yes and No of outcome 52.
pub fn twin(coin: &str) -> Option<String> {
    let enc: u64 = coin.strip_prefix('#')?.parse().ok()?;
    Some(format!("#{}", enc ^ 1))
}

fn side_token(outcome: u64, side: u64) -> String {
    format!("+{}", outcome * 10 + side)
}

fn side_coin(outcome: u64, side: u64) -> String {
    format!("#{}", outcome * 10 + side)
}

impl Engine {
    /// Apply a `userOutcome` conversion for `account`.
    pub(crate) fn outcome_op(
        &mut self,
        account: &str,
        op: &OutcomeOp,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        match self.try_outcome_op(account, op, fx) {
            Ok(()) => CommandOutcome::Default,
            Err(m) => CommandOutcome::Error(m.into()),
        }
    }

    fn try_outcome_op(
        &mut self,
        account: &str,
        op: &OutcomeOp,
        fx: &mut Vec<Effect>,
    ) -> Result<(), &'static str> {
        let whole = |a: Decimal| a > Decimal::ZERO && a.fract().is_zero();
        // Every side touched must be listed and tradable.
        let outcomes: Vec<u64> = match op {
            OutcomeOp::Split { outcome, .. } | OutcomeOp::Merge { outcome, .. } => vec![*outcome],
            OutcomeOp::Negate {
                outcome, others, ..
            } => std::iter::once(*outcome)
                .chain(others.iter().copied())
                .collect(),
            OutcomeOp::MergeQuestion { legs, .. } => legs.clone(),
        };
        if outcomes.is_empty() {
            return Err(ERR_OUTCOME_UNKNOWN);
        }
        for o in &outcomes {
            for side in 0..2 {
                let listed = self
                    .assets
                    .get(&side_coin(*o, side))
                    .is_some_and(|m| m.spot.is_some() && !m.is_delisted);
                if !listed {
                    return Err(ERR_OUTCOME_UNKNOWN);
                }
            }
        }
        let acct = self.accounts.get(account).ok_or(ERR_OUTCOME_BALANCE)?;
        let free = |token: &str| acct.spot_total(token) - self.spot_hold(acct, token, None);
        // (token, shares) burnt and minted, and the USDC paid (negative) or received.
        let (burn, mint, usdc): (Shares, Shares, Decimal) = match op {
            OutcomeOp::Split { outcome, amount } => {
                if !whole(*amount) {
                    return Err(ERR_OUTCOME_AMOUNT);
                }
                if free(USDC) < *amount {
                    return Err(ERR_OUTCOME_BALANCE);
                }
                let mint = (0..2).map(|s| (side_token(*outcome, s), *amount)).collect();
                (Vec::new(), mint, -*amount)
            }
            OutcomeOp::Merge { outcome, amount } => {
                let most = free(&side_token(*outcome, 0))
                    .min(free(&side_token(*outcome, 1)))
                    .floor();
                let n = amount.unwrap_or(most);
                if !whole(n) {
                    return Err(ERR_OUTCOME_AMOUNT);
                }
                if n > most {
                    return Err(ERR_OUTCOME_BALANCE);
                }
                let burn = (0..2).map(|s| (side_token(*outcome, s), n)).collect();
                (burn, Vec::new(), n)
            }
            OutcomeOp::Negate {
                outcome,
                others,
                amount,
            } => {
                if !whole(*amount) {
                    return Err(ERR_OUTCOME_AMOUNT);
                }
                if others.contains(outcome) {
                    return Err(ERR_OUTCOME_UNKNOWN);
                }
                let no = side_token(*outcome, 1);
                if free(&no) < *amount {
                    return Err(ERR_OUTCOME_BALANCE);
                }
                let mint = others
                    .iter()
                    .map(|o| (side_token(*o, 0), *amount))
                    .collect();
                (vec![(no, *amount)], mint, Decimal::ZERO)
            }
            OutcomeOp::MergeQuestion { legs, amount } => {
                let most = legs
                    .iter()
                    .map(|o| free(&side_token(*o, 0)))
                    .min()
                    .unwrap_or_default()
                    .floor();
                let n = amount.unwrap_or(most);
                if !whole(n) {
                    return Err(ERR_OUTCOME_AMOUNT);
                }
                if n > most {
                    return Err(ERR_OUTCOME_BALANCE);
                }
                let burn = legs.iter().map(|o| (side_token(*o, 0), n)).collect();
                (burn, Vec::new(), n)
            }
        };
        if let OutcomeOp::Merge { outcome, .. } = op {
            // Mainnet records a merge as two taker "Merge Outcome" fills at 0.5 per share,
            // charged like sells (userFills, 2026-12-16).
            let mut fees = Decimal::ZERO;
            for side in 0..2 {
                let token = side_token(*outcome, side);
                let acct = self.accounts.get_mut(account).ok_or(ERR_OUTCOME_BALANCE)?;
                let start_position = acct.spot_total(&token);
                let cost = burn_shares(acct, &[(token, usdc)]);
                let coin = side_coin(*outcome, side);
                let close = Close {
                    coin: &coin,
                    px: MERGE_PX,
                    sz: usdc,
                    cost,
                    start_position,
                    dir: "Merge Outcome",
                };
                fees += self.outcome_close_fill(account, &close, fx);
            }
            let acct = self.accounts.get_mut(account).ok_or(ERR_OUTCOME_BALANCE)?;
            acct.spot.entry(USDC.to_string()).or_default().total += usdc - fees;
            return Ok(());
        }
        let indices: Vec<(String, u32)> = mint
            .iter()
            .filter_map(|(t, _)| {
                let coin = format!("#{}", t.trim_start_matches('+'));
                let pair = self.assets.get(&coin)?.spot.as_ref()?;
                Some((t.clone(), pair.base.index))
            })
            .collect();
        let acct = self.accounts.get_mut(account).ok_or(ERR_OUTCOME_BALANCE)?;
        let cost = burn_shares(acct, &burn);
        let usdc_bal = acct.spot.entry(USDC.to_string()).or_default();
        usdc_bal.total += usdc;
        // A split's cost is the USDC paid, a negate's the No shares' cost; merges mint nothing.
        let basis = if usdc < Decimal::ZERO { -usdc } else { cost };
        let per = if mint.is_empty() {
            Decimal::ZERO
        } else {
            basis / Decimal::from(mint.len())
        };
        for (token, n) in mint {
            let b = acct.spot.entry(token.clone()).or_default();
            if let Some((_, i)) = indices.iter().find(|(t, _)| *t == token) {
                b.token = *i;
            }
            b.total += n;
            b.entry_ntl += per;
        }
        Ok(())
    }
}

/// Remove `burn` from the balances; returns the entry notional the burnt shares carried.
/// Price of each leg's `Merge Outcome` fill (mainnet userFills: both legs at `0.5`).
const MERGE_PX: Decimal = Decimal::from_parts(5, 0, 0, false, 1);

/// A system fill that closes outcome shares (settlement, merge).
pub(crate) struct Close<'a> {
    pub coin: &'a str,
    pub px: Decimal,
    pub sz: Decimal,
    /// Entry notional of the shares closed.
    pub cost: Decimal,
    pub start_position: Decimal,
    /// `"Settlement"` or `"Merge Outcome"`, as mainnet labels them.
    pub dir: &'static str,
}

impl Engine {
    /// Records `close` as a taker fill of `account` and returns its fee: the spot taker rate,
    /// scaled like a sell by the market's `deployerFeeScale`, on `px × sz`. Mainnet charges the
    /// same rate on its `Settlement` and `Merge Outcome` fills as on taker sells of that market
    /// (userFills of 8 traders, 2026-12-16), and no fee when the payout is zero.
    pub(crate) fn outcome_close_fill(
        &mut self,
        account: &str,
        close: &Close<'_>,
        fx: &mut Vec<Effect>,
    ) -> Decimal {
        let scale = self
            .assets
            .get(close.coin)
            .and_then(|m| m.deployer_fee_scale);
        let rate = crate::policy::market_fee_rate(
            self.spot_fee_rate(account, true, self.now),
            scale,
            false,
        );
        let ntl = close.px * close.sz;
        let fee = crate::policy::round_spot_fee(ntl * rate, crate::policy::USDC_WEI_DECIMALS);
        let (oid, tid) = (self.next_oid, self.next_tid);
        self.next_oid += 1;
        self.next_tid += 1;
        let fill = Fill {
            coin: close.coin.to_string(),
            px: close.px,
            sz: close.sz,
            side: sb_core::Side::Ask,
            time: self.now,
            start_position: close.start_position,
            dir: close.dir.to_string(),
            closed_pnl: ntl - close.cost,
            hash: crate::policy::TWAP_FILL_HASH.to_string(),
            oid,
            crossed: true,
            modelled: false,
            fee,
            tid,
            cloid: None,
            builder_fee: None,
            fee_token: "USDC".to_string(),
            queue: None,
            liquidation: None,
            twap_id: None,
        };
        if let Some(a) = self.accounts.get_mut(account) {
            a.fills.push(fill.clone());
        }
        fx.push(Effect::Fill {
            account: account.to_string(),
            fill,
        });
        fee
    }
}

fn burn_shares(acct: &mut Account, burn: &[(String, Decimal)]) -> Decimal {
    let mut cost = Decimal::ZERO;
    for (token, n) in burn {
        if let Some(b) = acct.spot.get_mut(token) {
            if b.total > Decimal::ZERO {
                let part = b.entry_ntl * (*n).min(b.total) / b.total;
                b.entry_ntl -= part;
                cost += part;
            }
            b.total -= *n;
            if b.total.is_zero() {
                b.entry_ntl = Decimal::ZERO;
            }
        }
    }
    cost
}

impl Engine {
    /// HIP-4 outcomes this exchange still lists or anyone holds shares of. A server restarted
    /// from a snapshot hands these to the feed, so outcomes that settled while it was down are
    /// still paid out.
    pub fn open_outcomes(&self) -> std::collections::BTreeSet<u64> {
        let listed = self
            .assets
            .values()
            .filter(|m| !m.is_delisted)
            .filter_map(|m| m.coin.strip_prefix('#'));
        let held = self.accounts.values().flat_map(|a| {
            a.spot
                .iter()
                .filter(|(_, b)| !b.total.is_zero())
                .filter_map(|(t, _)| t.strip_prefix('+'))
        });
        listed
            .chain(held)
            .filter_map(|enc| enc.parse::<u64>().ok())
            .map(|enc| enc / 10)
            .collect()
    }
}
