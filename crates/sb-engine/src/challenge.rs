//! Prop-firm challenge rules: per-account loss limits an operator sets through the admin API.
//! Shadowbook's own feature; Hyperliquid has nothing like it.
//!
//! An account's challenge equity is the account value of every perp dex it uses (the first dex
//! and each builder dex) plus its spot USDC and the spot tokens that trade against USDC, valued
//! at that pair's reference price. Money that arrives or leaves without trading (`Fund`, transfers)
//! moves the start, day-start and peak equity by the same amount, so a deposit is never profit
//! and a withdrawal never a loss.
//!
//! After every command, market event and mark override, each challenged account is checked:
//!
//! - the UTC day rolled over: the day-start equity becomes the current equity (the first check
//!   of the day, which is the first event after midnight);
//! - `peak = max(peak, equity)`;
//! - `equity - start >= profit_target`: the target is marked reached (informational);
//! - `day_start - equity > max_daily_loss`, else `peak - equity > max_drawdown`: breached.
//!
//! A breach cancels the account's open orders and running TWAPs, sends a reduce-only IOC at most
//! 10% through the mark for every open perp position (what the book cannot absorb stays open),
//! and locks the account. Whatever stays open is sent again every [`CLOSE_RETRY_MS`] of exchange
//! time until it is flat. The lock: any request that could add risk (an order, modify, TWAP or trailing
//! stop that is not reduce-only) is refused as a whole with [`Breach::message`]. Setting new
//! rules starts a new challenge and unlocks; clearing them removes it.

use rust_decimal::Decimal;
use sb_core::{Side, TimeMs, Usd};
use serde::{Deserialize, Serialize};

use std::collections::BTreeSet;

use crate::engine::{Account, Engine, MS_PER_DAY, coin_dex};
use crate::policy;
use crate::types::*;

/// The limits of one challenge, all optional, in USDC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeRules {
    /// Largest allowed drop from the UTC day's starting equity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_daily_loss: Option<Usd>,
    /// Largest allowed drop from the highest equity seen since the rules were set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drawdown: Option<Usd>,
    /// Profit over the starting equity that marks the challenge passed. Locks nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profit_target: Option<Usd>,
}

impl ChallengeRules {
    /// True when no rule is set.
    pub fn is_empty(&self) -> bool {
        self.max_daily_loss.is_none() && self.max_drawdown.is_none() && self.profit_target.is_none()
    }
}

/// A loss rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChallengeRule {
    /// [`ChallengeRules::max_daily_loss`].
    MaxDailyLoss,
    /// [`ChallengeRules::max_drawdown`].
    MaxDrawdown,
}

impl ChallengeRule {
    /// `maxDailyLoss` / `maxDrawdown`, as the admin API spells them.
    pub fn as_str(&self) -> &'static str {
        match self {
            ChallengeRule::MaxDailyLoss => "maxDailyLoss",
            ChallengeRule::MaxDrawdown => "maxDrawdown",
        }
    }

    fn words(&self) -> &'static str {
        match self {
            ChallengeRule::MaxDailyLoss => "max daily loss",
            ChallengeRule::MaxDrawdown => "max drawdown",
        }
    }
}

/// The breach that locked an account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breach {
    /// The rule broken.
    pub rule: ChallengeRule,
    /// Its limit.
    pub limit: Usd,
    /// The loss measured against it.
    pub loss: Usd,
    /// Challenge equity when it was detected.
    pub equity: Usd,
    /// Exchange time of the detection.
    pub time_ms: TimeMs,
}

impl Breach {
    /// The error a locked account's orders get:
    /// `Shadowbook: account locked: max daily loss of 500 USDC breached`.
    pub fn message(&self) -> String {
        format!(
            "Shadowbook: account locked: {} of {} USDC breached",
            self.rule.words(),
            self.limit.normalize()
        )
    }
}

/// A running challenge: the rules and what the checks keep track of.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    /// The rules.
    pub rules: ChallengeRules,
    /// Exchange time the rules were set.
    pub set_at: TimeMs,
    /// Equity when the rules were set, plus net deposits since.
    pub start_equity: Usd,
    /// UTC day (days since the epoch) of `day_start_equity`.
    pub day: u64,
    /// Equity at the first check of `day`, plus net deposits since.
    pub day_start_equity: Usd,
    /// Highest equity seen since the rules were set, plus net deposits since.
    pub peak_equity: Usd,
    /// The breach that locked the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breach: Option<Breach>,
    /// When the profit target was first reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_reached_at: Option<TimeMs>,
    /// When positions were last sent to the book after the breach; retried every
    /// [`CLOSE_RETRY_MS`] while any remain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_close_ms: Option<TimeMs>,
}

/// How often a breached account's remaining positions are sent to the book again.
pub const CLOSE_RETRY_MS: TimeMs = 1_000;

/// Error for a limit that is not a positive amount.
pub const ERR_CHALLENGE_LIMIT: &str = "Shadowbook: challenge limits must be positive amounts";

impl Engine {
    /// Challenge equity of an account (see the module documentation).
    pub(crate) fn challenge_equity_of(&self, acct: &Account) -> Usd {
        // Every perp dex the account holds money or positions on: the first one and each
        // builder (HIP-3) dex, so moving USDC between them is neither a deposit nor a loss.
        let mut dexes: BTreeSet<&str> = acct
            .dex_cash
            .keys()
            .map(String::as_str)
            .chain(acct.positions.keys().map(|c| coin_dex(c)))
            .collect();
        dexes.insert("");
        let mut equity: Usd = dexes
            .into_iter()
            .map(|dex| self.totals_in(acct, dex).account_value())
            .sum();
        for (token, b) in &acct.spot {
            if b.total.is_zero() {
                continue;
            }
            if token == "USDC" {
                equity += b.total;
                continue;
            }
            let px = self
                .assets
                .iter()
                .find(|(_, m)| {
                    m.spot
                        .as_ref()
                        .is_some_and(|p| p.base.name == *token && p.quote.name == "USDC")
                })
                .and_then(|(coin, _)| self.reference_px(coin));
            if let Some(px) = px {
                equity += b.total * px;
            }
        }
        equity
    }

    /// Challenge equity of `address`, `None` for an unknown account.
    pub fn challenge_equity(&self, address: &str) -> Option<Usd> {
        self.accounts
            .get(address)
            .map(|a| self.challenge_equity_of(a))
    }

    /// The whole account's value: every perp dex plus spot USDC and USDC-quoted spot tokens at
    /// their price (the challenge equity). `None` for an unknown account. Mainnet's `portfolio`
    /// windows without the `perp` prefix, and its leaderboard, count the same.
    pub fn total_equity(&self, address: &str) -> Option<Usd> {
        self.challenge_equity(address)
    }

    /// The account's challenge, if rules are set.
    pub fn challenge(&self, address: &str) -> Option<&Challenge> {
        self.accounts.get(address)?.challenge.as_ref()
    }

    /// `SetChallengeRules`: start a new challenge at the current equity, or remove it.
    pub(crate) fn set_challenge(
        &mut self,
        account: &str,
        rules: Option<ChallengeRules>,
    ) -> CommandOutcome {
        let rules = rules.filter(|r| !r.is_empty());
        if let Some(r) = &rules {
            let valid =
                |v: Option<Usd>| v.is_none_or(|v| v > Decimal::ZERO && v <= policy::MAX_MAGNITUDE);
            if !(valid(r.max_daily_loss) && valid(r.max_drawdown) && valid(r.profit_target)) {
                return CommandOutcome::Error(ERR_CHALLENGE_LIMIT.into());
            }
        }
        let Some(equity) = self.challenge_equity(account) else {
            return CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into());
        };
        let now = self.now;
        if let Some(a) = self.accounts.get_mut(account) {
            a.challenge = rules.map(|rules| Challenge {
                rules,
                set_at: now,
                start_equity: equity,
                day: now / MS_PER_DAY,
                day_start_equity: equity,
                peak_equity: equity,
                breach: None,
                target_reached_at: None,
                last_close_ms: None,
            });
        }
        CommandOutcome::Default
    }

    /// Money that moved in (positive) or out of the challenge equity without trading.
    pub(crate) fn challenge_deposit(&mut self, account: &str, amount: Usd) {
        if let Some(c) = self
            .accounts
            .get_mut(account)
            .and_then(|a| a.challenge.as_mut())
        {
            c.start_equity += amount;
            c.day_start_equity += amount;
            c.peak_equity += amount;
        }
    }

    /// The refusal for a request that could add risk on a locked account.
    pub(crate) fn challenge_lock(&self, account: &str, command: &Command) -> Option<String> {
        let breach = self.challenge(account)?.breach.as_ref()?;
        let adds_risk = match command {
            Command::Order { orders, .. } => orders.iter().any(|o| !o.reduce_only),
            Command::Modify(m) => !m.order.reduce_only,
            Command::BatchModify { modifies } => modifies.iter().any(|m| !m.order.reduce_only),
            Command::TwapOrder { reduce_only, .. } => !reduce_only,
            Command::TrailingStop { order, .. } => !order.reduce_only,
            _ => false,
        };
        adds_risk.then(|| breach.message())
    }

    /// Check every challenged account (see the module documentation).
    pub(crate) fn check_challenges(&mut self, fx: &mut Vec<Effect>) {
        let retry: Vec<String> = self
            .accounts
            .iter()
            .filter(|(_, a)| {
                a.challenge.as_ref().is_some_and(|c| {
                    c.breach.is_some()
                        && c.last_close_ms
                            .is_none_or(|t| self.now >= t.saturating_add(CLOSE_RETRY_MS))
                }) && a.positions.values().any(|p| !p.szi.is_zero())
            })
            .map(|(k, _)| k.clone())
            .collect();
        for addr in retry {
            self.challenge_close(&addr, fx);
        }
        let addrs: Vec<String> = self
            .accounts
            .iter()
            .filter(|(_, a)| a.challenge.as_ref().is_some_and(|c| c.breach.is_none()))
            .map(|(k, _)| k.clone())
            .collect();
        let now = self.now;
        let day = now / MS_PER_DAY;
        for addr in addrs {
            let Some(equity) = self.challenge_equity(&addr) else {
                continue;
            };
            let Some(c) = self
                .accounts
                .get_mut(&addr)
                .and_then(|a| a.challenge.as_mut())
            else {
                continue;
            };
            if c.day != day {
                c.day = day;
                c.day_start_equity = equity;
            }
            c.peak_equity = c.peak_equity.max(equity);
            if c.target_reached_at.is_none()
                && c.rules
                    .profit_target
                    .is_some_and(|t| equity - c.start_equity >= t)
            {
                c.target_reached_at = Some(now);
            }
            let daily = (c.day_start_equity - equity, c.rules.max_daily_loss);
            let drawdown = (c.peak_equity - equity, c.rules.max_drawdown);
            let broken = [
                (ChallengeRule::MaxDailyLoss, daily),
                (ChallengeRule::MaxDrawdown, drawdown),
            ]
            .into_iter()
            .find_map(|(rule, (loss, limit))| {
                limit.filter(|l| loss > *l).map(|limit| (rule, loss, limit))
            });
            let Some((rule, loss, limit)) = broken else {
                continue;
            };
            let breach = Breach {
                rule,
                limit,
                loss,
                equity,
                time_ms: now,
            };
            c.breach = Some(breach.clone());
            self.challenge_breach(&addr, breach, fx);
        }
    }

    /// Cancel everything open, send the positions to the book, and report the breach.
    fn challenge_breach(&mut self, addr: &String, breach: Breach, fx: &mut Vec<Effect>) {
        fx.push(Effect::Warning {
            account: Some(addr.clone()),
            warning: Warning::ChallengeBreached {
                rule: breach.rule,
                limit: breach.limit,
                loss: breach.loss,
                equity: breach.equity,
            },
        });
        let now = self.now;
        let Some(acct) = self.accounts.get_mut(addr) else {
            return;
        };
        for t in acct
            .twaps
            .values_mut()
            .filter(|t| t.status == TwapStatus::Running)
        {
            t.status = TwapStatus::Canceled;
            t.ended = Some(now);
        }
        let open: Vec<Oid> = acct.open_orders.iter().copied().collect();
        for oid in open {
            self.finish(oid, OrderStatus::Canceled, fx);
        }
        self.challenge_close(addr, fx);
    }

    /// Send every open perp position of a breached account to the book: a reduce-only IOC at
    /// most 10% through the mark.
    fn challenge_close(&mut self, addr: &String, fx: &mut Vec<Effect>) {
        let now = self.now;
        let Some(acct) = self.accounts.get_mut(addr) else {
            return;
        };
        if let Some(c) = acct.challenge.as_mut() {
            c.last_close_ms = Some(now);
        }
        let positions: Vec<(String, Decimal)> = acct
            .positions
            .iter()
            .filter(|(_, p)| !p.szi.is_zero())
            .map(|(c, p)| (c.clone(), p.szi))
            .collect();
        for (coin, szi) in positions {
            let Some(mark) = self.reference_px(&coin) else {
                continue;
            };
            let side = if szi > Decimal::ZERO {
                Side::Ask
            } else {
                Side::Bid
            };
            let sz_decimals = self.assets.get(&coin).map_or(0, |m| m.sz_decimals);
            let req = OrderRequest {
                coin,
                side,
                limit_px: policy::bounded_market_px(
                    side,
                    mark,
                    policy::TRIGGER_MARKET_SLIPPAGE,
                    sz_decimals,
                ),
                sz: szi.abs(),
                reduce_only: true,
                kind: OrderKind::Limit { tif: Tif::Ioc },
                cloid: None,
            };
            let hash = format!("0x{:064x}", self.take_seq());
            self.place_internal(addr, req, &hash, fx);
        }
    }
}
