//! A plain summary of a session per account, for terminals, scripts and CI: what `shadowbook
//! report` prints. Computed from the same [`Model`] the scope draws.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;

use crate::model::{Liquidity, Model};

/// One account's results over a session.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountReport {
    /// The account's address.
    pub account: String,
    /// What PnL is measured from: equity after the last reset, else the first recorded equity.
    pub start_equity: f64,
    /// Equity at the end of the session.
    pub end_equity: f64,
    /// Net flows into the default perp balance since the last reset.
    pub net_deposits: f64,
    /// `end_equity - start_equity - net_deposits`.
    pub pnl: f64,
    /// `pnl / start_equity`, in percent.
    pub return_pct: f64,
    /// Largest fall from a running peak, in USDC, since the last reset (from the equity samples:
    /// one per fill and up to 2000 more over the session).
    pub max_drawdown: f64,
    /// The same as a share of that peak, in percent.
    pub max_drawdown_pct: f64,
    /// Fill rows (an order's fills at one moment count once).
    pub fills: usize,
    /// Notional traded, in USDC.
    pub volume: f64,
    /// Fees paid, in the fee token (negative = rebates earned).
    pub fees: f64,
    /// Sum of realized PnL on closing fills.
    pub closed_pnl: f64,
    /// Closing fills with a positive realized PnL, as a share of closing fills, in percent.
    /// `None` without closing fills.
    pub win_rate_pct: Option<f64>,
    /// Share of volume by liquidity source, in percent.
    pub taker_pct: f64,
    /// Share of volume from modelled large taker walks.
    pub impact_pct: f64,
    /// Resting fills placed by the queue estimate.
    pub queue_pct: f64,
    /// Resting fills from inferred hidden turnover.
    pub churn_pct: f64,
    /// Liquidation fills.
    pub liquidation_pct: f64,
    /// Liquidations of the account.
    pub liquidations: usize,
    /// Coins it traded.
    pub coins: Vec<String>,
}

/// A whole session's report.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    /// Session name.
    pub session: String,
    /// Exchange time of the first and last step, in ms since the epoch.
    pub start_ms: u64,
    /// See `start_ms`.
    pub end_ms: u64,
    /// Accounts active in the session (see [`Model::active`]), busiest first.
    pub accounts: Vec<AccountReport>,
}

impl Report {
    /// Summarizes `model`.
    pub fn of(model: &Model, session: &str) -> Self {
        let end = model.end_ms;
        let mut accounts: Vec<AccountReport> = model
            .accounts
            .iter()
            .filter(|a| model.active.contains(a.as_str()))
            .filter_map(|a| account(model, a, end))
            .collect();
        accounts.sort_by(|a, b| b.fills.cmp(&a.fills).then(a.account.cmp(&b.account)));
        Report {
            session: session.to_string(),
            start_ms: model.start_ms,
            end_ms: end,
            accounts,
        }
    }

    /// The report as aligned text.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        let span = self.end_ms.saturating_sub(self.start_ms);
        let _ = writeln!(
            s,
            "session {}  ·  {}  ·  {} account(s)",
            self.session,
            crate::fmt::offset_short(span),
            self.accounts.len()
        );
        if self.accounts.is_empty() {
            s.push_str("\nNo account sent a command or filled in this session.\n");
            return s;
        }
        for a in &self.accounts {
            let _ = writeln!(s);
            let _ = writeln!(s, "{}  {}", a.account, a.coins.join(" "));
            let _ = writeln!(
                s,
                "  equity    {} → {}   PnL {} ({:+.2}%)",
                money(a.start_equity),
                money(a.end_equity),
                signed(a.pnl),
                a.return_pct
            );
            let _ = writeln!(s, "  net deposits  {}", signed(a.net_deposits));
            let _ = writeln!(
                s,
                "  drawdown  {} ({:.2}% of peak)",
                money(a.max_drawdown),
                a.max_drawdown_pct
            );
            if a.fills == 0 {
                let _ = writeln!(s, "  no fills");
                continue;
            }
            let win = a
                .win_rate_pct
                .map_or_else(|| "—".to_string(), |w| format!("{w:.0}%"));
            let _ = writeln!(
                s,
                "  fills     {}   volume {}   fees {}   realized {}   win rate {}",
                a.fills,
                money(a.volume),
                money(a.fees),
                signed(a.closed_pnl),
                win
            );
            let mut src = format!("  volume by source  taker {:.0}%", a.taker_pct);
            if a.impact_pct > 0.0 {
                let _ = write!(src, " · impact~ {:.0}%", a.impact_pct);
            }
            if a.queue_pct > 0.0 {
                let _ = write!(src, " · queue~ {:.0}%", a.queue_pct);
            }
            if a.churn_pct > 0.0 {
                let _ = write!(src, " · churn~ {:.0}%", a.churn_pct);
            }
            if a.liquidation_pct > 0.0 || a.liquidations > 0 {
                let _ = write!(
                    src,
                    " · liquidation {:.0}% ({} liquidation(s))",
                    a.liquidation_pct, a.liquidations
                );
            }
            let _ = writeln!(s, "{src}");
        }
        if self
            .accounts
            .iter()
            .any(|a| a.queue_pct + a.churn_pct > 0.0)
        {
            s.push_str(
                "\n~ estimated: resting fills come from a queue model of the real book, not a \
                 real match (docs/accuracy.md).\n",
            );
        }
        s
    }
}

fn account(model: &Model, a: &str, end: u64) -> Option<AccountReport> {
    let start_equity = model.baseline_equity(a, end)?;
    let end_equity = model.equity_at(a, end).unwrap_or(start_equity);
    let since = model.last_reset(a, end).map_or(0, |(t, _)| t);
    let (mut peak, mut dd, mut dd_pct) = (start_equity, 0.0_f64, 0.0_f64);
    for &(t, v) in model.equity_of(a) {
        if t < since || t > end {
            continue;
        }
        let v = v - model.net_deposits(a, t);
        peak = peak.max(v);
        if peak - v > dd {
            dd = peak - v;
            dd_pct = if peak > 0.0 { dd / peak * 100.0 } else { 0.0 };
        }
    }
    let f = |d: rust_decimal::Decimal| d.to_f64().unwrap_or(0.0);
    let (mut fills, mut volume, mut fees, mut closed) = (0, 0.0, 0.0, 0.0);
    let (mut closes, mut wins) = (0usize, 0usize);
    let mut by = [0.0_f64; 5];
    let mut coins = BTreeSet::new();
    for r in model.fills_of(a) {
        fills += 1;
        let ntl = f(r.px * r.sz);
        volume += ntl;
        fees += f(r.fee);
        closed += f(r.closed_pnl);
        if r.dir.starts_with("Close") || !r.closed_pnl.is_zero() {
            closes += 1;
            if r.closed_pnl.is_sign_positive() && !r.closed_pnl.is_zero() {
                wins += 1;
            }
        }
        let i = match r.liquidity {
            Liquidity::Taker => 0,
            Liquidity::Queue => 1,
            Liquidity::Churn => 2,
            Liquidity::Liquidation => 3,
            Liquidity::Impact => 4,
        };
        by[i] += ntl;
        coins.insert(r.coin.clone());
    }
    let share = |x: f64| {
        if volume > 0.0 {
            x / volume * 100.0
        } else {
            0.0
        }
    };
    let pnl = model.pnl(a, end, end_equity)?;
    Some(AccountReport {
        account: a.to_string(),
        start_equity: round(start_equity, 6),
        end_equity: round(end_equity, 6),
        net_deposits: round(model.net_deposits(a, end), 6),
        pnl: round(pnl, 6),
        return_pct: round(
            if start_equity > 0.0 {
                pnl / start_equity * 100.0
            } else {
                0.0
            },
            4,
        ),
        max_drawdown: round(dd, 6),
        max_drawdown_pct: round(dd_pct, 4),
        fills,
        volume: round(volume, 6),
        fees: round(fees, 6),
        closed_pnl: round(closed, 6),
        win_rate_pct: (closes > 0).then(|| round(wins as f64 / closes as f64 * 100.0, 4)),
        taker_pct: round(share(by[0]), 4),
        impact_pct: round(share(by[4]), 4),
        queue_pct: round(share(by[1]), 4),
        churn_pct: round(share(by[2]), 4),
        liquidation_pct: round(share(by[3]), 4),
        liquidations: model.liquidations.iter().filter(|l| l.account == a).count(),
        coins: coins.into_iter().collect(),
    })
}

/// `v` rounded to `dp` decimals, so JSON carries no float noise like `8.899999999999999`.
fn round(v: f64, dp: i32) -> f64 {
    let k = 10f64.powi(dp);
    (v * k).round() / k
}

fn money(v: f64) -> String {
    crate::fmt::float(v, 2)
}

fn signed(v: f64) -> String {
    crate::fmt::signed_float(v, 2)
}
