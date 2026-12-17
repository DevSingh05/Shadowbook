//! `portfolio` history and leaderboard figures: each paper account's value, trading PnL and
//! volume, sampled on exchange time.
//!
//! Mainnet answers every window with a value series and a PnL series that starts at `"0.0"`, and
//! has 38 to 82 irregular points per window (an active address, 2026-12-16). Shadowbook samples
//! every account every [`STEP_MS`] of exchange time, keeps older samples thinner ([`thin`]),
//! and appends the current value when it answers. Each sample holds two series, as mainnet's
//! `portfolio` does:
//!
//! - **total** (`day`, `week`, `month`, `allTime`): perps, spot and vault shares
//!   ([`Engine::total_value`]), PnL from the session ledger's `total`;
//! - **perp** (`perpDay` and the rest): every perp dex ([`Engine::perp_value`]), PnL from the
//!   ledger's `perp`.
//!
//! PnL is `value - start - net flows` ([`SessionCapital`]), so deposits and transfers are not
//! profit. Volume is the ledger's: each fill, taker or maker, at `px × sz` rounded down to the
//! cent. The history and the ledger are saved in the server's snapshot (`--data-dir`), so after
//! a restart they continue where they stopped; without a data directory they start again.
//!
//! The formulas, checked against mainnet (`docs/spec/info.md`, `portfolio`):
//!
//! - a window starts at the last sample at or before `now - span`; its PnL is the PnL now less
//!   the PnL of that sample, its volume the volume now less that sample's. When the history
//!   begins inside the window the base is 0 (the ledger counts from the account's start);
//! - ROI is the window PnL over the most capital the window had at work:
//!   `max over its samples of (value - (pnl - base))`, 0 when that is not positive;
//! - the leaderboard rolls sub-accounts into their master and, per window, reports whichever
//!   of the total and the perp series made more PnL, with that series' ROI and the total volume.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sb_engine::Engine;
use sb_recorder::SessionCapital;
use sb_types::info as winfo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::format;

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// Sampling interval in exchange time.
pub const STEP_MS: u64 = 15 * MINUTE;

/// One series of one sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    /// Account value.
    pub value: Decimal,
    /// Trading PnL since the session started.
    pub pnl: Decimal,
    /// Volume traded since the session started.
    pub vlm: Decimal,
}

/// One sample of one account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// Exchange time, ms.
    pub t: u64,
    /// Perps, spot and vault shares.
    pub total: Point,
    /// Every perp dex.
    pub perp: Point,
}

/// Which series of a sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Series {
    /// Perps, spot and vault shares.
    Total,
    /// Every perp dex.
    Perp,
}

impl Sample {
    /// The account now, at `t`.
    pub fn of(engine: &Engine, capital: &SessionCapital, address: &str, t: u64) -> Self {
        let (vlm, perp_vlm) = capital.volume(address);
        let total = engine.total_value(address);
        let perp = engine.perp_value(address);
        Sample {
            t,
            total: Point {
                value: total,
                pnl: capital.total(address).pnl(total),
                vlm,
            },
            perp: Point {
                value: perp,
                pnl: capital.perp(address).pnl(perp),
                vlm: perp_vlm,
            },
        }
    }

    fn get(&self, series: Series) -> Point {
        match series {
            Series::Total => self.total,
            Series::Perp => self.perp,
        }
    }
}

/// Samples of every account. Kept in the server's snapshot with the session ledger, so the
/// history continues across a restart.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PortfolioHistory {
    next_at: u64,
    accounts: BTreeMap<String, Vec<Sample>>,
}

impl PortfolioHistory {
    /// Samples every account once exchange time reaches the next step.
    pub fn observe(&mut self, engine: &Engine, capital: &SessionCapital) {
        let now = engine.now();
        if now < self.next_at {
            return;
        }
        self.next_at = now - now % STEP_MS + STEP_MS;
        for address in engine.account_addresses() {
            let sample = Sample::of(engine, capital, address, now);
            let samples = self.accounts.entry(address.to_string()).or_default();
            samples.push(sample);
            thin(samples, now);
        }
    }

    /// The samples of one account, oldest first.
    pub fn samples(&self, address: &str) -> &[Sample] {
        self.accounts.get(address).map_or(&[], Vec::as_slice)
    }
}

/// Keeps every sample of the last day, then one per 2 hours for the week, one per 12 hours for
/// the month and one per day before that (the last sample of each bucket, so the newest sample
/// is always kept).
pub fn thin(samples: &mut Vec<Sample>, now: u64) {
    let key = |s: &Sample| {
        let age = now.saturating_sub(s.t);
        let width = match age {
            a if a < DAY => return (0, s.t),
            a if a < 7 * DAY => 2 * HOUR,
            a if a < 30 * DAY => 12 * HOUR,
            _ => DAY,
        };
        (width, s.t / width)
    };
    let keys: Vec<(u64, u64)> = samples.iter().map(key).collect();
    let mut i = 0;
    samples.retain(|_| {
        let keep = i + 1 == keys.len() || keys[i] != keys[i + 1];
        i += 1;
        keep
    });
}

/// The four windows: name and span (`None` for all time).
pub const WINDOWS: [(&str, Option<u64>); 4] = [
    ("day", Some(DAY)),
    ("week", Some(7 * DAY)),
    ("month", Some(30 * DAY)),
    ("allTime", None),
];

/// One window of `all` (samples then now, oldest first): the samples from the last one at or
/// before the window's start, and whether that sample exists. When it does the window is
/// measured from it; when the history begins inside the window (or for all time) it is
/// measured from the account's start, so trades made before the first sample still count.
pub fn window(all: &[Sample], span: Option<u64>) -> (&[Sample], bool) {
    let now = all.last().map_or(0, |s| s.t);
    match span.map(|span| now.saturating_sub(span)) {
        Some(start) => match all.iter().rposition(|s| s.t <= start) {
            Some(first) => (&all[first..], true),
            None => (all, false),
        },
        None => (all, false),
    }
}

/// One window of one series of one account: the samples, and the PnL and volume it is
/// measured from.
struct Span<'a> {
    samples: &'a [Sample],
    base: Point,
}

impl<'a> Span<'a> {
    fn new(all: &'a [Sample], span: Option<u64>, series: Series) -> Self {
        let (samples, anchored) = window(all, span);
        let base = match samples.first() {
            Some(s) if anchored => s.get(series),
            _ => Point::default(),
        };
        Span { samples, base }
    }

    /// PnL and volume of the window.
    fn change(&self, series: Series) -> (Decimal, Decimal) {
        let now = self
            .samples
            .last()
            .map(|s| s.get(series))
            .unwrap_or_default();
        (now.pnl - self.base.pnl, now.vlm - self.base.vlm)
    }

    /// Capital at work at sample `i`: its value less the window's PnL so far.
    fn capital(&self, i: usize, series: Series) -> Decimal {
        let p = self.samples[i].get(series);
        p.value - (p.pnl - self.base.pnl)
    }
}

fn with_now(samples: &[Sample], now: Sample) -> Vec<Sample> {
    let mut all: Vec<Sample> = samples.iter().copied().filter(|s| s.t < now.t).collect();
    all.push(now);
    all
}

/// PnL over capital, to 10 decimals; 0 when no capital was at work.
pub fn roi(pnl: Decimal, capital: Decimal) -> Decimal {
    if capital > Decimal::ZERO {
        (pnl / capital).round_dp(10)
    } else {
        Decimal::ZERO
    }
}

/// PnL, ROI and volume of one series of a window over a group of accounts, each given as all
/// its samples, now last.
pub fn figures(
    alls: &[Vec<Sample>],
    span: Option<u64>,
    series: Series,
) -> (Decimal, Decimal, Decimal) {
    let spans: Vec<Span> = alls.iter().map(|a| Span::new(a, span, series)).collect();
    let (mut pnl, mut vlm) = (Decimal::ZERO, Decimal::ZERO);
    for s in &spans {
        let (p, v) = s.change(series);
        pnl += p;
        vlm += v;
    }
    let mut times: Vec<u64> = spans
        .iter()
        .flat_map(|s| s.samples.iter().map(|x| x.t))
        .collect();
    times.sort_unstable();
    times.dedup();
    // At each time, every account counts at its latest sample so far (nothing before its
    // first): the group's capital is the sum.
    let mut next = vec![0usize; spans.len()];
    let mut capital: Option<Decimal> = None;
    for &t in &times {
        let mut sum = Decimal::ZERO;
        for (s, i) in spans.iter().zip(next.iter_mut()) {
            while *i < s.samples.len() && s.samples[*i].t <= t {
                *i += 1;
            }
            if *i > 0 {
                sum += s.capital(*i - 1, series);
            }
        }
        capital = Some(capital.map_or(sum, |c: Decimal| c.max(sum)));
    }
    (pnl, roi(pnl, capital.unwrap_or_default()), vlm)
}

/// Window name, PnL, ROI and volume.
pub type Performance = (&'static str, Decimal, Decimal, Decimal);

/// A leaderboard row's `windowPerformances` for a group of accounts (a master and its
/// sub-accounts), each given as its samples and its sample now. Per window, the PnL and ROI of
/// whichever series, total or perp, made more PnL (perp on a tie), and the total volume.
pub fn performances(group: &[(&[Sample], Sample)]) -> Vec<Performance> {
    let alls: Vec<Vec<Sample>> = group.iter().map(|(s, now)| with_now(s, *now)).collect();
    WINDOWS
        .iter()
        .map(|(name, span)| {
            let (tp, troi, tvlm) = figures(&alls, *span, Series::Total);
            let (pp, proi, _) = figures(&alls, *span, Series::Perp);
            let (pnl, roi) = if tp > pp { (tp, troi) } else { (pp, proi) };
            (*name, pnl, roi, tvlm)
        })
        .collect()
}

/// Ranks leaderboard rows: highest `key` first, ties by address, ascending. A stable, total
/// order: the same rows always come out the same way.
pub fn rank<R>(rows: &mut [R], key: impl Fn(&R) -> Decimal, address: impl Fn(&R) -> &str) {
    rows.sort_by(|a, b| key(b).cmp(&key(a)).then_with(|| address(a).cmp(address(b))));
}

/// The `portfolio` answer for an account: its samples and `now`, per window, the total series
/// for `day` to `allTime` and the perp series for `perpDay` to `perpAllTime`.
pub fn windows(samples: &[Sample], now: Sample) -> Value {
    let all = with_now(samples, now);
    Value::Array(
        winfo::PORTFOLIO_PERIODS
            .iter()
            .map(|period| {
                let (series, name) = match period.strip_prefix("perp") {
                    Some(rest) => (Series::Perp, rest.to_ascii_lowercase()),
                    None => (Series::Total, period.to_ascii_lowercase()),
                };
                let span = WINDOWS
                    .iter()
                    .find(|(w, _)| w.to_ascii_lowercase() == name)
                    .and_then(|(_, s)| *s);
                let w = Span::new(&all, span, series);
                let values: Vec<Value> = w
                    .samples
                    .iter()
                    .map(|s| json!([s.t, format::usd(s.get(series).value).to_string()]))
                    .collect();
                let pnls: Vec<Value> = w
                    .samples
                    .iter()
                    .map(|s| json!([s.t, format::usd(s.get(series).pnl - w.base.pnl).to_string()]))
                    .collect();
                let (_, vlm) = w.change(series);
                json!([period, {
                    "accountValueHistory": values,
                    "pnlHistory": pnls,
                    "vlm": format::usd(vlm).to_string(),
                }])
            })
            .collect(),
    )
}
