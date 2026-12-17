//! `portfolio` history: each paper account's value and trading PnL, sampled on exchange time.
//!
//! Mainnet answers every window with a value series and a PnL series that starts at `"0.0"`, and
//! has 38 to 82 irregular points per window (an active address, 2026-12-16). Shadowbook samples
//! every account every [`STEP_MS`] of exchange time, keeps older samples thinner
//! ([`thin`]), and appends the current value when it answers. Each sample holds two values, as
//! mainnet's two sets of windows do (compared live, 2026-12-17: `allTime` is above `perpAllTime`
//! by the spot balances): the whole account ([`Engine::total_equity`]: every perp dex and spot)
//! for `day`, `week`, `month` and `allTime` and the leaderboard, and the first perp dex's account
//! value for the `perp*` windows. Each PnL is its session capital ledger's (`value - start -
//! net deposits`), so deposits, vault or sub-account moves and, for the whole account, moves
//! between its own balances are not profit. History is kept for the session: after a restart it
//! starts again from the restored accounts.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sb_engine::Engine;
use sb_recorder::SessionCapital;
use sb_types::info as winfo;
use serde_json::{Value, json};

use crate::format;

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// Sampling interval in exchange time.
pub const STEP_MS: u64 = 15 * MINUTE;

/// One sample of one account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    /// Exchange time, ms.
    pub t: u64,
    /// First perp dex account value.
    pub value: Decimal,
    /// Trading PnL of the first perp dex since the session started.
    pub pnl: Decimal,
    /// The whole account's value: every perp dex and spot.
    pub total: Decimal,
    /// Trading PnL of the whole account since the session started.
    pub total_pnl: Decimal,
}

impl Sample {
    /// `address` now, stamped `t`.
    pub fn of(engine: &Engine, capital: &SessionCapital, address: &str, t: u64) -> Self {
        let value = engine
            .clearinghouse_state(address)
            .margin_summary
            .account_value;
        let total = engine.total_equity(address).unwrap_or(value);
        Self {
            t,
            value,
            pnl: capital.get(address).pnl(value),
            total,
            total_pnl: capital.total(address).pnl(total),
        }
    }
}

/// Samples of every account.
#[derive(Debug, Default)]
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
/// the month and one per day before that (the last sample of each bucket).
fn thin(samples: &mut Vec<Sample>, now: u64) {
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
const WINDOWS: [(&str, Option<u64>); 4] = [
    ("day", Some(DAY)),
    ("week", Some(7 * DAY)),
    ("month", Some(30 * DAY)),
    ("allTime", None),
];

/// One window of `all` (samples then `now`, oldest first): from the last sample at or before
/// the window's start, with the volume traded since that UTC day (`cum_vlm` for all time), and
/// the sample whose PnL the window is measured from. That is the sample it starts at, or none
/// (PnL 0) when the account's history begins inside the window (or for all time): the session
/// ledger counts PnL from the account's start, so trades made before the first sample still
/// count.
fn window<'a>(
    all: &'a [Sample],
    span: Option<u64>,
    day_vlm: &BTreeMap<u64, Decimal>,
    cum_vlm: Decimal,
) -> (&'a [Sample], Decimal, Option<Sample>) {
    let now = all.last().map_or(0, |s| s.t);
    match span {
        Some(span) => {
            let start = now.saturating_sub(span);
            let vlm = day_vlm.range(start / DAY..).map(|(_, v)| *v).sum();
            match all.iter().rposition(|s| s.t <= start) {
                Some(first) => (&all[first..], vlm, Some(all[first])),
                None => (all, vlm, None),
            }
        }
        None => (all, cum_vlm, None),
    }
}

fn with_now(samples: &[Sample], now: Sample) -> Vec<Sample> {
    let mut all: Vec<Sample> = samples.iter().copied().filter(|s| s.t < now.t).collect();
    all.push(now);
    all
}

/// Window name, PnL, ROI and volume.
pub type Performance = (&'static str, Decimal, Decimal, Decimal);

/// A leaderboard row's `windowPerformances`, for the whole account: per window, the PnL, the
/// ROI (PnL over the capital that earned it: value at the window's start plus deposits since,
/// that is the value now less the PnL) and the volume.
pub fn performances(
    samples: &[Sample],
    now: Sample,
    day_vlm: &BTreeMap<u64, Decimal>,
    cum_vlm: Decimal,
) -> Vec<Performance> {
    let all = with_now(samples, now);
    WINDOWS
        .iter()
        .map(|(name, span)| {
            let (_, vlm, base) = window(&all, *span, day_vlm, cum_vlm);
            let pnl = now.total_pnl - base.map_or(Decimal::ZERO, |b| b.total_pnl);
            let capital = now.total - pnl;
            let roi = if capital > Decimal::ZERO {
                (pnl / capital).round_dp(10)
            } else {
                Decimal::ZERO
            };
            (*name, pnl, roi, vlm)
        })
        .collect()
}

/// The `portfolio` answer for an account: its samples and `now`, per window. A window starts at
/// the last sample at or before its start (so it spans the whole window when history allows)
/// and its PnL is measured from there. `day_vlm` gives the traded volume of each UTC day;
/// `cum_vlm` is the all-time volume.
pub fn windows(
    samples: &[Sample],
    now: Sample,
    day_vlm: &BTreeMap<u64, Decimal>,
    cum_vlm: Decimal,
) -> Value {
    let all = with_now(samples, now);
    Value::Array(
        winfo::PORTFOLIO_PERIODS
            .iter()
            .map(|period| {
                // `perpDay` and the rest follow the first perp dex; `day` and the rest the whole
                // account.
                let perp = period.starts_with("perp");
                let name = period.trim_start_matches("perp").to_ascii_lowercase();
                let span = WINDOWS
                    .iter()
                    .find(|(w, _)| w.to_ascii_lowercase() == name)
                    .and_then(|(_, s)| *s);
                let (series, vlm, base) = window(&all, span, day_vlm, cum_vlm);
                let pick = |s: &Sample| {
                    if perp {
                        (s.value, s.pnl)
                    } else {
                        (s.total, s.total_pnl)
                    }
                };
                let base = base.map_or(Decimal::ZERO, |b| pick(&b).1);
                let values: Vec<Value> = series
                    .iter()
                    .map(|s| json!([s.t, format::usd(pick(s).0).to_string()]))
                    .collect();
                let pnls: Vec<Value> = series
                    .iter()
                    .map(|s| json!([s.t, format::usd(pick(s).1 - base).to_string()]))
                    .collect();
                json!([period, {
                    "accountValueHistory": values,
                    "pnlHistory": pnls,
                    "vlm": format::usd(vlm).to_string(),
                }])
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sample whose whole account is its first perp dex.
    fn s(t: u64, value: i64, pnl: i64) -> Sample {
        Sample {
            t,
            value: Decimal::from(value),
            pnl: Decimal::from(pnl),
            total: Decimal::from(value),
            total_pnl: Decimal::from(pnl),
        }
    }

    #[test]
    fn thinning_keeps_the_last_day_whole_and_older_buckets_once() {
        let now = 40 * DAY;
        let mut v: Vec<Sample> = (0..=(now / STEP_MS))
            .map(|i| s(i * STEP_MS, 0, 0))
            .collect();
        thin(&mut v, now);
        let recent = v.iter().filter(|x| now - x.t < DAY).count();
        assert_eq!(recent as u64, DAY / STEP_MS);
        let week = v
            .iter()
            .filter(|x| (DAY..7 * DAY).contains(&(now - x.t)))
            .count();
        assert!((70..=74).contains(&week), "{week}");
        assert!(v.len() < 260, "{}", v.len());
        assert_eq!(v.last().unwrap().t, now);
        assert!(v.windows(2).all(|w| w[0].t < w[1].t));
    }

    #[test]
    fn a_window_starts_at_its_last_sample_before_the_start_and_measures_pnl_from_there() {
        let now = 3 * DAY;
        let samples = [
            s(0, 1000, 0),
            s(DAY + HOUR, 1100, 100),
            s(2 * DAY + HOUR, 1050, 50),
        ];
        let v = windows(&samples, s(now, 1200, 200), &BTreeMap::new(), Decimal::ZERO);
        let day = &v[0][1];
        assert_eq!(v[0][0], "day");
        assert_eq!(
            day["pnlHistory"],
            json!([
                [DAY + HOUR, "0.0"],
                [2 * DAY + HOUR, "-50.0"],
                [now, "100.0"]
            ])
        );
        let all = &v[3][1];
        assert_eq!(v[3][0], "allTime");
        assert_eq!(all["pnlHistory"][3], json!([now, "200.0"]));
        assert_eq!(all["accountValueHistory"][0], json!([0, "1000.0"]));
        assert_eq!(v[4][0], "perpDay");
        assert_eq!(v[4][1], *day);
    }
}
