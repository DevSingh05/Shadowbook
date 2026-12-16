//! OHLCV candles built from trade prints: the live `candle` websocket channel and, in a replay,
//! `candleSnapshot` answered from the trades replayed so far.

use std::collections::HashMap;
use std::sync::Mutex;

use rust_decimal::Decimal;
use sb_core::MarketEvent;
use sb_types::Num;
use sb_types::common::{Candle, CandleInterval};
use sb_types::info::FundingHistoryEntry;
use sb_types::ws::WsTrade;

/// Mainnet answers at most about this many candles, the most recent ones (`info.md` 4.5).
pub const MAX_CANDLES: usize = 5000;
/// Page cap of `fundingHistory` (`info.md` 4.6).
pub const MAX_FUNDING_ROWS: usize = 500;

/// Milliseconds of one candle of `interval`. Weeks and months use fixed-length buckets counted
/// from the epoch, which is an approximation of mainnet's calendar buckets.
pub fn interval_ms(interval: CandleInterval) -> u64 {
    const M: u64 = 60_000;
    match interval {
        CandleInterval::M1 => M,
        CandleInterval::M3 => 3 * M,
        CandleInterval::M5 => 5 * M,
        CandleInterval::M15 => 15 * M,
        CandleInterval::M30 => 30 * M,
        CandleInterval::H1 => 60 * M,
        CandleInterval::H2 => 120 * M,
        CandleInterval::H4 => 240 * M,
        CandleInterval::H8 => 480 * M,
        CandleInterval::H12 => 720 * M,
        CandleInterval::D1 => 1440 * M,
        CandleInterval::D3 => 3 * 1440 * M,
        CandleInterval::W1 => 7 * 1440 * M,
        CandleInterval::Mo1 => 30 * 1440 * M,
    }
}

/// Something that happened inside one bucket: a single print (all four prices equal, one trade)
/// or a finer candle.
#[derive(Clone, Copy, Debug)]
pub struct Piece {
    /// Any time inside the piece, ms.
    pub time: u64,
    /// First price.
    pub open: Num,
    /// Highest price.
    pub high: Num,
    /// Lowest price.
    pub low: Num,
    /// Last price.
    pub close: Num,
    /// Base volume.
    pub volume: Num,
    /// Number of trades.
    pub trades: u64,
}

impl Piece {
    /// One trade print.
    pub fn print(time: u64, px: Num, sz: Num) -> Self {
        Self {
            time,
            open: px,
            high: px,
            low: px,
            close: px,
            volume: sz,
            trades: 1,
        }
    }

    /// A finer candle, folded into a wider one.
    pub fn candle(c: &Candle) -> Self {
        Self {
            time: c.open_time,
            open: c.open,
            high: c.high,
            low: c.low,
            close: c.close,
            volume: c.volume,
            trades: c.trades,
        }
    }
}

/// Folds `piece` into the candle being built: extends it when the piece falls in the same
/// bucket, starts a new candle when it falls in a later one, and ignores it when it is older.
pub fn fold(current: &mut Option<Candle>, coin: &str, interval: CandleInterval, piece: Piece) {
    let width = interval_ms(interval);
    let open_time = piece.time - piece.time % width;
    match current {
        Some(c) if c.open_time == open_time => {
            c.close = piece.close;
            if piece.high.get() > c.high.get() {
                c.high = piece.high;
            }
            if piece.low.get() < c.low.get() {
                c.low = piece.low;
            }
            c.volume = Num(c.volume.get() + piece.volume.get());
            c.trades += piece.trades;
        }
        Some(c) if c.open_time > open_time => {}
        _ => {
            *current = Some(Candle {
                open_time,
                close_time: open_time + width - 1,
                coin: coin.to_string(),
                interval,
                open: piece.open,
                close: piece.close,
                high: piece.high,
                low: piece.low,
                volume: piece.volume,
                trades: piece.trades,
            });
        }
    }
}

/// Folds one trade into the candle being built (the live `candle` channel).
pub fn update_candle(
    current: &mut Option<Candle>,
    coin: &str,
    interval: CandleInterval,
    t: &WsTrade,
) {
    fold(current, coin, interval, Piece::print(t.time, t.px, t.sz));
}

#[derive(Default)]
struct CoinTape {
    /// One-minute candles, oldest first. Every interval is a whole number of minutes counted
    /// from the epoch, so any wider candle is exactly a fold of these.
    minutes: Vec<Candle>,
    /// Funding settlements: time and rate, oldest first.
    fundings: Vec<(u64, Decimal)>,
}

/// What a replay has released to the engine so far, kept so that `candleSnapshot` and
/// `fundingHistory` can be answered on the replay clock. The engine task records every event
/// after applying it, so nothing here is ahead of exchange time.
#[derive(Default)]
pub struct Tape {
    coins: Mutex<HashMap<String, CoinTape>>,
}

impl Tape {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CoinTape>> {
        self.coins.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a trade or a funding settlement; other events are ignored.
    pub fn record(&self, event: &MarketEvent) {
        match event {
            MarketEvent::Trade {
                coin,
                time_ms,
                px,
                sz,
                ..
            } => {
                let mut coins = self.lock();
                let minutes = &mut coins.entry(coin.clone()).or_default().minutes;
                let minute = time_ms - time_ms % interval_ms(CandleInterval::M1);
                let mut current = if minutes.last().is_some_and(|c| c.open_time >= minute) {
                    minutes.pop()
                } else {
                    None
                };
                let piece = Piece::print(*time_ms, Num(*px), Num(*sz));
                fold(&mut current, coin, CandleInterval::M1, piece);
                minutes.extend(current);
            }
            MarketEvent::FundingSettlement {
                coin,
                time_ms,
                rate,
                ..
            } => {
                self.lock()
                    .entry(coin.clone())
                    .or_default()
                    .fundings
                    .push((*time_ms, *rate));
            }
            _ => {}
        }
    }

    /// The candles of `coin` whose bucket overlaps `[start, end]`, oldest first: the bucket
    /// containing `start` is included, as is the one still forming. At most [`MAX_CANDLES`],
    /// the most recent ones.
    pub fn candles(
        &self,
        coin: &str,
        interval: CandleInterval,
        start: u64,
        end: u64,
    ) -> Vec<Candle> {
        let coins = self.lock();
        let Some(tape) = coins.get(coin) else {
            return Vec::new();
        };
        let width = interval_ms(interval);
        let first = start - start % width;
        let from = tape.minutes.partition_point(|m| m.open_time < first);
        let mut out = Vec::new();
        let mut current: Option<Candle> = None;
        for m in &tape.minutes[from..] {
            let bucket = m.open_time - m.open_time % width;
            if bucket > end {
                break;
            }
            if current.as_ref().is_some_and(|c| c.open_time != bucket) {
                out.extend(current.take());
            }
            fold(&mut current, coin, interval, Piece::candle(m));
        }
        out.extend(current);
        let skip = out.len().saturating_sub(MAX_CANDLES);
        out.drain(..skip);
        out
    }

    /// The funding settlements of `coin` in `[start, end]`, oldest first, at most
    /// [`MAX_FUNDING_ROWS`]. A recording holds the rate but not the premium, which is `0.0`.
    pub fn fundings(&self, coin: &str, start: u64, end: u64) -> Vec<FundingHistoryEntry> {
        let coins = self.lock();
        let Some(tape) = coins.get(coin) else {
            return Vec::new();
        };
        tape.fundings
            .iter()
            .filter(|(t, _)| *t >= start && *t <= end)
            .take(MAX_FUNDING_ROWS)
            .map(|(time, rate)| FundingHistoryEntry {
                coin: coin.to_string(),
                funding_rate: Num(*rate),
                premium: Num::ZERO,
                time: *time,
            })
            .collect()
    }
}
