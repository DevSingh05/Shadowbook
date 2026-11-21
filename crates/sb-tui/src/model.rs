//! What the scope knows about a whole session, computed once when it opens: the equity curve of
//! every account, every fill and liquidation, and how busy each moment was. The state at the
//! cursor itself comes from [`Session::state_at`].

use std::collections::BTreeMap;
use std::path::Path;

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sb_engine::{Effect, Fill, QueueSource};
use sb_recorder::{Annotation, Error, Input, Session};

/// How a fill got its liquidity. Only `Taker` and `Liquidation` fills are certain: a resting
/// order's place in the queue is estimated from the mirrored book (`Queue`), or inferred from
/// hidden turnover at the level (`Churn`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liquidity {
    /// The order crossed the book.
    Taker,
    /// A resting order reached the front of the estimated queue.
    Queue,
    /// A resting order filled thanks to inferred hidden turnover (issue #39).
    Churn,
    /// A liquidation fill of the liquidated account.
    Liquidation,
}

impl Liquidity {
    /// Of one fill row.
    pub fn of(fill: &Fill) -> Self {
        if fill.liquidation.is_some() {
            Liquidity::Liquidation
        } else if fill.crossed {
            Liquidity::Taker
        } else if fill
            .queue
            .as_ref()
            .is_some_and(|q| q.source == QueueSource::Churn)
        {
            Liquidity::Churn
        } else {
            Liquidity::Queue
        }
    }

    /// Short label; estimated sources end in `~`.
    pub fn label(self) -> &'static str {
        match self {
            Liquidity::Taker => "TAKER",
            Liquidity::Queue => "QUEUE~",
            Liquidity::Churn => "CHURN~",
            Liquidity::Liquidation => "LIQ",
        }
    }

    /// True when the fill was modelled rather than certain.
    pub fn estimated(self) -> bool {
        matches!(self, Liquidity::Queue | Liquidity::Churn)
    }
}

/// The fills of one order at one moment, merged into a row (a resting order that is eaten by a
/// block of trades fills in many small pieces).
#[derive(Clone, Debug, PartialEq)]
pub struct FillRow {
    /// Exchange time.
    pub time_ms: u64,
    /// Account filled.
    pub account: String,
    /// Coin.
    pub coin: String,
    /// True for a buy.
    pub buy: bool,
    /// Size-weighted price.
    pub px: Decimal,
    /// Total size.
    pub sz: Decimal,
    /// Realised PnL of the closed part, gross of fees.
    pub closed_pnl: Decimal,
    /// Fees paid.
    pub fee: Decimal,
    /// Order id.
    pub oid: u64,
    /// `Open Long`, `Close Short`, ...
    pub dir: String,
    /// Where the liquidity came from.
    pub liquidity: Liquidity,
    /// Fill rows merged into this one.
    pub pieces: usize,
}

/// A liquidation, for the timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiquidationMark {
    /// Exchange time.
    pub time_ms: u64,
    /// The liquidated account.
    pub account: String,
}

/// A session opened for the scope.
#[derive(Debug)]
pub struct Model {
    /// The recording.
    pub session: Session,
    /// Exchange time of the first recorded step (the starting state has no time of its own).
    pub start_ms: u64,
    /// Exchange time of the last recorded step.
    pub end_ms: u64,
    /// Accounts, busiest first.
    pub accounts: Vec<String>,
    /// Coins with market data, busiest first.
    pub coins: Vec<String>,
    /// Account value over time, per account, in time order.
    pub equity: BTreeMap<String, Vec<(u64, f64)>>,
    /// Fill rows, in time order.
    pub fills: Vec<FillRow>,
    /// Liquidations, in time order.
    pub liquidations: Vec<LiquidationMark>,
    /// The time of every step, in order.
    pub step_times: Vec<u64>,
}

/// Equity samples per session, at most (plus one at every fill).
const SAMPLES: u64 = 2000;

impl Model {
    /// Opens the session directory `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        Self::build(Session::open(dir)?)
    }

    /// Replays `session` once to collect what the timeline shows.
    pub fn build(session: Session) -> Result<Self, Error> {
        let mut engine = session.engine_after_step(0)?;
        let mut start_ms = None;
        let mut next_sample = 0u64;
        let mut interval = 1u64;
        let mut equity: BTreeMap<String, Vec<(u64, f64)>> = BTreeMap::new();
        let mut fills: Vec<FillRow> = Vec::new();
        let mut liquidations = Vec::new();
        let mut step_times = Vec::with_capacity(session.steps() as usize);
        let mut coin_events: BTreeMap<String, u64> = BTreeMap::new();

        for step in session.steps_iter() {
            let step = step?;
            step.input.apply(&mut engine);
            if start_ms.is_none() && step.time_ms > 0 {
                start_ms = Some(step.time_ms);
                let span = session.last_time_ms().saturating_sub(step.time_ms);
                interval = (span / SAMPLES).max(1);
            }
            if let Input::Event(ev) = &step.input
                && let Some(coin) = ev.coin()
            {
                *coin_events.entry(coin.to_string()).or_default() += 1;
            }
            let mut notable = matches!(
                step.input,
                Input::Execute(_) | Input::ResetAccount { .. } | Input::MoveAccount { .. }
            );
            for effect in &step.effects {
                match effect {
                    Effect::Fill { account, fill } => {
                        notable = true;
                        push_fill(&mut fills, account, fill);
                    }
                    Effect::Liquidation { account, .. } => {
                        notable = true;
                        liquidations.push(LiquidationMark {
                            time_ms: step.time_ms,
                            account: account.clone(),
                        });
                    }
                    Effect::Funding { .. } => notable = true,
                    _ => {}
                }
            }
            step_times.push(step.time_ms);
            if step.time_ms >= next_sample || notable {
                sample(&engine, step.time_ms, &mut equity);
                next_sample = step.time_ms.saturating_add(interval);
            }
        }
        let end_ms = step_times.last().copied().unwrap_or(session.last_time_ms());
        sample(&engine, end_ms, &mut equity);
        let start_ms = start_ms.unwrap_or(end_ms);

        let mut fill_count: BTreeMap<&str, usize> = BTreeMap::new();
        for f in &fills {
            *fill_count.entry(f.account.as_str()).or_default() += 1;
        }
        let mut accounts: Vec<String> = equity.keys().cloned().collect();
        accounts.sort_by_key(|a| std::cmp::Reverse(fill_count.get(a.as_str()).copied()));
        let mut coins: Vec<(String, u64)> = coin_events.into_iter().collect();
        coins.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let coins = coins.into_iter().map(|(c, _)| c).collect();

        Ok(Model {
            session,
            start_ms,
            end_ms,
            accounts,
            coins,
            equity,
            fills,
            liquidations,
            step_times,
        })
    }

    /// Length of the session in milliseconds (at least 1).
    pub fn span_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms).max(1)
    }

    /// The equity samples of `account`.
    pub fn equity_of(&self, account: &str) -> &[(u64, f64)] {
        self.equity.get(account).map_or(&[], Vec::as_slice)
    }

    /// The equity of `account` at `time_ms` (the last sample at or before it).
    pub fn equity_at(&self, account: &str, time_ms: u64) -> Option<f64> {
        let s = self.equity_of(account);
        let i = s.partition_point(|(t, _)| *t <= time_ms);
        s.get(i.checked_sub(1)?).map(|(_, v)| *v)
    }

    /// The first recorded equity of `account`: what PnL is measured from.
    pub fn starting_equity(&self, account: &str) -> Option<f64> {
        self.equity_of(account).first().map(|(_, v)| *v)
    }

    /// The highest equity of `account` up to `time_ms`.
    pub fn peak_equity(&self, account: &str, time_ms: u64) -> Option<f64> {
        self.equity_of(account)
            .iter()
            .take_while(|(t, _)| *t <= time_ms)
            .map(|(_, v)| *v)
            .reduce(f64::max)
    }

    /// Fill rows of `account`.
    pub fn fills_of<'a>(&'a self, account: &'a str) -> impl Iterator<Item = &'a FillRow> + 'a {
        self.fills.iter().filter(move |f| f.account == account)
    }

    /// Annotations of `account` (as named, or the account an agent resolved to).
    pub fn annotations_of<'a>(
        &'a self,
        account: &'a str,
    ) -> impl Iterator<Item = &'a Annotation> + 'a {
        self.session
            .annotations()
            .iter()
            .filter(move |a| a.user == account || a.account.as_deref() == Some(account))
    }

    /// Steps per bucket when the session is cut into `buckets` equal slices of time.
    ///
    /// Exchange time never goes back, so `step_times` is sorted and each bucket is counted with
    /// two binary searches: the timeline asks for this on every frame, and walking every step
    /// made playback of a long session crawl.
    pub fn density(&self, buckets: usize) -> Vec<u32> {
        let mut out = vec![0u32; buckets];
        if buckets == 0 {
            return out;
        }
        let times = &self.step_times;
        let lo = times.partition_point(|t| *t < self.start_ms);
        let hi = times.partition_point(|t| *t <= self.end_ms);
        let times = &times[lo..hi];
        let mut from = 0usize;
        for (b, n) in out.iter_mut().enumerate() {
            // Bucket `b` holds the times whose bucket index is `b`; the last one also holds
            // `end_ms` itself.
            let to = if b + 1 == buckets {
                times.len()
            } else {
                let next = b + 1;
                times.partition_point(|t| self.bucket(*t, buckets).is_some_and(|x| x < next))
            };
            *n = u32::try_from(to.saturating_sub(from)).unwrap_or(u32::MAX);
            from = from.max(to);
        }
        out
    }

    /// The bucket `time_ms` falls into, of `buckets` equal slices; `None` outside the session.
    pub fn bucket(&self, time_ms: u64, buckets: usize) -> Option<usize> {
        if buckets == 0 || time_ms < self.start_ms || time_ms > self.end_ms {
            return None;
        }
        let off = u128::from(time_ms - self.start_ms);
        let b = off * buckets as u128 / u128::from(self.span_ms());
        Some((b as usize).min(buckets - 1))
    }

    /// The start time of bucket `i` of `buckets`.
    pub fn bucket_time(&self, i: usize, buckets: usize) -> u64 {
        let off = u128::from(self.span_ms()) * i as u128 / buckets.max(1) as u128;
        self.start_ms + off as u64
    }
}

fn sample(engine: &sb_engine::Engine, time_ms: u64, out: &mut BTreeMap<String, Vec<(u64, f64)>>) {
    if time_ms == 0 {
        return;
    }
    for address in engine.account_addresses() {
        let value = engine
            .clearinghouse_state(address)
            .margin_summary
            .account_value
            .to_f64()
            .unwrap_or(0.0);
        let series = out.entry(address.to_string()).or_default();
        match series.last_mut() {
            Some(last) if last.0 == time_ms => last.1 = value,
            _ => series.push((time_ms, value)),
        }
    }
}

fn push_fill(rows: &mut Vec<FillRow>, account: &str, fill: &Fill) {
    let liquidity = Liquidity::of(fill);
    if let Some(last) = rows.last_mut()
        && last.oid == fill.oid
        && last.time_ms == fill.time
        && last.account == account
        && last.liquidity == liquidity
    {
        let sz = last.sz + fill.sz;
        if !sz.is_zero() {
            last.px = (last.px * last.sz + fill.px * fill.sz) / sz;
        }
        last.sz = sz;
        last.closed_pnl += fill.closed_pnl;
        last.fee += fill.fee;
        last.pieces += 1;
        return;
    }
    rows.push(FillRow {
        time_ms: fill.time,
        account: account.to_string(),
        coin: fill.coin.clone(),
        buy: fill.side.is_buy(),
        px: fill.px,
        sz: fill.sz,
        closed_pnl: fill.closed_pnl,
        fee: fill.fee,
        oid: fill.oid,
        dir: fill.dir.clone(),
        liquidity,
        pieces: 1,
    });
}
