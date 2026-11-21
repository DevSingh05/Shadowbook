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
