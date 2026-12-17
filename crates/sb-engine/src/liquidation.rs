//! The liquidation process of `docs/spec/trading-rules.md` section 11.
//!
//! On every mark update of a coin, each account holding that coin is checked: the cross account
//! when `cross account value < cross maintenance margin`, an isolated position when its own
//! equity is below its maintenance margin. A liquidatable account first has its open orders
//! canceled (`liquidatedCanceled`), then:
//!
//! - below `2/3` of maintenance the backstop takes the positions at their marks moved against the
//!   trader by the share of notional the equity covers, so the trader keeps nothing, and any
//!   residue of the remaining margin (the cross balance, or the isolated margin) is zeroed;
//! - otherwise every position is sent to the mirrored book as a market order in the same pass, by
//!   asset id, 20% of it when it is larger than the partial threshold and the account is not in
//!   its 30 s cooldown; what the book cannot absorb inside the slippage bound goes to the
//!   backstop.
//!
//! A backstop of a scope whose equity is negative first auto-deleverages: each position is closed
//! at the mark against the paper accounts holding the opposite side, best ADL rank first (see
//! `policy`, "Auto-deleveraging"), and the vault takes only what they cannot cover.
//!
//! Fills carry the `liquidation` object, and one [`Effect::Liquidation`] reports each pass.

use rust_decimal::{Decimal, RoundingStrategy};
use sb_core::{Address, Coin, Px, Side, Sz, Usd};

use crate::engine::{Account, Engine, USDC, coin_dex};
use crate::policy;
use crate::types::*;

/// What one liquidation acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    /// All cross positions and the cross balance of one perp dex (`""` = the first dex; every
    /// builder dex is its own clearinghouse).
    Cross(String),
    /// One isolated position and its margin.
    Isolated(Coin),
}

/// The perp dex whose clearinghouse a scope belongs to.
fn scope_dex(scope: &Scope) -> String {
    match scope {
        Scope::Cross(dex) => dex.clone(),
        Scope::Isolated(coin) => coin_dex(coin).to_string(),
    }
}

impl Engine {
    /// Check every account holding `coin`, cross before isolated (trading-rules 11.1, 14 item 8).
    pub(crate) fn check_liquidations(&mut self, coin: &str, fx: &mut Vec<Effect>) {
        if !self.config.liquidations {
            return;
        }
        let holders: Vec<(Address, bool)> = self
            .accounts
            .iter()
            .filter(|(_, a)| a.positions.get(coin).is_some_and(|p| !p.szi.is_zero()))
            .map(|(addr, a)| (addr.clone(), self.isolated_in(a, coin)))
            .collect();
        for (addr, isolated) in holders {
            let scope = if isolated {
                Scope::Isolated(coin.to_string())
            } else {
                Scope::Cross(coin_dex(coin).to_string())
            };
            if self.liquidatable(&addr, &scope) {
                self.liquidate(&addr, scope, fx);
            }
        }
    }

    /// `(equity, maintenance, notional)` of a scope.
    fn scope_figures(&self, addr: &str, scope: &Scope) -> Option<(Usd, Usd, Usd)> {
        let acct = self.accounts.get(addr)?;
        match scope {
            Scope::Cross(dex) => Some(self.cross_figures(acct, dex)),
            Scope::Isolated(coin) => self.iso_figures(acct, coin),
        }
    }

    fn liquidatable(&self, addr: &str, scope: &Scope) -> bool {
        self.scope_figures(addr, scope)
            .is_some_and(|(equity, mm, ntl)| ntl > Decimal::ZERO && equity < mm)
    }

    /// The perp dexes a scope spans: the cross pool of its dex ([`Engine::cross_pool`]), or an
    /// isolated position's dex.
    fn scope_pool(&self, acct: &Account, scope: &Scope) -> Vec<String> {
        match scope {
            Scope::Cross(dex) => self.cross_pool(acct, dex),
            Scope::Isolated(coin) => vec![coin_dex(coin).to_string()],
        }
    }

    /// `(coin, szi, notional)` of the scope's open positions, in liquidation order.
    fn scope_positions(&self, addr: &str, scope: &Scope) -> Vec<(Coin, Sz, Usd)> {
        let Some(acct) = self.accounts.get(addr) else {
            return Vec::new();
        };
        let pool = self.scope_pool(acct, scope);
        let mut out: Vec<(Coin, Sz, Usd)> = acct
            .positions
            .iter()
            .filter(|(c, p)| {
                !p.szi.is_zero()
                    && match scope {
                        Scope::Cross(_) => {
                            pool.iter().any(|d| d == coin_dex(c)) && !self.isolated_in(acct, c)
                        }
                        Scope::Isolated(coin) => *c == coin,
                    }
            })
            .map(|(c, p)| (c.clone(), p.szi, p.szi.abs() * self.mark_or_entry(c, p)))
            .collect();
        // By asset id, as mainnet orders them (`policy`, "Order of a multi-position cross
        // liquidation").
        out.sort_by_key(|(c, _, _)| {
            (
                self.assets.get(c).map_or(u32::MAX, |m| m.asset_id),
                c.clone(),
            )
        });
        out
    }

    fn liquidate(&mut self, addr: &Address, scope: Scope, fx: &mut Vec<Effect>) {
        let zero = Decimal::ZERO;
        let Some((equity, mm, ntl)) = self.scope_figures(addr, &scope) else {
            return;
        };
        let lid = self.next_lid.max(1);
        self.next_lid = lid + 1;
        let scope_dex = scope_dex(&scope);
        let isolated_coin = match &scope {
            Scope::Cross(_) => None,
            Scope::Isolated(c) => Some(c.clone()),
        };

        // Open orders go first (`liquidatedCanceled`). A unified account's pooled cross check
        // counts the spot USDC its orders hold, so its spot orders go too.
        let cancels: Vec<Oid> = self
            .accounts
            .get(addr)
            .map(|a| {
                let pool = self.scope_pool(a, &scope);
                let pooled = matches!(scope, Scope::Cross(_)) && self.unified_pooled(a, &scope_dex);
                a.open_orders
                    .iter()
                    .filter_map(|o| self.orders.get(o))
                    .filter(|o| match &isolated_coin {
                        None => {
                            pool.iter().any(|d| d == coin_dex(&o.coin))
                                && (pooled || !self.is_spot(&o.coin))
                                && (policy::LIQ_CANCELS_ALL_ORDERS_ON_CROSS
                                    || !self.isolated_in(a, &o.coin))
                        }
                        Some(c) => o.coin == *c,
                    })
                    .map(|o| o.oid)
                    .collect()
            })
            .unwrap_or_default();
        for oid in cancels {
            self.finish(oid, OrderStatus::LiquidatedCanceled, fx);
        }

        let cash_before = self
            .accounts
            .get(addr)
            .map_or(zero, |a| a.cash_of(&scope_dex));
        let mut method = LiquidationMethod::Market;
        let mut closed_ntl = zero;
        let mut adjustment = zero;
        if policy::below_backstop(equity, mm) {
            let (closed, adj) = self.backstop(addr, &scope, fx);
            closed_ntl += closed;
            adjustment += adj;
            method = LiquidationMethod::Backstop;
        } else {
            // Every position of the scope gets its order in the same pass.
            let in_cooldown = self
                .accounts
                .get(addr)
                .and_then(|a| a.liq_cooldown_until)
                .is_some_and(|t| self.now < t);
            let mut any_partial = false;
            for (coin, szi, pos_ntl) in self.scope_positions(addr, &scope) {
                let mark = self.reference_px(&coin).unwrap_or(pos_ntl / szi.abs());
                let sz_decimals = self.assets.get(&coin).map_or(0, |m| m.sz_decimals);
                let mut sz = szi.abs();
                let mut partial = false;
                if pos_ntl > self.config.liquidation_partial_threshold && !in_cooldown {
                    let part = (sz * policy::LIQ_PARTIAL_SHARE)
                        .round_dp_with_strategy(sz_decimals, RoundingStrategy::ToZero);
                    if part > zero && part < sz {
                        sz = part;
                        partial = true;
                    }
                }
                let filled = self.liquidation_order(addr, &coin, szi, sz, mark, &scope, fx);
                closed_ntl += filled * mark;
                if filled < sz {
                    // The book could not absorb it inside the bound.
                    let (closed, adj) = self.backstop(addr, &scope, fx);
                    closed_ntl += closed;
                    adjustment += adj;
                    method = LiquidationMethod::Backstop;
                    break;
                }
                any_partial |= partial;
            }
            if any_partial {
                let until = self.now.saturating_add(policy::LIQ_COOLDOWN_MS);
                if let Some(a) = self.accounts.get_mut(addr) {
                    a.liq_cooldown_until = Some(until);
                }
            }
            if policy::WRITE_OFF_NEGATIVE_AFTER_LIQUIDATION {
                adjustment += self.write_off(addr, &scope, cash_before);
            }
        }
        fx.push(Effect::Liquidation {
            account: addr.clone(),
            event: LiquidationEvent {
                lid,
                liquidated_user: addr.clone(),
                isolated_coin,
                method,
                liquidated_ntl_pos: ntl,
                liquidated_account_value: equity,
                closed_ntl,
                balance_adjustment: adjustment,
            },
        });
    }

    /// A liquidation order of the engine's own: recorded and open, then matched like a
    /// market-style IOC bounded around the mark. Returns the size filled.
    #[allow(clippy::too_many_arguments)]
    fn liquidation_order(
        &mut self,
        addr: &Address,
        coin: &str,
        szi: Sz,
        sz: Sz,
        mark: Px,
        scope: &Scope,
        fx: &mut Vec<Effect>,
    ) -> Sz {
        let side = if szi > Decimal::ZERO {
            Side::Ask
        } else {
            Side::Bid
        };
        let sz_decimals = self.assets.get(coin).map_or(0, |m| m.sz_decimals);
        // The node prices it from the book's midpoint, not the mark (`policy::mid_market_px`).
        let limit_px = match self
            .markets
            .get(coin)
            .map(|m| (m.best(Side::Bid), m.best(Side::Ask)))
        {
            Some((Some(b), Some(a))) => {
                policy::mid_market_px(side, b, a, policy::LIQ_SLIPPAGE, sz_decimals)
            }
            _ => policy::bounded_market_px(side, mark, policy::LIQ_SLIPPAGE, sz_decimals),
        };
        let liquidation = OrderLiquidation {
            method: LiquidationMethod::Market,
            mark_px: mark,
            isolated: matches!(scope, Scope::Isolated(_)),
            liquidated_user: None,
        };
        let order = self.system_order(addr, coin, side, limit_px, sz, liquidation, fx);
        let oid = order.oid;
        let hash = format!("0x{:064x}", self.take_seq());
        self.match_order(order, false, &hash, fx);
        let left = self.orders.get(&oid).map_or(sz, |o| o.sz);
        sz - left
    }

    /// The backstop takes the scope's positions at the mark with no fee, and the remaining
    /// margin with them (trading-rules 11.3 step 3). When the scope's equity is negative, each
    /// position is first closed against opposite-side paper accounts by ADL (step 4, see
    /// `policy` "Auto-deleveraging"); the liquidator vault takes the rest. Returns
    /// `(notional closed, adjustment)`.
    fn backstop(&mut self, addr: &Address, scope: &Scope, fx: &mut Vec<Effect>) -> (Usd, Usd) {
        let zero = Decimal::ZERO;
        let dex = scope_dex(scope);
        let cash_start = self.accounts.get(addr).map_or(zero, |a| a.cash_of(&dex));
        let figures = self.scope_figures(addr, scope);
        let adl = self.config.auto_deleverage
            && figures.is_some_and(|(equity, _, _)| policy::adl_applies(equity));
        // The share of notional the scope's equity covers: each position is taken that far
        // beyond its mark ([`policy::backstop_px`]).
        let share = figures
            .filter(|(_, _, ntl)| *ntl > zero)
            .map_or(zero, |(equity, _, ntl)| equity / ntl);
        let isolated = matches!(scope, Scope::Isolated(_));
        let mut closed = zero;
        for (coin, szi, ntl) in self.scope_positions(addr, scope) {
            let mark = self.reference_px(&coin).unwrap_or(ntl / szi.abs());
            let long = szi > zero;
            let sz_decimals = self.assets.get(&coin).map_or(0, |m| m.sz_decimals);
            let px = if adl {
                mark
            } else {
                policy::backstop_px(long, mark, share, sz_decimals)
            };
            let side = if long { Side::Ask } else { Side::Bid };
            let liquidation = OrderLiquidation {
                method: LiquidationMethod::Backstop,
                mark_px: mark,
                isolated,
                liquidated_user: None,
            };
            let order = self.system_order(addr, &coin, side, px, szi.abs(), liquidation, fx);
            let hash = format!("0x{:064x}", self.take_seq());
            let now = self.now;
            let mut left = szi.abs();
            if adl {
                for (cp, cp_sz) in self.adl_counterparties(addr, &coin, long, mark) {
                    if left.is_zero() {
                        break;
                    }
                    let q = left.min(cp_sz);
                    let cp_isolated = self
                        .accounts
                        .get(&cp)
                        .is_some_and(|a| self.isolated_in(a, &coin));
                    let cp_liq = OrderLiquidation {
                        method: LiquidationMethod::Adl,
                        mark_px: mark,
                        isolated: cp_isolated,
                        liquidated_user: Some(addr.clone()),
                    };
                    let cp_order =
                        self.system_order(&cp, &coin, side.opposite(), mark, q, cp_liq, fx);
                    self.fill(order.oid, mark, q, false, false, now, &hash, None, fx);
                    self.fill(cp_order.oid, mark, q, false, false, now, &hash, None, fx);
                    self.sweep_reduce_only(&cp, &coin, fx);
                    left -= q;
                }
            }
            if left > zero {
                // [LIVE] the liquidated user's backstop fill is `crossed: false`, the
                // liquidator's `true`.
                self.fill(order.oid, px, left, false, false, now, &hash, None, fx);
            }
            closed += szi.abs() * mark;
        }
        let (pool, pooled) = match self.accounts.get(addr) {
            Some(a) => (
                self.scope_pool(a, scope),
                !isolated && self.unified_pooled(a, &dex),
            ),
            None => return (closed, zero),
        };
        let Some(acct) = self.accounts.get_mut(addr) else {
            return (closed, zero);
        };
        let adjustment = match scope {
            // The trader keeps nothing in the cross account (every pooled one, and a unified
            // account's spot USDC with it).
            Scope::Cross(_) => {
                let mut adj = zero;
                for d in &pool {
                    adj -= acct.cash_of(d);
                    *acct.cash_mut(d) = zero;
                }
                if pooled && let Some(b) = acct.spot.get_mut(USDC) {
                    adj -= b.total;
                    b.total = zero;
                }
                adj
            }
            // The isolated margin went to the liquidator; the cross balance is untouched.
            Scope::Isolated(_) => {
                let adj = cash_start - acct.cash_of(&dex);
                *acct.cash_mut(&dex) += adj;
                adj
            }
        };
        (closed, adjustment)
    }

    /// After a book liquidation: a cross account left flat with a negative balance is reset to
    /// zero, and an isolated liquidation never takes from the cross balance.
    fn write_off(&mut self, addr: &Address, scope: &Scope, cash_before: Usd) -> Usd {
        let zero = Decimal::ZERO;
        let flat = self.scope_positions(addr, scope).is_empty();
        let pool = match self.accounts.get(addr) {
            Some(a) => self.scope_pool(a, scope),
            None => return zero,
        };
        let Some(acct) = self.accounts.get_mut(addr) else {
            return zero;
        };
        // A pooled cross balance is written off as one, on the first dex.
        let dex = match scope {
            Scope::Cross(_) => pool.first().cloned().unwrap_or_default(),
            Scope::Isolated(_) => scope_dex(scope),
        };
        let cash = match scope {
            Scope::Cross(_) => pool.iter().map(|d| acct.cash_of(d)).sum(),
            Scope::Isolated(_) => acct.cash_of(&dex),
        };
        let adjustment = match scope {
            Scope::Cross(_) if flat && cash < zero => -cash,
            Scope::Isolated(_) if cash < cash_before => cash_before - cash,
            _ => zero,
        };
        *acct.cash_mut(&dex) += adjustment;
        adjustment
    }

    /// Record an open order placed by the engine to liquidate `addr` (or, for ADL, to close the
    /// position of a counterparty of the liquidated account).
    #[allow(clippy::too_many_arguments)]
    fn system_order(
        &mut self,
        addr: &Address,
        coin: &str,
        side: Side,
        limit_px: Px,
        sz: Sz,
        liquidation: OrderLiquidation,
        fx: &mut Vec<Effect>,
    ) -> Order {
        let oid = self.next_oid;
        self.next_oid += 1;
        let order = Order {
            oid,
            account: addr.clone(),
            coin: coin.to_string(),
            side,
            limit_px,
            sz,
            orig_sz: sz,
            reduce_only: true,
            tif: Tif::Ioc,
            cloid: None,
            builder: None,
            timestamp: self.now,
            status: OrderStatus::Open,
            status_timestamp: self.now,
            queue: None,
            trigger: None,
            is_position_tpsl: false,
            parent: None,
            children: Vec::new(),
            waiting: false,
            liquidation: Some(liquidation),
        };
        self.orders.insert(oid, order.clone());
        if let Some(acct) = self.accounts.get_mut(addr) {
            acct.open_orders.insert(oid);
            acct.history.push(order.clone());
        }
        fx.push(Effect::OrderUpdate {
            order: order.clone(),
        });
        order
    }

    /// Paper accounts holding the opposite side of `coin` to a position of sign `liq_long`, best
    /// ADL rank first, ties by address: `(address, |szi|)` ([`policy::adl_rank`]).
    fn adl_counterparties(
        &self,
        liquidated: &str,
        coin: &str,
        liq_long: bool,
        mark: Px,
    ) -> Vec<(Address, Sz)> {
        let mut ranked: Vec<(Decimal, Address, Sz)> = self
            .accounts
            .iter()
            .filter(|(addr, _)| addr.as_str() != liquidated)
            .filter_map(|(addr, acct)| {
                let pos = acct.positions.get(coin)?;
                if pos.szi.is_zero() || (pos.szi > Decimal::ZERO) == liq_long {
                    return None;
                }
                let value = if self.isolated_in(acct, coin) {
                    self.iso_figures(acct, coin)?.0
                } else {
                    self.totals_in(acct, coin_dex(coin)).cross_value
                };
                let ntl = pos.szi.abs() * mark;
                let rank =
                    policy::adl_rank(pos.szi > Decimal::ZERO, mark, pos.entry_px(), ntl, value)?;
                Some((rank, addr.clone(), pos.szi.abs()))
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        ranked.into_iter().map(|(_, a, s)| (a, s)).collect()
    }
}
