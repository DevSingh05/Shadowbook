//! A plain summary of a session per account, for terminals, scripts and CI: what `shadowbook
//! report` prints. Computed from the same [`Model`] the scope draws.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;

use crate::model::{FillRow, Liquidity, Model};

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
    /// Fills, as `userFills` lists them (an order eaten by several trades at one moment fills
    /// in several pieces, each counted).
    pub fills: usize,
    /// Notional traded, in USDC.
    pub volume: f64,
    /// Fees paid, in the fee token (negative = rebates earned).
    pub fees: f64,
    /// Sum of realized PnL on closing fills.
    pub closed_pnl: f64,
    /// Closing fills with a positive realized PnL, as a share of closing fills, in percent.
    /// `None` without closing fills. Per fill, not per round trip: see `trip_win_rate_pct`.
    pub win_rate_pct: Option<f64>,
    /// `closed_pnl - fees`: realized PnL net of every fee paid. Unlike `pnl` it leaves out
    /// funding and open positions.
    pub net_closed_pnl: f64,
    /// Round trips closed in the session: a perp position in one coin going from flat to
    /// non-zero and back to flat. A fill that flips the position closes one trip and opens the
    /// next. Only trips that opened in the session count; a position open at its start is not
    /// one.
    pub trips: usize,
    /// Round trips still open at the end of the session (in no other trip figure).
    pub open_trips: usize,
    /// Trips with a positive net PnL: realized PnL minus the fees of the trip's fills. A
    /// flipping fill's fee is split by size between the trip it closes and the one it opens.
    pub trip_wins: usize,
    /// Trips with a negative net PnL. A trip at exactly zero is neither.
    pub trip_losses: usize,
    /// `trip_wins / trips`, in percent. `None` without trips.
    pub trip_win_rate_pct: Option<f64>,
    /// Mean net PnL of the winning trips. `None` without wins.
    pub avg_win: Option<f64>,
    /// Mean net PnL of the losing trips (negative). `None` without losses.
    pub avg_loss: Option<f64>,
    /// Net PnL of the best winning trip. `None` without wins.
    pub largest_win: Option<f64>,
    /// Net PnL of the worst losing trip (negative). `None` without losses.
    pub largest_loss: Option<f64>,
    /// Sum of the winning trips' net PnL over the absolute sum of the losing trips'. `None`
    /// without losses.
    pub profit_factor: Option<f64>,
    /// Mean time from a trip's first fill to its last, in ms. `None` without trips.
    pub avg_hold_ms: Option<f64>,
    /// Annualized Sharpe ratio of hourly equity returns since the last reset, risk-free rate 0:
    /// `mean(r) / stdev(r) * sqrt(24 * 365)`. The equity curve is read at every whole hour
    /// after the last reset (or the session start): `r` is the change in account value over
    /// the hour less the change in net deposits, over the value at the hour's start. A partial
    /// last hour is left out. `stdev` is the sample standard deviation (n - 1). `None` with
    /// fewer than two complete hourly returns or no variance.
    pub sharpe: Option<f64>,
    /// Like `sharpe`, over the downside deviation `sqrt(sum(min(r, 0)^2) / n)` instead of the
    /// standard deviation. `None` with fewer than two hourly returns or no negative one.
    pub sortino: Option<f64>,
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
            let _ = writeln!(s, "{}", ratios_text(a.sharpe, a.sortino));
            if a.fills == 0 {
                let _ = writeln!(s, "  no fills");
                continue;
            }
            let win = a
                .win_rate_pct
                .map_or_else(|| "—".to_string(), |w| format!("{w:.0}%"));
            let _ = writeln!(
                s,
                "  fills     {}   volume {}   fees {}   realized {}   net of fees {}   fill win rate {}",
                a.fills,
                money(a.volume),
                money(a.fees),
                signed(a.closed_pnl),
                signed(a.net_closed_pnl),
                win
            );
            trips_text(&mut s, a);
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

/// The round-trip lines of the text report.
fn trips_text(s: &mut String, a: &AccountReport) {
    let open = if a.open_trips > 0 {
        format!(" (+{} open)", a.open_trips)
    } else {
        String::new()
    };
    if a.trips == 0 {
        let _ = writeln!(s, "  round trips  none closed{open}");
        return;
    }
    let opt = |v: Option<f64>| v.map_or_else(|| "—".to_string(), signed);
    let _ = writeln!(
        s,
        "  round trips  {}{open}   won {} lost {} ({:.0}%)   avg win {}   avg loss {}",
        a.trips,
        a.trip_wins,
        a.trip_losses,
        a.trip_win_rate_pct.unwrap_or(0.0),
        opt(a.avg_win),
        opt(a.avg_loss)
    );
    let _ = writeln!(
        s,
        "               largest win {}   largest loss {}   profit factor {}   avg hold {}",
        opt(a.largest_win),
        opt(a.largest_loss),
        a.profit_factor
            .map_or_else(|| "—".to_string(), |p| format!("{p:.2}")),
        a.avg_hold_ms.map_or_else(
            || "—".to_string(),
            |ms| crate::fmt::offset(ms.round() as u64)
        )
    );
}

/// The Sharpe and Sortino line of the text report.
fn ratios_text(sharpe: Option<f64>, sortino: Option<f64>) -> String {
    match (sharpe, sortino) {
        (None, _) => "  sharpe    n/a (needs 2+ hours)".to_string(),
        (Some(sharpe), sortino) => format!(
            "  sharpe    {sharpe:.2}   sortino {}   (hourly returns, annualized)",
            sortino.map_or_else(|| "—".to_string(), |s| format!("{s:.2}"))
        ),
    }
}

/// Round trips of one account.
#[derive(Clone, Debug, Default, PartialEq)]
struct Trips {
    /// Net PnL (realized minus fees) and holding time in ms of each closed trip, in close order.
    closed: Vec<(Decimal, u64)>,
    /// Trips still open at the end.
    open: usize,
}

/// The round-trip figures of an [`AccountReport`], rounded like it.
#[derive(Clone, Debug, PartialEq)]
struct TripStats {
    trips: usize,
    open_trips: usize,
    trip_wins: usize,
    trip_losses: usize,
    trip_win_rate_pct: Option<f64>,
    avg_win: Option<f64>,
    avg_loss: Option<f64>,
    largest_win: Option<f64>,
    largest_loss: Option<f64>,
    profit_factor: Option<f64>,
    avg_hold_ms: Option<f64>,
}

impl Trips {
    fn stats(&self) -> TripStats {
        let nets = self.closed.iter().map(|t| t.0.to_f64().unwrap_or(0.0));
        let wins: Vec<f64> = nets.clone().filter(|v| *v > 0.0).collect();
        let losses: Vec<f64> = nets.filter(|v| *v < 0.0).collect();
        let n = self.closed.len();
        let mean = |v: &[f64]| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
        let r6 = |v: f64| round(v, 6);
        TripStats {
            trips: n,
            open_trips: self.open,
            trip_wins: wins.len(),
            trip_losses: losses.len(),
            trip_win_rate_pct: (n > 0).then(|| round(wins.len() as f64 / n as f64 * 100.0, 4)),
            avg_win: mean(&wins).map(r6),
            avg_loss: mean(&losses).map(r6),
            largest_win: wins.iter().copied().reduce(f64::max).map(r6),
            largest_loss: losses.iter().copied().reduce(f64::min).map(r6),
            // Folded from +0.0: an empty f64 sum is -0.0, which would print as `-0.00`.
            profit_factor: (!losses.is_empty()).then(|| {
                let gross_win = wins.iter().fold(0.0, |s, v| s + v);
                let gross_loss = losses.iter().fold(0.0, |s, v| s - v);
                round(gross_win / gross_loss, 4)
            }),
            avg_hold_ms: (n > 0).then(|| {
                let total: u64 = self.closed.iter().map(|t| t.1).sum();
                round(total as f64 / n as f64, 1)
            }),
        }
    }
}

/// A trip in progress in one coin.
#[derive(Clone, Debug)]
struct OpenTrip {
    start_ms: u64,
    net: Decimal,
    /// Position after the trip's last fill, to notice one that changed without a fill (a reset).
    pos: Decimal,
}

/// Groups perp fill rows, in time order, into round trips per coin. Spot rows (`Buy`, `Sell`)
/// are skipped: a spot balance has no flat-to-flat cycle. Each row's `start_position` is trusted
/// over the running sum, so a position carried in from the starting state never counts as a
/// trip, and a trip whose position changed without a fill (a reset) is dropped.
fn round_trips<'a>(rows: impl IntoIterator<Item = &'a FillRow>) -> Trips {
    let mut out = Trips::default();
    let mut open: BTreeMap<&str, OpenTrip> = BTreeMap::new();
    for r in rows {
        if r.dir == "Buy" || r.dir == "Sell" || r.sz.is_zero() {
            continue;
        }
        let coin = r.coin.as_str();
        let before = r.start_position;
        let after = before + if r.buy { r.sz } else { -r.sz };
        let mut trip = open.remove(coin).filter(|t| t.pos == before);
        let flips = !before.is_zero()
            && !after.is_zero()
            && before.is_sign_positive() != after.is_sign_positive();
        let mut opening_fee = r.fee;
        if !before.is_zero() {
            // The part of the fill that reduces the position; with a flip, the rest opens
            // the next trip and pays the rest of the fee.
            let closing_fee = if flips {
                r.fee * before.abs() / r.sz
            } else {
                r.fee
            };
            opening_fee = r.fee - closing_fee;
            if let Some(mut t) = trip.take() {
                t.net += r.closed_pnl - closing_fee;
                t.pos = after;
                if after.is_zero() || flips {
                    out.closed
                        .push((t.net, r.time_ms.saturating_sub(t.start_ms)));
                } else {
                    trip = Some(t);
                }
            }
        }
        if before.is_zero() || flips {
            trip = Some(OpenTrip {
                start_ms: r.time_ms,
                net: -opening_fee,
                pos: after,
            });
        }
        if let Some(t) = trip {
            open.insert(coin, t);
        }
    }
    out.open = open.len();
    out
}

/// One hour, the period of the returns behind the Sharpe and Sortino ratios.
const HOUR_MS: u64 = 3_600_000;

/// Annualized Sharpe and Sortino ratios (risk-free rate 0) of `points`: account value and net
/// deposits at consecutive hour boundaries. See [`AccountReport::sharpe`]; an hour that starts
/// at a value of zero or less has no return and is skipped.
fn ratios(points: &[(f64, f64)]) -> (Option<f64>, Option<f64>) {
    let returns: Vec<f64> = points
        .windows(2)
        .filter(|w| w[0].0 > 0.0)
        .map(|w| (w[1].0 - w[0].0 - (w[1].1 - w[0].1)) / w[0].0)
        .collect();
    if returns.len() < 2 {
        return (None, None);
    }
    let n = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let sd = (returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    let down = (returns.iter().map(|r| r.min(0.0).powi(2)).sum::<f64>() / n).sqrt();
    let scale = (24.0_f64 * 365.0).sqrt();
    // Below this the returns are flat up to float noise, and so would the ratio be.
    const FLAT: f64 = 1e-12;
    (
        (sd > FLAT).then(|| mean / sd * scale),
        (down > FLAT).then(|| mean / down * scale),
    )
}

/// `at(t)` (account value and net deposits) at `from` and every whole hour after it up to
/// `end`; a partial last hour is left out. A boundary `at` knows nothing about yet is skipped.
fn hourly(from: u64, end: u64, at: impl Fn(u64) -> Option<(f64, f64)>) -> Vec<(f64, f64)> {
    let hours = end.saturating_sub(from) / HOUR_MS;
    (0..=hours).filter_map(|h| at(from + h * HOUR_MS)).collect()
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
    let f = |d: Decimal| d.to_f64().unwrap_or(0.0);
    let (mut fills, mut volume, mut fees, mut closed) = (0, 0.0, 0.0, 0.0);
    let stats = model.fill_stats.get(a);
    let mut by = [0.0_f64; 5];
    let mut coins = BTreeSet::new();
    for r in model.fills_of(a) {
        fills += r.pieces;
        let ntl = f(r.px * r.sz);
        volume += ntl;
        fees += f(r.fee);
        closed += f(r.closed_pnl);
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
    // Only the final stretch can have open trips. Keep every completed trip
    // in the session, even if a later reset removed the account's positions.
    let mut trips = Trips::default();
    let mut start = 0;
    for stop in stats
        .into_iter()
        .flat_map(|s| s.resets.iter().copied())
        .chain([model.fills.len()])
    {
        let part = round_trips(model.fills[start..stop].iter().filter(|r| r.account == a));
        trips.closed.extend(part.closed);
        trips.open = part.open;
        start = stop;
    }
    let t = trips.stats();
    let points = hourly(since.max(model.start_ms), end, |t| {
        Some((model.equity_at(a, t)?, model.net_deposits(a, t)))
    });
    let (sharpe, sortino) = ratios(&points);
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
        win_rate_pct: stats
            .filter(|s| s.closes > 0)
            .map(|s| round(s.wins as f64 / s.closes as f64 * 100.0, 4)),
        net_closed_pnl: round(closed - fees, 6),
        trips: t.trips,
        open_trips: t.open_trips,
        trip_wins: t.trip_wins,
        trip_losses: t.trip_losses,
        trip_win_rate_pct: t.trip_win_rate_pct,
        avg_win: t.avg_win,
        avg_loss: t.avg_loss,
        largest_win: t.largest_win,
        largest_loss: t.largest_loss,
        profit_factor: t.profit_factor,
        avg_hold_ms: t.avg_hold_ms,
        sharpe: sharpe.map(|v| round(v, 4)),
        sortino: sortino.map(|v| round(v, 4)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    /// A fill row: `start` is the position before it, `pnl` its realized PnL.
    fn row(t: u64, coin: &str, buy: bool, sz: &str, start: &str, pnl: &str, fee: &str) -> FillRow {
        let (before, size) = (d(start), d(sz));
        let after = before + if buy { size } else { -size };
        let dir = match (before.is_zero(), after.is_zero()) {
            (true, _) if buy => "Open Long",
            (true, _) => "Open Short",
            (_, _) if !after.is_zero() && before.is_sign_positive() != after.is_sign_positive() => {
                if buy {
                    "Short > Long"
                } else {
                    "Long > Short"
                }
            }
            _ if buy => "Close Short",
            _ => "Close Long",
        };
        FillRow {
            time_ms: t,
            account: "0xa".into(),
            coin: coin.into(),
            buy,
            px: d("100"),
            sz: size,
            start_position: before,
            closed_pnl: d(pnl),
            fee: d(fee),
            oid: t,
            dir: dir.into(),
            liquidity: Liquidity::Taker,
            pieces: 1,
        }
    }

    #[test]
    fn round_trips_split_at_flips_and_carry_fees() {
        let mut spot = row(12_000, "@1", true, "5", "0", "0", "0.3");
        spot.dir = "Buy".into();
        let rows = [
            // Trip 1: open 2 long, close 1 (+10), then sell 3 from +1: the flip closes trip 1
            // with 1 of its 3 and opens trip 2 short 2.
            row(1_000, "BTC", true, "2", "0", "0", "1.0"),
            row(2_000, "BTC", false, "1", "2", "10", "0.5"),
            row(4_000, "BTC", false, "3", "1", "4", "1.5"),
            // Trip 2 closes at a loss.
            row(10_000, "BTC", true, "2", "-2", "-6", "1.0"),
            // Still open at the end.
            row(11_000, "ETH", true, "1", "0", "0", "0.2"),
            spot,
        ];
        let trips = round_trips(&rows);
        // Trip 1: -1.0 open fee, +10 - 0.5 partial close, +4 - 1.5 * 1/3 at the flip = 12.0
        // over 1 s to 4 s. Trip 2: -(1.5 - 0.5) flip fee, -6 - 1.0 close = -8.0 over 4 s to 10 s.
        assert_eq!(
            trips,
            Trips {
                closed: vec![(d("12"), 3_000), (d("-8"), 6_000)],
                open: 1,
            }
        );
        let s = trips.stats();
        assert_eq!(s.trips, 2);
        assert_eq!(s.open_trips, 1);
        assert_eq!((s.trip_wins, s.trip_losses), (1, 1));
        assert_eq!(s.trip_win_rate_pct, Some(50.0));
        assert_eq!((s.avg_win, s.avg_loss), (Some(12.0), Some(-8.0)));
        assert_eq!((s.largest_win, s.largest_loss), (Some(12.0), Some(-8.0)));
        assert_eq!(s.profit_factor, Some(1.5));
        assert_eq!(s.avg_hold_ms, Some(4_500.0));
    }

    #[test]
    fn positions_from_before_the_session_or_a_reset_are_not_trips() {
        let rows = [
            // Long 5 carried in from the starting state, closed in the session: not a trip.
            row(1_000, "SOL", false, "5", "5", "3", "0.1"),
            // Opened, then the account was reset: the next fill starts flat again.
            row(2_000, "XRP", true, "1", "0", "0", "0.1"),
            row(5_000, "XRP", true, "1", "0", "0", "0.1"),
            row(7_000, "XRP", false, "1", "1", "2", "0.1"),
        ];
        assert_eq!(
            round_trips(&rows),
            Trips {
                closed: vec![(d("1.8"), 2_000)],
                open: 0,
            }
        );
    }

    #[test]
    fn trip_stats_average_wins_and_losses_apart() {
        let trips = Trips {
            closed: vec![
                (d("5"), 1_000),
                (d("3"), 2_000),
                (d("-2"), 3_000),
                (d("0"), 500),
            ],
            open: 0,
        };
        let s = trips.stats();
        assert_eq!((s.trips, s.trip_wins, s.trip_losses), (4, 2, 1));
        assert_eq!(s.trip_win_rate_pct, Some(50.0), "a flat trip is no win");
        assert_eq!((s.avg_win, s.avg_loss), (Some(4.0), Some(-2.0)));
        assert_eq!((s.largest_win, s.largest_loss), (Some(5.0), Some(-2.0)));
        assert_eq!(s.profit_factor, Some(4.0), "(5 + 3) / 2");
        assert_eq!(s.avg_hold_ms, Some(1_625.0));

        let s = Trips {
            closed: vec![(d("1"), 10)],
            open: 2,
        }
        .stats();
        assert_eq!(
            (s.profit_factor, s.avg_loss, s.largest_loss),
            (None, None, None)
        );
        let s = Trips {
            closed: vec![(d("-1"), 10)],
            open: 0,
        }
        .stats();
        let pf = s.profit_factor.expect("a loss");
        assert!(pf == 0.0 && pf.is_sign_positive(), "{pf}");
        let s = Trips::default().stats();
        assert_eq!((s.trip_win_rate_pct, s.avg_hold_ms), (None, None));
    }

    #[test]
    fn sharpe_and_sortino_annualize_hourly_returns() {
        const H: u64 = HOUR_MS;
        // Equity samples (time, value, net deposits), read like the model does: the last
        // sample at or before a time.
        let curve = |samples: &'static [(u64, f64, f64)]| {
            move |t: u64| {
                samples
                    .iter()
                    .take_while(|s| s.0 <= t)
                    .last()
                    .map(|s| (s.1, s.2))
            }
        };
        // Moves inside an hour and in the partial last hour (3 h to 3.7 h) are not read.
        let samples: &'static [(u64, f64, f64)] = &[
            (0, 100.0, 0.0),
            (H / 2, 130.0, 0.0),
            (H, 110.0, 0.0),
            (3 * H / 2, 50.0, 0.0),
            (2 * H, 99.0, 0.0),
            (3 * H, 108.9, 0.0),
            (7 * H / 2, 500.0, 0.0),
        ];
        let points = hourly(0, 37 * H / 10, curve(samples));
        assert_eq!(points.len(), 4, "0 h, 1 h, 2 h, 3 h");
        // Returns +10%, -10%, +10%: mean 1/30, sample sd 0.2/sqrt(3), downside deviation
        // 0.1/sqrt(3). Sharpe = sqrt(3)/6 * sqrt(8760) = sqrt(730); Sortino = sqrt(3)/3 *
        // sqrt(8760) = sqrt(2920).
        let (sharpe, sortino) = ratios(&points);
        let close = |got: Option<f64>, want: f64| {
            let got = got.expect("a ratio");
            assert!((got - want).abs() < 1e-9, "{got} vs {want}");
        };
        close(sharpe, 730f64.sqrt());
        close(sortino, 2920f64.sqrt());

        // A deposit is no return: these hours are flat, so there is no ratio.
        let funded: &'static [(u64, f64, f64)] =
            &[(0, 100.0, 0.0), (H, 150.0, 50.0), (2 * H, 150.0, 50.0)];
        assert_eq!(ratios(&hourly(0, 2 * H, curve(funded))), (None, None));
        // Under two complete hours there is one return, not enough for a deviation.
        assert_eq!(ratios(&hourly(0, 2 * H - 1, curve(samples))), (None, None));
        // Only gains: a Sharpe ratio but no downside to divide by.
        let up = [(100.0, 0.0), (110.0, 0.0), (132.0, 0.0)];
        assert!(matches!(ratios(&up), (Some(_), None)));

        assert_eq!(
            ratios_text(Some(27.0185), None),
            "  sharpe    27.02   sortino —   (hourly returns, annualized)"
        );
        assert_eq!(ratios_text(None, None), "  sharpe    n/a (needs 2+ hours)");
    }
}
