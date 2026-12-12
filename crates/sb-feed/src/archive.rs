//! Hourly, independently compressed streams of released market events.
//! The sorted UTC hour filenames are the seek index. Each Book is a complete
//! snapshot, so opening a window never depends on the preceding hour.
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::{FeedError, MarketCache};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use sb_core::MarketEvent;
use sb_types::{common::PerpAssetCtx, ws::WsTrade};
use serde::{Deserialize, Serialize};

const HOUR: u64 = 3_600_000;
const EXT: &str = ".events.jsonl.gz";

#[derive(Serialize, Deserialize)]
struct Row {
    event: MarketEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trade: Option<WsTrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<PerpAssetCtx>,
}

type Encoder = GzEncoder<BufWriter<File>>;

/// Writes a single coin to a new run directory. Never opens an existing
/// recording for writing, including when two recorders start simultaneously.
pub struct ArchiveWriter {
    dir: PathBuf,
    coin: String,
    retain: Option<u64>,
    files: VecDeque<(u64, PathBuf)>,
    segment: Option<Encoder>,
    flushed: u64,
}

impl ArchiveWriter {
    /// Reserve a run directory under `root`. Retention moves older completed
    /// files to an unindexed archive without removing any data.
    pub fn create(
        root: &Path,
        coin: &str,
        start: u64,
        retain: Option<u64>,
    ) -> Result<Self, FeedError> {
        if coin.is_empty() || retain == Some(0) {
            return Err(FeedError::Decode(
                "coin and positive retention required".into(),
            ));
        }
        fs::create_dir_all(root)?;
        let slug: String = coin
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let dir = root.join(format!("{slug}-{start}"));
        fs::create_dir(&dir)?;
        Ok(Self {
            dir,
            coin: coin.into(),
            retain,
            files: VecDeque::new(),
            segment: None,
            flushed: 0,
        })
    }

    /// Pass this directory to `serve --replay`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn close(&mut self) -> Result<(), FeedError> {
        if let Some(segment) = self.segment.take() {
            let mut file = segment.finish()?;
            file.flush()?;
            file.get_ref().sync_all()?;
        }
        Ok(())
    }

    /// Finalize the last gzip member and sync its bytes to disk.
    pub fn finish(mut self) -> Result<(), FeedError> {
        self.close()
    }

    /// Store one event. The feed already converts disconnects, missed trades
    /// and resyncs to explicit gaps. Metadata lives in the run's info directory.
    pub fn push(&mut self, event: MarketEvent, cache: &MarketCache) -> Result<(), FeedError> {
        if matches!(event, MarketEvent::Meta { .. }) || event.coin().is_some_and(|c| c != self.coin)
        {
            return Ok(());
        }
        let time = event.time_ms();
        let hour = time / HOUR;
        if self.files.back().is_none_or(|(prev, _)| hour > *prev) {
            self.close()?;
            let path = self.dir.join(format!("{hour:012}{EXT}"));
            let file = File::create_new(&path)?;
            self.segment = Some(GzEncoder::new(BufWriter::new(file), Compression::fast()));
            self.files.push_back((hour, path));
            if let Some(keep) = self.retain {
                while self
                    .files
                    .front()
                    .is_some_and(|(old, _)| hour - old >= keep)
                {
                    let (_, path) = self.files.pop_front().unwrap();
                    let archive = self.dir.join("archive");
                    fs::create_dir_all(&archive)?;
                    let dest = archive.join(path.file_name().unwrap());
                    if dest.try_exists()? {
                        return Err(FeedError::Decode(format!(
                            "archive destination exists: {}",
                            dest.display()
                        )));
                    }
                    fs::rename(path, dest)?;
                }
            }
        }
        let trade = match &event {
            MarketEvent::Trade {
                coin, tid, hash, ..
            } => cache.trade(coin, *tid, hash),
            _ => None,
        };
        let context = match &event {
            MarketEvent::AssetCtx { coin, mark_px, .. } => {
                cache.ctx(coin).filter(|c| c.mark_px.get() == *mark_px)
            }
            _ => None,
        };
        let out = self.segment.as_mut().unwrap();
        serde_json::to_writer(
            &mut *out,
            &Row {
                event,
                trade,
                context,
            },
        )
        .map_err(|e| FeedError::Decode(e.to_string()))?;
        out.write_all(b"\n")?;
        if time.saturating_sub(self.flushed) >= 5000 {
            out.flush()?;
            self.flushed = time;
        }
        Ok(())
    }
}

type Lines = std::io::Lines<BufReader<MultiGzDecoder<File>>>;

pub(crate) struct ArchiveReader {
    paths: VecDeque<PathBuf>,
    current: Option<Lines>,
    from: u64,
    until: u64,
    last: Option<u64>,
    held: Option<Row>,
    pub cache: MarketCache,
}

impl ArchiveReader {
    pub fn open(dir: &Path, from: u64, until: u64) -> Result<Self, FeedError> {
        if until <= from {
            return Err(FeedError::Decode("empty or reversed time range".into()));
        }
        let mut paths = vec![];
        for item in fs::read_dir(dir)? {
            let item = item?;
            if !item.file_type()?.is_file() {
                continue;
            }
            let name = item.file_name();
            let Some(hour) = name
                .to_str()
                .and_then(|n| n.strip_suffix(EXT))
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if (from / HOUR..=(until - 1) / HOUR).contains(&hour) {
                paths.push(item.path());
            }
        }
        paths.sort();
        Ok(Self {
            paths: paths.into(),
            current: None,
            from,
            until,
            last: None,
            held: None,
            cache: MarketCache::new(),
        })
    }

    fn read(&mut self) -> Result<Option<MarketEvent>, FeedError> {
        loop {
            let row = if let Some(row) = self.held.take() {
                row
            } else {
                if self.current.is_none() {
                    let Some(path) = self.paths.pop_front() else {
                        return Ok(None);
                    };
                    let file = File::open(path)?;
                    self.current = Some(BufReader::new(MultiGzDecoder::new(file)).lines());
                }
                let Some(line) = self.current.as_mut().unwrap().next() else {
                    self.current = None;
                    continue;
                };
                let row: Row = serde_json::from_str(&line?)
                    .map_err(|e| FeedError::Decode(format!("archive row: {e}")))?;
                let time = row.event.time_ms();
                if time < self.from {
                    continue;
                }
                if time >= self.until {
                    return Ok(None);
                }
                // A healthy feed writes synthetic clocks even on a quiet book.
                // A missing segment or stalled capture is not quiet trading.
                if let Some(last) = self.last
                    && time.saturating_sub(last) > 10_000
                    && !matches!(row.event, MarketEvent::Gap { .. })
                {
                    self.held = Some(row);
                    return Ok(Some(MarketEvent::Gap {
                        coin: None,
                        time_ms: last + 1,
                        reason: format!("recording silent from {last} to {time}"),
                    }));
                }
                row
            };
            self.last = Some(row.event.time_ms());
            if let Some(coin) = row.event.coin()
                && (row.trade.is_some() || row.context.is_some())
            {
                self.cache.update(coin, |c| {
                    if let Some(t) = row.trade {
                        c.trades.push_back(t);
                        if c.trades.len() > 200 {
                            c.trades.pop_front();
                        }
                    }
                    if let Some(ctx) = row.context {
                        c.ctx = Some(ctx);
                    }
                });
            }
            return Ok(Some(row.event));
        }
    }
}

impl Iterator for ArchiveReader {
    type Item = Result<MarketEvent, FeedError>;
    fn next(&mut self) -> Option<Self::Item> {
        self.read().transpose()
    }
}
