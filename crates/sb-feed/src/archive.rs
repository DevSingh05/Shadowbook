//! Continuous recordings of the public feed: one gzip file per coin per hour, plus an index.
//!
//! ```text
//! DIR/recording.json                          marks the directory as a recording
//! DIR/index.jsonl                             one line per closed file (and per removed file)
//! DIR/recorder.lock                           held while a recorder writes here
//! DIR/info/<name>.{request,response}.json     the `/info` replies a replay needs
//! DIR/coins/<coin>/<UTC start>.events.jsonl.gz
//! DIR/feed/<UTC start>.events.jsonl.gz        events of no single coin (reconnect gaps, clocks)
//! ```
//!
//! A file holds the events the feed released for one coin in one period (an hour unless
//! configured), one JSON object per line. They are the feed's output, not raw frames: gaps are
//! already explicit, every `Book` is a full snapshot, so a file is readable on its own and a
//! replay can start at any of them.
//!
//! **Crash safety.** The gzip stream is sync-flushed about once a second, so everything up to
//! the last flush decodes even if the process dies and the stream is never finished. The reader
//! takes the lines that decode and reports the torn end as a gap. The next recorder started on
//! the directory writes such a file again from its readable lines (temporary file, then
//! rename), keeps the torn original beside it as `<name>.torn`, and indexes the clean file.
//!
//! **Index.** A file name is the UTC start of its period, so a time range is found from names
//! alone; `index.jsonl` adds what listing needs without decompressing anything (first and last
//! event time, counts, gaps, sizes). A file missing from the index (the one being written, or
//! one a crash left) is read directly.
//!
//! **Retention** is off unless asked for, and only ever removes closed files that this
//! directory's own index lists and that sit where the recorder puts them.
//!
//! Directories written by `shadowbook record` 0.1.0 (`<hour number>.events.jsonl.gz` in the run
//! directory itself) are still read.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use sb_core::MarketEvent;
use sb_types::{common::PerpAssetCtx, ws::WsTrade};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::{FeedError, FeedHandle, MarketCache};

const HOUR: u64 = 3_600_000;
const EXT: &str = ".events.jsonl.gz";
const MANIFEST: &str = "recording.json";
const INDEX: &str = "index.jsonl";
const LOCK: &str = "recorder.lock";
const FORMAT: &str = "shadowbook-market-recording";
/// A healthy feed emits a `Clock` at least every 200 ms, so ten seconds with nothing at all in
/// a recording means nothing was being recorded.
const SILENCE_MS: u64 = 10_000;
/// Gaps kept per index line; the count is always exact.
const GAPS_LISTED: usize = 32;

fn bad(message: impl Into<String>) -> FeedError {
    FeedError::Recording(message.into())
}

// ---------------------------------------------------------------------------------------------
// Time: file names and `--from` / `--to` are UTC, and the workspace has no date dependency.

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn parts(ms: u64) -> (i64, u32, u32, u64, u64, u64, u64) {
    let secs = ms / 1000;
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let day = secs % 86_400;
    (y, m, d, day / 3600, day % 3600 / 60, day % 60, ms % 1000)
}

/// `20261217T140000Z`: how a file is named after the start of its period.
pub fn stamp(ms: u64) -> String {
    let (y, m, d, h, min, s, _) = parts(ms);
    format!("{y:04}{m:02}{d:02}T{h:02}{min:02}{s:02}Z")
}

/// `2026-12-17T14:00:00Z`, with milliseconds when they are not zero.
pub fn iso(ms: u64) -> String {
    let (y, m, d, h, min, s, milli) = parts(ms);
    if milli == 0 {
        format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
    } else {
        format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}.{milli:03}Z")
    }
}

/// Reads a UTC time: epoch milliseconds (`1797516000000`), `2026-12-17`, `2026-12-17T14:00`,
/// `2026-12-17T14:00:05.250Z`, or a file-name stamp (`20261217T140000Z`).
pub fn parse_time(text: &str) -> Result<u64, String> {
    let s = text.trim();
    let err = || {
        format!(
            "cannot read {text:?} as a UTC time; use epoch milliseconds or 2026-12-17T14:00:00Z"
        )
    };
    if !s.is_ascii() {
        return Err(err());
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().map_err(|_| err());
    }
    let s = s.strip_suffix(['Z', 'z']).unwrap_or(s);
    let (date, time) = match s.split_once(['T', 't', ' ']) {
        Some((d, t)) => (d, t),
        None => (s, ""),
    };
    let num = |t: &str, len: usize| -> Option<u64> {
        (t.len() == len && t.bytes().all(|b| b.is_ascii_digit()))
            .then(|| t.parse().ok())
            .flatten()
    };
    let (y, m, d) = if date.contains('-') {
        let mut it = date.split('-');
        let (y, m, d) = (it.next(), it.next(), it.next());
        if it.next().is_some() {
            return Err(err());
        }
        (
            y.and_then(|t| num(t, 4)),
            m.and_then(|t| num(t, 2)),
            d.and_then(|t| num(t, 2)),
        )
    } else if date.len() == 8 {
        (num(&date[..4], 4), num(&date[4..6], 2), num(&date[6..], 2))
    } else {
        (None, None, None)
    };
    let (Some(y), Some(m), Some(d)) = (y, m, d) else {
        return Err(err());
    };
    let (clock, frac) = match time.split_once('.') {
        Some((c, f)) => (c, f),
        None => (time, ""),
    };
    let fields: Vec<Option<u64>> = if clock.is_empty() {
        vec![]
    } else if clock.contains(':') {
        clock.split(':').map(|t| num(t, 2)).collect()
    } else if clock.len() == 4 || clock.len() == 6 {
        (0..clock.len() / 2)
            .map(|i| num(&clock[2 * i..2 * i + 2], 2))
            .collect()
    } else {
        vec![None]
    };
    if fields.len() > 3 || fields.len() == 1 || fields.iter().any(Option::is_none) {
        return Err(err());
    }
    let field = |i: usize| fields.get(i).copied().flatten().unwrap_or(0);
    let (h, min, sec) = (field(0), field(1), field(2));
    let milli = if frac.is_empty() && !time.contains('.') {
        0
    } else if !frac.is_empty() && frac.len() <= 9 && frac.bytes().all(|b| b.is_ascii_digit()) {
        format!("{frac:0<3}")[..3]
            .parse::<u64>()
            .map_err(|_| err())?
    } else {
        return Err(err());
    };
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(err());
    }
    if h > 23 || min > 59 || sec > 59 {
        return Err(err());
    }
    let days = days_from_civil(y as i64, m as u32, d as u32);
    if civil_from_days(days) != (y as i64, m as u32, d as u32) {
        return Err(err()); // 31 February
    }
    Ok(days as u64 * 86_400_000 + h * HOUR + min * 60_000 + sec * 1000 + milli)
}

fn parse_stamp(name: &str) -> Option<u64> {
    let b = name.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let ms = parse_time(name).ok()?;
    (stamp(ms) == name).then_some(ms)
}

// ---------------------------------------------------------------------------------------------
// Names on disk.

/// A coin as a directory name. Letters, digits, `_` and `-` stay; every other byte becomes
/// `%XX`, so `xyz:XYZ100` is `xyz%3AXYZ100` and no two coins share a name.
pub fn coin_dir(coin: &str) -> String {
    let mut out = String::new();
    for b in coin.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn coin_from_dir(name: &str) -> Option<String> {
    let b = name.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = name.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    let coin = String::from_utf8(out).ok()?;
    (!coin.is_empty() && coin_dir(&coin) == name).then_some(coin)
}

fn rel_path(coin: Option<&str>, bucket_ms: u64) -> String {
    match coin {
        Some(c) => format!("coins/{}/{}{EXT}", coin_dir(c), stamp(bucket_ms)),
        None => format!("feed/{}{EXT}", stamp(bucket_ms)),
    }
}

/// The coin and period start a relative path names, if it is one the recorder would write.
fn owned_path(rel: &str) -> Option<(Option<String>, u64)> {
    let parts: Vec<&str> = rel.split('/').collect();
    let (coin, name) = match parts.as_slice() {
        ["feed", name] => (None, name),
        ["coins", dir, name] => (Some(coin_from_dir(dir)?), name),
        _ => return None,
    };
    let bucket = parse_stamp(name.strip_suffix(EXT)?)?;
    (rel_path(coin.as_deref(), bucket) == rel).then_some((coin, bucket))
}

// ---------------------------------------------------------------------------------------------
// Lines and the index.

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize)]
struct Row {
    /// Position in the recorder's output across all files of one run: equal times replay in
    /// the order they were released.
    #[serde(default, skip_serializing_if = "is_zero")]
    n: u64,
    event: MarketEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trade: Option<WsTrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<PerpAssetCtx>,
}

/// One closed file, as `index.jsonl` describes it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Segment {
    /// Path below the recording directory, with `/`.
    pub file: String,
    /// `None` for the `feed/` stream.
    pub coin: Option<String>,
    /// Start of the period the file covers (epoch ms).
    pub bucket_ms: u64,
    /// Length of that period.
    pub span_ms: u64,
    /// Exchange time of the first event.
    pub first_ms: u64,
    /// Exchange time of the last event.
    pub last_ms: u64,
    /// Lines in the file.
    pub events: u64,
    /// How many of them are trades.
    pub trades: u64,
    /// How many are gaps.
    pub gap_count: u64,
    /// The first gaps, as `(time, reason)`.
    pub gaps: Vec<(u64, String)>,
    /// Bytes of JSON lines before compression.
    pub raw_bytes: u64,
    /// Bytes of the file.
    pub bytes: u64,
    /// The file was left unfinished by a crash and indexed by a later run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovered: bool,
}

impl Segment {
    fn note(&mut self, event: &MarketEvent, line_bytes: usize) {
        let time = event.time_ms();
        if self.events == 0 {
            self.first_ms = time;
        }
        self.last_ms = self.last_ms.max(time);
        self.events += 1;
        self.raw_bytes += line_bytes as u64 + 1;
        match event {
            MarketEvent::Trade { .. } => self.trades += 1,
            MarketEvent::Gap { reason, .. } => {
                self.gap_count += 1;
                if self.gaps.len() < GAPS_LISTED {
                    self.gaps.push((time, reason.clone()));
                }
            }
            _ => {}
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum IndexLine {
    Removed {
        removed: String,
        at_ms: u64,
        reason: String,
    },
    Segment(Segment),
}

/// The index as it stands: later lines replace earlier ones for the same file. Lines that do
/// not parse (a torn last line) are skipped.
fn load_index(dir: &Path) -> Result<BTreeMap<String, Segment>, FeedError> {
    let mut out = BTreeMap::new();
    let file = match File::open(dir.join(INDEX)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for line in BufReader::new(file).split(b'\n') {
        match serde_json::from_slice::<IndexLine>(&line?) {
            Ok(IndexLine::Segment(s)) => {
                out.insert(s.file.clone(), s);
            }
            Ok(IndexLine::Removed { removed, .. }) => {
                out.remove(&removed);
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

/// The decoded lines of one file. Reading stops at the first byte that does not decode; the
/// lines before it are good (see the module docs on crash safety).
struct SegmentLines {
    reader: BufReader<MultiGzDecoder<File>>,
    buf: Vec<u8>,
    truncated: bool,
}

impl SegmentLines {
    fn open(path: &Path) -> Result<Self, FeedError> {
        Ok(Self {
            reader: BufReader::new(MultiGzDecoder::new(File::open(path)?)),
            buf: Vec::new(),
            truncated: false,
        })
    }

    /// Reads the next complete line into `buf` (without its newline). `false` at the end.
    fn advance(&mut self) -> bool {
        self.buf.clear();
        match self.reader.read_until(b'\n', &mut self.buf) {
            Ok(0) => false,
            Ok(_) if self.buf.last() == Some(&b'\n') => {
                self.buf.pop();
                true
            }
            _ => {
                self.truncated = true;
                false
            }
        }
    }
}

/// Reads a whole file for its statistics, handing every good line to `each`. Returns whether
/// the end was torn.
fn scan(
    path: &Path,
    seg: &mut Segment,
    mut each: impl FnMut(&[u8]) -> Result<(), FeedError>,
) -> Result<bool, FeedError> {
    let mut lines = SegmentLines::open(path)?;
    while lines.advance() {
        let line = &lines.buf;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let row: Row = serde_json::from_slice(line)
            .map_err(|e| bad(format!("{}: archive row: {e}", path.display())))?;
        if seg.coin.is_none() {
            seg.coin = row.event.coin().map(str::to_owned);
        }
        seg.note(&row.event, line.len());
        each(line)?;
    }
    seg.bytes = fs::metadata(path)?.len();
    Ok(lines.truncated)
}

/// Statistics of a file on disk. With `repair` (only the recorder sets it), a torn file that
/// holds events is replaced by a clean one made of its readable lines, and the torn original
/// stays next to it as `<name>.torn`.
fn scan_file(
    dir: &Path,
    rel: &str,
    coin: Option<&str>,
    bucket_ms: u64,
    span_ms: u64,
    repair: bool,
) -> Result<(Segment, bool), FeedError> {
    let path = dir.join(rel);
    let empty = || Segment {
        file: rel.to_owned(),
        bucket_ms,
        span_ms,
        ..Segment::default()
    };
    let mut seg = empty();
    let truncated = scan(&path, &mut seg, |_| Ok(()))?;
    if truncated && repair && seg.events > 0 {
        let tmp = path.with_extension("gz.tmp");
        let mut enc = GzEncoder::new(File::create(&tmp)?, Compression::default());
        seg = empty();
        scan(&path, &mut seg, |line| {
            enc.write_all(line)?;
            Ok(enc.write_all(b"\n")?)
        })?;
        let file = enc.finish()?;
        file.sync_all()?;
        // The original gets a second name before the clean file takes its place, so the path
        // always holds one of the two and nothing is thrown away.
        let aside = (0u32..)
            .map(|i| match i {
                0 => path.with_extension("gz.torn"),
                i => path.with_extension(format!("gz.torn{i}")),
            })
            .find(|p| !p.exists())
            .unwrap_or_else(|| path.with_extension("gz.torn"));
        fs::hard_link(&path, &aside)?;
        fs::rename(&tmp, &path)?;
        seg.bytes = fs::metadata(&path)?.len();
        tracing::warn!(
            file = %path.display(),
            events = seg.events,
            original = %aside.display(),
            "recovered an unfinished recording file"
        );
    }
    seg.coin = coin.map(str::to_owned).or(seg.coin);
    seg.recovered = truncated;
    Ok((seg, truncated))
}

/// A file found in a recording directory.
#[derive(Clone, Debug)]
struct Found {
    rel: String,
    bucket_ms: u64,
}

/// Every stream of a directory with its files in time order. The key is the coin; `feed` is
/// `(1, "")` and a 0.1.0 run directory `(0, "")`, so both sort before the coins.
type Streams = BTreeMap<(u8, String), Vec<Found>>;

fn discover(dir: &Path) -> Result<Streams, FeedError> {
    fn files(
        dir: &Path,
        prefix: &str,
        parse: impl Fn(&str) -> Option<u64>,
    ) -> Result<Vec<Found>, FeedError> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for item in entries {
            let item = item?;
            let name = item.file_name();
            let Some(bucket_ms) = name
                .to_str()
                .and_then(|n| n.strip_suffix(EXT))
                .and_then(&parse)
            else {
                continue;
            };
            if item.file_type()?.is_file() {
                out.push(Found {
                    rel: format!("{prefix}{}", name.to_string_lossy()),
                    bucket_ms,
                });
            }
        }
        out.sort_by(|a, b| (a.bucket_ms, &a.rel).cmp(&(b.bucket_ms, &b.rel)));
        Ok(out)
    }
    let mut out = Streams::new();
    let legacy = files(dir, "", |n| {
        n.parse::<u64>().ok().and_then(|h| h.checked_mul(HOUR))
    })?;
    if !legacy.is_empty() {
        out.insert((0, String::new()), legacy);
    }
    let feed = files(&dir.join("feed"), "feed/", parse_stamp)?;
    if !feed.is_empty() {
        out.insert((1, String::new()), feed);
    }
    if let Ok(entries) = fs::read_dir(dir.join("coins")) {
        for item in entries {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            let Some(coin) = coin_from_dir(&name) else {
                continue;
            };
            let found = files(&item.path(), &format!("coins/{name}/"), parse_stamp)?;
            if !found.is_empty() {
                out.insert((2, coin), found);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Writing.

/// What the recorder may remove. Both limits default to off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Retention {
    /// Remove closed files whose last event is older than this, measured against the newest
    /// event recorded (not the wall clock).
    pub max_age_ms: Option<u64>,
    /// Remove the oldest closed files while the recording's files total more than this.
    pub max_bytes: Option<u64>,
}

/// Settings of [`ArchiveWriter`].
#[derive(Clone, Debug)]
pub struct ArchiveConfig {
    /// The recording directory. Created when missing; an existing one must be empty or a
    /// recording.
    pub dir: PathBuf,
    /// Length of the period one file covers. An hour; tests use seconds. Whole seconds.
    pub rollover_ms: u64,
    /// How often the gzip streams are sync-flushed: what a crash can lose.
    pub flush_every: Duration,
    /// Off by default.
    pub retention: Retention,
}

impl ArchiveConfig {
    /// Hourly files, a flush every second, nothing ever removed.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            rollover_ms: HOUR,
            flush_every: Duration::from_secs(1),
            retention: Retention::default(),
        }
    }
}

struct Open {
    seg: Segment,
    path: PathBuf,
    enc: GzEncoder<File>,
    /// Lines written since the last flush. A flush costs a few bytes even when it is empty.
    unflushed: bool,
}

#[derive(Default)]
struct Stream {
    open: Option<Open>,
    /// Last event time recorded by an earlier run, until this run has written its first event.
    resumed_from: Option<u64>,
}

/// Records events into a recording directory. One writer per directory at a time (a lock file
/// enforces it); a new writer on an existing recording continues it.
pub struct ArchiveWriter {
    cfg: ArchiveConfig,
    _lock: File,
    index: File,
    segments: BTreeMap<String, Segment>,
    streams: HashMap<Option<String>, Stream>,
    seq: u64,
    newest_ms: u64,
    flushed: Instant,
    line: Vec<u8>,
    removed: Vec<String>,
}

impl ArchiveWriter {
    /// Opens (or creates) the recording in `cfg.dir`, indexes and repairs files a crashed run
    /// left, and applies retention if any is set.
    pub fn open(cfg: ArchiveConfig) -> Result<Self, FeedError> {
        if cfg.rollover_ms < 1000 || !cfg.rollover_ms.is_multiple_of(1000) {
            return Err(bad("the rollover period must be whole seconds"));
        }
        if cfg.retention.max_age_ms == Some(0) || cfg.retention.max_bytes == Some(0) {
            return Err(bad("a retention limit must be positive"));
        }
        fs::create_dir_all(&cfg.dir)?;
        let manifest = cfg.dir.join(MANIFEST);
        match fs::read(&manifest) {
            Ok(bytes) => {
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                if v["format"] != FORMAT || v["version"] != 2 {
                    return Err(bad(format!(
                        "{} is not a recording this version can continue",
                        manifest.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if fs::read_dir(&cfg.dir)?.next().is_some() {
                    return Err(bad(format!(
                        "{} is not empty and is not a recording (no {MANIFEST}); refusing to write into it",
                        cfg.dir.display()
                    )));
                }
                let body = serde_json::json!({
                    "format": FORMAT,
                    "version": 2,
                    "created_ms": crate::live::now_ms(),
                });
                let mut f = File::create_new(&manifest)?;
                f.write_all(format!("{body}\n").as_bytes())?;
                f.sync_all()?;
            }
            Err(e) => return Err(e.into()),
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cfg.dir.join(LOCK))?;
        if lock.try_lock().is_err() {
            return Err(bad(format!(
                "another recorder is writing to {}",
                cfg.dir.display()
            )));
        }
        let mut segments = load_index(&cfg.dir)?;
        let index = OpenOptions::new()
            .create(true)
            .append(true)
            .open(cfg.dir.join(INDEX))?;
        let mut me = Self {
            _lock: lock,
            index,
            segments: BTreeMap::new(),
            streams: HashMap::new(),
            seq: 0,
            newest_ms: 0,
            flushed: Instant::now(),
            line: Vec::new(),
            removed: Vec::new(),
            cfg,
        };
        // Files a crash left: on disk, not in the index.
        for ((kind, coin), files) in discover(&me.cfg.dir)? {
            if kind == 0 {
                continue; // a 0.1.0 run's files are not this recorder's
            }
            let coin = (kind == 2).then_some(coin);
            for f in files {
                if segments.contains_key(&f.rel) {
                    continue;
                }
                let span = me.cfg.rollover_ms;
                let seg = match scan_file(
                    &me.cfg.dir,
                    &f.rel,
                    coin.as_deref(),
                    f.bucket_ms,
                    span,
                    true,
                ) {
                    Ok((seg, _)) => seg,
                    Err(e) => {
                        // Not readable as a recording file: left as it is, and out of the index.
                        tracing::warn!(file = %f.rel, error = %e, "skipping an unreadable file");
                        continue;
                    }
                };
                if seg.events > 0 {
                    me.append_index(&IndexLine::Segment(seg.clone()))?;
                    segments.insert(seg.file.clone(), seg);
                }
            }
        }
        for seg in segments.values() {
            let stream = me.streams.entry(seg.coin.clone()).or_default();
            stream.resumed_from = stream.resumed_from.max(Some(seg.last_ms));
            me.newest_ms = me.newest_ms.max(seg.last_ms);
        }
        me.segments = segments;
        me.retain()?;
        Ok(me)
    }

    /// The recording directory.
    pub fn dir(&self) -> &Path {
        &self.cfg.dir
    }

    /// Files retention has removed since this writer was opened, as paths below the directory.
    pub fn removed(&self) -> &[String] {
        &self.removed
    }

    fn append_index(&mut self, line: &IndexLine) -> Result<(), FeedError> {
        let mut text = serde_json::to_vec(line).map_err(|e| bad(e.to_string()))?;
        text.push(b'\n');
        self.index.write_all(&text)?;
        self.index.sync_data()?;
        Ok(())
    }

    fn close(&mut self, key: &Option<String>) -> Result<(), FeedError> {
        let Some(open) = self.streams.get_mut(key).and_then(|s| s.open.take()) else {
            return Ok(());
        };
        let Open {
            mut seg, path, enc, ..
        } = open;
        let file = enc.finish()?;
        file.sync_all()?;
        seg.bytes = file.metadata()?.len();
        drop(file);
        tracing::debug!(file = %path.display(), events = seg.events, "recording file closed");
        self.append_index(&IndexLine::Segment(seg.clone()))?;
        self.segments.insert(seg.file.clone(), seg);
        Ok(())
    }

    fn start(&mut self, key: &Option<String>, bucket_ms: u64) -> Result<Open, FeedError> {
        let rel = rel_path(key.as_deref(), bucket_ms);
        let path = self.cfg.dir.join(&rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // A restart within the period continues the same file with a new gzip member.
        let seg = if path.try_exists()? {
            let span = self.cfg.rollover_ms;
            let (seg, torn) =
                scan_file(&self.cfg.dir, &rel, key.as_deref(), bucket_ms, span, true)?;
            if seg.events == 0 && torn {
                // A crash right after the file was created leaves only the 10-byte gzip
                // header; that is cleared. Anything else is not the recorder's to overwrite.
                let mut head = [0u8; 2];
                let ours = fs::metadata(&path)?.len() == 10
                    && File::open(&path)?.read_exact(&mut head).is_ok()
                    && head == [0x1f, 0x8b];
                if !ours {
                    return Err(bad(format!(
                        "{} exists and is not a readable recording file; move it away to record this period",
                        path.display()
                    )));
                }
                OpenOptions::new().write(true).open(&path)?.set_len(0)?;
            }
            Segment {
                recovered: false,
                ..seg
            }
        } else {
            Segment {
                file: rel,
                coin: key.clone(),
                bucket_ms,
                span_ms: self.cfg.rollover_ms,
                ..Segment::default()
            }
        };
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Open {
            seg,
            path,
            enc: GzEncoder::new(file, Compression::default()),
            unflushed: false,
        })
    }

    fn write(&mut self, key: &Option<String>, row: &Row) -> Result<(), FeedError> {
        self.line.clear();
        serde_json::to_writer(&mut self.line, row).map_err(|e| bad(e.to_string()))?;
        let Some(open) = self.streams.get_mut(key).and_then(|s| s.open.as_mut()) else {
            return Err(bad("no open recording file"));
        };
        open.seg.note(&row.event, self.line.len());
        open.enc.write_all(&self.line)?;
        open.enc.write_all(b"\n")?;
        open.unflushed = true;
        Ok(())
    }

    /// Stores one event. The feed has already turned disconnects, missed trades and resyncs
    /// into `Gap` events, and they are stored like any other. `Meta` is not stored: a replay
    /// takes metadata from the `info` directory.
    pub fn push(&mut self, event: MarketEvent, cache: &MarketCache) -> Result<(), FeedError> {
        if matches!(event, MarketEvent::Meta { .. }) {
            return Ok(());
        }
        let key = event.coin().map(str::to_owned);
        let time = event.time_ms();
        let bucket = time - time % self.cfg.rollover_ms;
        self.newest_ms = self.newest_ms.max(time);
        let stream = self.streams.entry(key.clone()).or_default();
        // Time never reopens an earlier file: a late event goes into the current one.
        if stream
            .open
            .as_ref()
            .is_none_or(|o| bucket > o.seg.bucket_ms)
        {
            let resumed_from = stream.resumed_from.take();
            self.close(&key)?;
            let open = self.start(&key, bucket)?;
            self.streams.entry(key.clone()).or_default().open = Some(open);
            if let (Some(last), Some(coin)) = (resumed_from, &key) {
                self.seq += 1;
                let gap = Row {
                    n: self.seq,
                    event: MarketEvent::Gap {
                        coin: Some(coin.clone()),
                        time_ms: time,
                        reason: format!(
                            "recorder restarted: nothing recorded between {} and {}",
                            iso(last),
                            iso(time)
                        ),
                    },
                    trade: None,
                    context: None,
                };
                self.write(&key, &gap)?;
            }
            self.retain()?;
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
        self.seq += 1;
        let row = Row {
            n: self.seq,
            event,
            trade,
            context,
        };
        self.write(&key, &row)?;
        if self.flushed.elapsed() >= self.cfg.flush_every {
            self.flush()?;
        }
        Ok(())
    }

    /// Sync-flushes every open file, so what was pushed so far survives a crash of the process.
    pub fn flush(&mut self) -> Result<(), FeedError> {
        for open in self.streams.values_mut().filter_map(|s| s.open.as_mut()) {
            if std::mem::take(&mut open.unflushed) {
                open.enc.flush()?;
            }
        }
        self.flushed = Instant::now();
        Ok(())
    }

    /// Finishes every open file, syncs it and indexes it.
    pub fn finish(mut self) -> Result<(), FeedError> {
        let keys: Vec<Option<String>> = self.streams.keys().cloned().collect();
        for key in keys {
            self.close(&key)?;
        }
        Ok(())
    }

    /// Removes a file this recorder wrote. `false` when the path is not what the recorder
    /// would have written there (then nothing is touched).
    fn remove_owned(&self, rel: &str) -> Result<bool, FeedError> {
        if owned_path(rel).is_none() {
            return Ok(false);
        }
        // Every directory on the way must be a real directory, and the file a real file: a
        // symlink could point outside the recording.
        let mut at = self.cfg.dir.clone();
        let mut parts: Vec<&str> = rel.split('/').collect();
        let name = parts.pop().unwrap_or_default();
        for part in parts {
            at.push(part);
            match fs::symlink_metadata(&at) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e.into()),
            }
        }
        at.push(name);
        match fs::symlink_metadata(&at) {
            Ok(m) if m.is_file() => fs::remove_file(&at)?,
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(true)
    }

    /// Applies the retention limits to closed, indexed files, oldest first.
    fn retain(&mut self) -> Result<(), FeedError> {
        let Retention {
            max_age_ms,
            max_bytes,
        } = self.cfg.retention;
        if max_age_ms.is_none() && max_bytes.is_none() {
            return Ok(());
        }
        let open: Vec<(String, u64)> = self
            .streams
            .values()
            .filter_map(|s| s.open.as_ref())
            .map(|o| {
                let size = fs::metadata(&o.path).map(|m| m.len()).unwrap_or(0);
                (o.seg.file.clone(), size)
            })
            .collect();
        let mut closed: Vec<&Segment> = self
            .segments
            .values()
            .filter(|s| !open.iter().any(|(f, _)| *f == s.file))
            .collect();
        closed.sort_by(|a, b| (a.bucket_ms, &a.file).cmp(&(b.bucket_ms, &b.file)));
        let mut total: u64 =
            closed.iter().map(|s| s.bytes).sum::<u64>() + open.iter().map(|(_, n)| n).sum::<u64>();
        let mut victims: Vec<(String, &'static str)> = Vec::new();
        for seg in closed {
            let old =
                max_age_ms.is_some_and(|age| seg.last_ms.saturating_add(age) < self.newest_ms);
            let big = max_bytes.is_some_and(|cap| total > cap);
            if old || big {
                total -= seg.bytes;
                victims.push((seg.file.clone(), if old { "age" } else { "size" }));
            }
        }
        for (file, reason) in victims {
            if self.remove_owned(&file)? {
                tracing::info!(%file, reason, "retention removed a recording file");
                self.append_index(&IndexLine::Removed {
                    removed: file.clone(),
                    at_ms: crate::live::now_ms(),
                    reason: reason.into(),
                })?;
                self.segments.remove(&file);
                self.removed.push(file);
            } else {
                tracing::warn!(%file, "retention left a file alone: it is not where the recorder writes");
            }
        }
        Ok(())
    }
}

/// Writes the feed's events into `writer` until `stop` resolves, then shuts the feed down and
/// stores what it still held. The caller finishes the writer. Fails with [`FeedError::Closed`]
/// when the feed ends on its own.
pub async fn record(
    feed: &FeedHandle,
    events: &mut mpsc::Receiver<MarketEvent>,
    writer: &mut ArchiveWriter,
    stop: impl Future<Output = ()>,
) -> Result<(), FeedError> {
    tokio::pin!(stop);
    let mut flush = tokio::time::interval(writer.cfg.flush_every.max(Duration::from_millis(10)));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = flush.tick() => writer.flush()?,
            event = events.recv() => match event {
                Some(event) => writer.push(event, feed.cache())?,
                None => return Err(FeedError::Closed),
            },
        }
    }
    // Drain while shutting down so a full event channel cannot block the feed.
    let shutdown = feed.shutdown();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            event = events.recv() => match event {
                Some(event) => writer.push(event, feed.cache())?,
                None => break,
            },
        }
    }
    // The stream closes once the feed has stopped; the limit only guards against a sender
    // that outlives it.
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
        writer.push(event, feed.cache())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Reading.

struct Cursor {
    dir: PathBuf,
    coin: Option<String>,
    files: VecDeque<Found>,
    lines: Option<(SegmentLines, Found)>,
    head: Option<Row>,
    last_ms: Option<u64>,
}

impl Cursor {
    /// Makes `head` the stream's next row inside the window, if there is one.
    fn fill(&mut self, from: u64, until: u64) -> Result<(), FeedError> {
        while self.head.is_none() {
            if self.lines.is_none() {
                let Some(found) = self.files.pop_front() else {
                    return Ok(());
                };
                let lines = SegmentLines::open(&self.dir.join(&found.rel))?;
                self.lines = Some((lines, found));
            }
            let Some((lines, found)) = self.lines.as_mut() else {
                return Ok(());
            };
            if !lines.advance() {
                if lines.truncated {
                    // A crash, or the file is still being written.
                    let time = self.last_ms.map_or(found.bucket_ms.max(from), |t| t + 1);
                    if time < until {
                        self.last_ms = Some(time);
                        self.head = Some(Row {
                            n: 0,
                            event: MarketEvent::Gap {
                                coin: self.coin.clone(),
                                time_ms: time,
                                reason: format!("recording file {} ends unfinished", found.rel),
                            },
                            trade: None,
                            context: None,
                        });
                    }
                }
                self.lines = None;
                continue;
            }
            if lines.buf.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let row: Row = serde_json::from_slice(&lines.buf)
                .map_err(|e| bad(format!("{}: archive row: {e}", found.rel)))?;
            let time = row.event.time_ms();
            if time < from {
                continue;
            }
            if time >= until {
                self.files.clear();
                self.lines = None;
                return Ok(());
            }
            self.last_ms = Some(time);
            self.head = Some(row);
        }
        Ok(())
    }
}

/// The events of a recording directory inside a time window, all coins merged in time order.
pub(crate) struct ArchiveReader {
    cursors: Vec<Cursor>,
    from: u64,
    until: u64,
    last: Option<u64>,
    silence_reported: Option<u64>,
    pub cache: MarketCache,
}

impl ArchiveReader {
    pub fn open(dir: &Path, from: u64, until: u64) -> Result<Self, FeedError> {
        if until <= from {
            return Err(bad("empty or reversed time range"));
        }
        let index = load_index(dir)?;
        let mut cursors = Vec::new();
        for ((kind, coin), files) in discover(dir)? {
            // A file covers from its own start to the next file's, whatever the period was.
            let mut picked = VecDeque::new();
            for (i, f) in files.iter().enumerate() {
                let next = files.get(i + 1).map(|n| n.bucket_ms);
                // The index says where a closed file ends. The newest file may have grown
                // since its line was written (a restart continues it), so it is always read.
                let ended = next.is_some() && index.get(&f.rel).is_some_and(|s| s.last_ms < from);
                if f.bucket_ms < until && next.unwrap_or(u64::MAX) > from && !ended {
                    picked.push_back(f.clone());
                }
            }
            if !picked.is_empty() {
                cursors.push(Cursor {
                    dir: dir.to_owned(),
                    coin: (kind == 2).then_some(coin),
                    files: picked,
                    lines: None,
                    head: None,
                    last_ms: None,
                });
            }
        }
        Ok(Self {
            cursors,
            from,
            until,
            last: None,
            silence_reported: None,
            cache: MarketCache::new(),
        })
    }

    fn read(&mut self) -> Result<Option<MarketEvent>, FeedError> {
        let mut best: Option<(u64, u64, usize)> = None;
        for (i, cursor) in self.cursors.iter_mut().enumerate() {
            cursor.fill(self.from, self.until)?;
            if let Some(row) = &cursor.head {
                let key = (row.event.time_ms(), row.n, i);
                if best.is_none_or(|b| key < b) {
                    best = Some(key);
                }
            }
        }
        let Some((time, _, i)) = best else {
            return Ok(None);
        };
        // Nothing at all for ten seconds is a missing file or a stopped recorder, not a quiet
        // market, and replays as a gap.
        if let Some(last) = self.last
            && time.saturating_sub(last) > SILENCE_MS
            && self.silence_reported != Some(last)
            && !matches!(
                self.cursors[i].head.as_ref().map(|r| &r.event),
                Some(MarketEvent::Gap { coin: None, .. })
            )
        {
            self.silence_reported = Some(last);
            return Ok(Some(MarketEvent::Gap {
                coin: None,
                time_ms: last + 1,
                reason: format!("nothing recorded between {} and {}", iso(last), iso(time)),
            }));
        }
        let Some(row) = self.cursors[i].head.take() else {
            return Ok(None);
        };
        self.last = Some(self.last.map_or(time, |l| l.max(time)));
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
        Ok(Some(row.event))
    }
}

impl Iterator for ArchiveReader {
    type Item = Result<MarketEvent, FeedError>;
    fn next(&mut self) -> Option<Self::Item> {
        self.read().transpose()
    }
}

// ---------------------------------------------------------------------------------------------
// Listing.

/// What a recording holds for one coin (or for `feed`).
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct StreamSummary {
    /// The coin; `feed` for events of no single coin; `<coin> (0.1.0 run)` for an old run
    /// directory.
    pub name: String,
    /// Files with at least one event.
    pub files: u64,
    /// Exchange time of the first event.
    pub first_ms: u64,
    /// Exchange time of the last event.
    pub last_ms: u64,
    /// Events in all files.
    pub events: u64,
    /// How many of them are trades.
    pub trades: u64,
    /// Recorded gaps plus stretches between files with nothing recorded.
    pub gap_count: u64,
    /// The first gaps of each file, as `(time, reason)`.
    pub gaps: Vec<(u64, String)>,
    /// Bytes of JSON lines before compression.
    pub raw_bytes: u64,
    /// Bytes on disk.
    pub bytes: u64,
    /// Files read directly because the index does not list them (being written, or left by a
    /// crash).
    pub unindexed: u64,
    /// How many of those end unfinished.
    pub unfinished: u64,
    /// Per-file figures, in time order.
    pub segments: Vec<Segment>,
}

/// What a recording directory holds.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Summary {
    /// `feed` first, then the coins by name.
    pub streams: Vec<StreamSummary>,
}

/// Reads the index, and the files it does not list, without changing anything.
pub fn summarize(dir: &Path) -> Result<Summary, FeedError> {
    if !dir.is_dir() {
        return Err(bad(format!("{} is not a directory", dir.display())));
    }
    let index = load_index(dir)?;
    let mut out = Summary::default();
    for ((kind, coin), files) in discover(dir)? {
        let mut s = StreamSummary {
            name: if kind == 1 { "feed".into() } else { coin },
            first_ms: u64::MAX,
            ..StreamSummary::default()
        };
        let coin = (kind == 2).then(|| s.name.clone());
        let last_file = files.last().map(|f| f.rel.clone());
        for f in files {
            // The newest file may have grown since it was indexed, so it is read.
            let indexed = index
                .get(&f.rel)
                .filter(|_| last_file.as_ref() != Some(&f.rel));
            let seg = match indexed {
                Some(seg) => seg.clone(),
                None => {
                    let (seg, torn) =
                        scan_file(dir, &f.rel, coin.as_deref(), f.bucket_ms, 0, false)?;
                    if !index.contains_key(&f.rel) {
                        s.unindexed += 1;
                    }
                    s.unfinished += u64::from(torn);
                    seg
                }
            };
            if seg.events == 0 {
                continue;
            }
            // (Not for `feed`: it is written only when no coin has anything to say.)
            if let Some(prev) = s.segments.last()
                && kind != 1
                && seg.first_ms.saturating_sub(prev.last_ms) > SILENCE_MS
                && seg.gaps.first().is_none_or(|g| g.0 != seg.first_ms)
            {
                s.gap_count += 1;
                s.gaps.push((
                    prev.last_ms + 1,
                    format!("nothing recorded until {}", iso(seg.first_ms)),
                ));
            }
            s.files += 1;
            s.first_ms = s.first_ms.min(seg.first_ms);
            s.last_ms = s.last_ms.max(seg.last_ms);
            s.events += seg.events;
            s.trades += seg.trades;
            s.gap_count += seg.gap_count;
            s.gaps.extend(seg.gaps.iter().cloned());
            s.raw_bytes += seg.raw_bytes;
            s.bytes += seg.bytes;
            s.segments.push(seg);
        }
        if kind == 0 {
            let coin = s.segments.iter().find_map(|g| g.coin.clone());
            s.name = format!("{} (0.1.0 run)", coin.unwrap_or_default())
                .trim()
                .to_owned();
        }
        if s.files > 0 {
            out.streams.push(s);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_round_trip_and_bad_ones_are_refused() {
        let t = 1_797_516_005_250; // 2026-12-17T14:00:05.250Z
        assert_eq!(iso(t), "2026-12-17T14:00:05.250Z");
        assert_eq!(stamp(t), "20261217T140005Z");
        for text in [
            "1797516005250",
            "2026-12-17T14:00:05.250Z",
            "2026-12-17 14:00:05.25",
        ] {
            assert_eq!(parse_time(text), Ok(t), "{text}");
        }
        assert_eq!(parse_time("20261217T140005Z"), Ok(t - 250));
        assert_eq!(parse_time("2026-12-17T14:00"), Ok(t - 5250));
        assert_eq!(parse_time("2026-12-17"), Ok(t - 5250 - 14 * HOUR));
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Ok(0));
        assert_eq!(
            iso(parse_time("2028-02-29").unwrap()),
            "2028-02-29T00:00:00Z"
        );
        for text in [
            "",
            "yesterday",
            "2026-02-30",
            "2026-13-01",
            "2026-12-17T24:00",
            "2026-12-17T14",
            "2026-12-17T14:00:00+01:00",
            "2026-12-17T14:00:00.",
            "2026-1-1",
        ] {
            assert!(parse_time(text).is_err(), "{text}");
        }
    }

    #[test]
    fn coin_names_map_to_distinct_directories_and_back() {
        for (coin, dir) in [
            ("BTC", "BTC"),
            ("xyz:XYZ100", "xyz%3AXYZ100"),
            ("@107", "%40107"),
            ("PURR/USDC", "PURR%2FUSDC"),
            ("..", "%2E%2E"),
            ("a_b", "a_b"),
        ] {
            assert_eq!(coin_dir(coin), dir);
            assert_eq!(coin_from_dir(dir).as_deref(), Some(coin));
        }
        assert_eq!(coin_from_dir("xyz:XYZ100"), None);
        assert_eq!(coin_from_dir("%zz"), None);
        assert_eq!(
            owned_path("coins/xyz%3AXYZ100/20261217T140000Z.events.jsonl.gz"),
            Some((Some("xyz:XYZ100".into()), 1_797_516_000_000))
        );
        assert_eq!(
            owned_path("feed/20261217T140000Z.events.jsonl.gz"),
            Some((None, 1_797_516_000_000))
        );
        for rel in [
            "coins/../20261217T140000Z.events.jsonl.gz",
            "../feed/20261217T140000Z.events.jsonl.gz",
            "feed/notes.txt",
            "info/meta.response.json",
            "000000499310.events.jsonl.gz",
            "/etc/passwd",
        ] {
            assert_eq!(owned_path(rel), None, "{rel}");
        }
    }
}
