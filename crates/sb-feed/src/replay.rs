//! Replay of a recording (`fixtures/ws/*.all.jsonl` format) through the same [`FeedCore`] the
//! live feed uses.
//!
//! Each line is `{"recv_ms": <float ms>, "msg": <server frame>}`. The recorded receive time
//! stands in for the local clock, and between two frames the core is polled at exactly the
//! moments something would happen (an event becoming due, a `Clock` tick), so the output is what
//! the live feed would have emitted had it received those frames at those times. Resync requests
//! cannot be honoured in a recording; after a broken diff the book comes back with the next full
//! `l2Book` frame in the file.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use sb_core::MarketEvent;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::cache::MarketCache;
use crate::config::CoreConfig;
use crate::core::{CoreStats, FeedCore, Signal};
use crate::error::FeedError;

/// How fast a replay is delivered.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pace {
    /// As fast as the consumer reads.
    AsFast,
    /// Spaced as recorded, divided by `speed` (2.0 = twice as fast). This is a playback rate,
    /// not a market value.
    Recorded {
        /// Playback rate; values that are not positive are treated as 1.
        speed: f64,
    },
}

#[derive(Deserialize)]
struct Line {
    recv_ms: f64,
    msg: serde_json::Value,
}

/// An iterator over the events of one recording.
pub struct Replay<R> {
    core: FeedCore,
    lines: std::io::Lines<R>,
    out: VecDeque<(u64, MarketEvent)>,
    signals: Vec<(u64, Signal)>,
    last_ms: u64,
    finished: bool,
}

impl Replay<BufReader<File>> {
    /// Opens a recording file.
    pub fn open(path: impl AsRef<Path>, cfg: CoreConfig) -> Result<Self, FeedError> {
        Ok(Self::from_reader(BufReader::new(File::open(path)?), cfg))
    }
}

impl<R: BufRead> Replay<R> {
    /// Replays from any line reader.
    pub fn from_reader(reader: R, cfg: CoreConfig) -> Self {
        Self {
            core: FeedCore::new(cfg, MarketCache::new()),
            lines: reader.lines(),
            out: VecDeque::new(),
            signals: Vec::new(),
            last_ms: 0,
            finished: false,
        }
    }

    /// The cache as the frames read so far left it.
    pub fn cache(&self) -> &MarketCache {
        self.core.cache()
    }

    /// Counters of the underlying core.
    pub fn stats(&self) -> &CoreStats {
        self.core.stats()
    }

    /// Signals raised so far, with the recorded time of the frame that raised them. A live feed
    /// would have acted on these (resubscribed); a replay can only report them.
    pub fn signals(&self) -> &[(u64, Signal)] {
        &self.signals
    }

    fn advance_to(&mut self, now_ms: u64) {
        while let Some(at) = self.core.next_wakeup().filter(|&t| t < now_ms) {
            let at = at.max(self.last_ms);
            self.out
                .extend(self.core.poll(at).into_iter().map(|e| (at, e)));
            self.last_ms = at;
        }
        self.out
            .extend(self.core.poll(now_ms).into_iter().map(|e| (now_ms, e)));
        self.last_ms = now_ms;
    }

    /// The next event together with the recorded local time (ms) at which the live feed would
    /// have released it.
    pub fn next_timed(&mut self) -> Option<Result<(u64, MarketEvent), FeedError>> {
        loop {
            if let Some(item) = self.out.pop_front() {
                return Some(Ok(item));
            }
            if self.finished {
                return None;
            }
            match self.lines.next() {
                None => {
                    self.finished = true;
                    let at = self.last_ms;
                    self.out
                        .extend(self.core.flush().into_iter().map(|e| (at, e)));
                }
                Some(Err(e)) => return Some(Err(FeedError::Io(e))),
                Some(Ok(text)) if text.trim().is_empty() => {}
                Some(Ok(text)) => match serde_json::from_str::<Line>(&text) {
                    Err(e) => return Some(Err(FeedError::Decode(format!("recording line: {e}")))),
                    Ok(line) => {
                        // Float-to-int `as` saturates and maps NaN to 0, so a bad value cannot panic.
                        let now_ms = (line.recv_ms as u64).max(self.last_ms);
                        self.advance_to(now_ms);
                        let signals = self.core.on_value(now_ms, line.msg);
                        self.signals
                            .extend(signals.into_iter().map(|s| (now_ms, s)));
                    }
                },
            }
        }
    }
}

impl<R: BufRead> Iterator for Replay<R> {
    type Item = Result<MarketEvent, FeedError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_timed().map(|r| r.map(|(_, e)| e))
    }
}

/// Replays a recording on a background task and returns the event stream and the cache it
/// fills. Lines that do not parse are skipped. The stream ends when the file does.
pub fn spawn_replay(
    path: impl AsRef<Path>,
    cfg: CoreConfig,
    pace: Pace,
) -> Result<(mpsc::Receiver<MarketEvent>, MarketCache), FeedError> {
    let mut replay = Replay::open(path, cfg)?;
    let cache = replay.cache().clone();
    let (tx, rx) = mpsc::channel(1024);
    tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        let mut first_ms = None;
        while let Some(item) = replay.next_timed() {
            let Ok((at_ms, event)) = item else { continue };
            if let Pace::Recorded { speed } = pace {
                let speed = if speed > 0.0 { speed } else { 1.0 };
                let offset = at_ms.saturating_sub(*first_ms.get_or_insert(at_ms));
                let target = started + Duration::from_secs_f64(offset as f64 / 1000.0 / speed);
                tokio::time::sleep_until(target).await;
            }
            if tx.send(event).await.is_err() {
                break;
            }
        }
    });
    Ok((rx, cache))
}

/// A single-reader replay with an explicit release boundary. The decoding core
/// reads ahead to reorder frames. Never expose that cache to a strategy.
pub struct SteppedReplay {
    source: Replay<BufReader<File>>,
    next: Option<MarketEvent>,
    visible: MarketCache,
}

impl SteppedReplay {
    /// Open a recording and prime one event without publishing anything.
    pub fn open(path: &Path) -> Result<Self, FeedError> {
        let mut source = Replay::open(path, CoreConfig::default())?;
        let next = source.next().transpose()?;
        if next.is_none() {
            return Err(FeedError::Decode("no market events in recording".into()));
        }
        Ok(Self {
            source,
            next,
            visible: MarketCache::new(),
        })
    }

    /// The strategy's view contains only events already released.
    pub fn visible(&self) -> &MarketCache {
        &self.visible
    }

    /// Exchange timestamp of the next event, or None at EOF.
    pub fn next_time(&self) -> Option<u64> {
        self.next.as_ref().map(MarketEvent::time_ms)
    }

    /// Release one event. Rebuild wire state from that event, never a later book.
    pub fn release(&mut self) -> Result<Option<MarketEvent>, FeedError> {
        use sb_types::Num;
        use sb_types::common::{Level, PerpAssetCtx};
        use sb_types::ws::WsBbo;
        let Some(event) = self.next.take() else {
            return Ok(None);
        };
        let time = event.time_ms();
        if let Some(coin) = event.coin() {
            self.visible.update(coin, |c| {
                c.updated_local_ms = time;
                match &event {
                    MarketEvent::Book { bids, asks, .. } => {
                        let book = crate::book::BookState {
                            coin: coin.into(),
                            time,
                            bids: bids.clone(),
                            asks: asks.clone(),
                        }
                        .to_l2_book();
                        c.book = Some(book);
                    }
                    MarketEvent::Bbo { bid, ask, .. } => {
                        let level = |l: &sb_core::Level| Level {
                            px: Num(l.px),
                            sz: Num(l.sz),
                            n: l.n,
                        };
                        c.bbo = Some(WsBbo {
                            coin: coin.into(),
                            time,
                            bbo: [bid.as_ref().map(level), ask.as_ref().map(level)],
                        });
                    }
                    MarketEvent::Trade { tid, hash, .. } => {
                        // Recover the participant addresses only for this released print.
                        if let Some(mut row) = self
                            .source
                            .cache()
                            .recent_trades(coin)
                            .into_iter()
                            .find(|t| t.tid == *tid && t.hash == *hash)
                        {
                            row.time = time;
                            c.trades.push_back(row);
                            if c.trades.len() > CoreConfig::default().recent_trades {
                                c.trades.pop_front();
                            }
                        }
                    }
                    MarketEvent::AssetCtx {
                        funding,
                        open_interest,
                        mark_px,
                        oracle_px,
                        mid_px,
                        ..
                    } => {
                        // MarketEvent has no daily statistics or impact-price series.
                        c.ctx = Some(PerpAssetCtx {
                            funding: Num(*funding),
                            open_interest: Num(*open_interest),
                            mark_px: Num(*mark_px),
                            oracle_px: Num(*oracle_px),
                            mid_px: mid_px.map(Num),
                            prev_day_px: Num::ZERO,
                            day_ntl_vlm: Num::ZERO,
                            day_base_vlm: Num::ZERO,
                            premium: None,
                            impact_pxs: None,
                        });
                    }
                    MarketEvent::Gap { .. } => {
                        c.book = None;
                        c.bbo = None;
                    }
                    _ => {}
                }
            });
        } else if matches!(event, MarketEvent::Gap { .. }) {
            self.visible.update_all(|c| {
                c.book = None;
                c.bbo = None;
            });
        }
        self.next = self.source.next().transpose()?;
        Ok(Some(event))
    }
}
