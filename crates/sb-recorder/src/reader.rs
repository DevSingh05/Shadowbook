//! Reading a session: index, iterate, seek, and the state at a moment.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use sb_core::Level;
use sb_core::{Px, Usd};
use sb_engine::{Engine, Fill, Order, PositionView};
use serde::Serialize;

use crate::format::{Annotation, AnnotationRec, LinkRec, Peek, StateRec, Step, StepRec};
use crate::{Error, io_err, segment_name};

/// Where a checkpoint sits on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointRef {
    /// Steps applied before it.
    pub seq: u64,
    /// Engine time.
    pub time_ms: u64,
    segment: usize,
    offset: u64,
    line: u64,
}

/// One line's location, for error messages and divergence reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    /// Segment file.
    pub path: PathBuf,
    /// 1-based line number.
    pub line: u64,
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.path.display(), self.line)
    }
}

/// A recorded session, opened for reading. Opening scans every line once to index
/// checkpoints and collect annotations; steps are parsed only when iterated or replayed.
#[derive(Debug)]
pub struct Session {
    dir: PathBuf,
    id: String,
    segments: Vec<PathBuf>,
    /// Bytes of each segment that hold whole lines (a torn last line is past this).
    valid_len: Vec<u64>,
    checkpoints: Vec<CheckpointRef>,
    annotations: Vec<Annotation>,
    /// Position of each annotation in `annotations`, by id.
    annotation_index: HashMap<String, usize>,
    steps: u64,
    first_time_ms: u64,
    last_time_ms: u64,
    end: Option<CheckpointRef>,
    warnings: Vec<String>,
}

/// One record of the log, in order.
#[derive(Clone, Debug)]
pub enum Entry {
    /// An engine input and its effects.
    Step(Step),
    /// The full engine state after step `seq`, as raw JSON text.
    Checkpoint {
        /// Steps applied before it.
        seq: u64,
        /// The serialized engine, byte for byte as recorded.
        engine: String,
        /// Where it is.
        at: Location,
    },
    /// The final state of a cleanly closed session.
    End {
        /// Steps applied before it.
        seq: u64,
        /// The serialized engine, byte for byte as recorded.
        engine: String,
        /// Where it is.
        at: Location,
    },
    /// An annotation (links are already folded in).
    Annotation(Annotation),
}

impl Session {
    /// Opens the session directory `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let dir = dir.as_ref().to_path_buf();
        let mut segments = Vec::new();
        while dir.join(segment_name(segments.len() as u32)).is_file() {
            segments.push(dir.join(segment_name(segments.len() as u32)));
        }
        if segments.is_empty() {
            return Err(Error::Format(format!(
                "{} holds no recording ({} is missing)",
                dir.display(),
                segment_name(0)
            )));
        }
        let id = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut s = Self {
            dir,
            id,
            valid_len: Vec::new(),
            checkpoints: Vec::new(),
            annotations: Vec::new(),
            annotation_index: HashMap::new(),
            steps: 0,
            first_time_ms: 0,
            last_time_ms: 0,
            end: None,
            warnings: Vec::new(),
            segments,
        };
        let mut links: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let last_segment = s.segments.len() - 1;
        for (i, path) in s.segments.clone().iter().enumerate() {
            let mut reader = BufReader::new(File::open(path).map_err(io_err(path))?);
            let mut offset = 0u64;
            let mut line_no = 0u64;
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf).map_err(io_err(path))?;
                if n == 0 {
                    break;
                }
                line_no += 1;
                let at = Location {
                    path: path.clone(),
                    line: line_no,
                };
                let complete = buf.last() == Some(&b'\n');
                let peek = if complete {
                    serde_json::from_slice::<Peek>(&buf).ok()
                } else {
                    None
                };
                let Some(peek) = peek else {
                    // Only the very end of the last segment may be torn by a crash.
                    let at_end = reader.fill_buf().map_err(io_err(path))?.is_empty();
                    if i == last_segment && at_end {
                        s.warnings.push(format!(
                            "{at}: ignored a truncated last record ({n} bytes); the recorder stopped mid-write"
                        ));
                        tracing::warn!(%at, "ignoring a truncated last record");
                        break;
                    }
                    return Err(Error::Format(format!("{at}: unreadable record")));
                };
                let here = CheckpointRef {
                    seq: peek.seq,
                    time_ms: peek.time_ms.unwrap_or(0),
                    segment: i,
                    offset,
                    line: line_no,
                };
                match peek.k.as_str() {
                    "header" => {}
                    "checkpoint" => {
                        if s.checkpoints.is_empty() {
                            s.first_time_ms = here.time_ms;
                            s.last_time_ms = here.time_ms;
                        }
                        s.checkpoints.push(here);
                    }
                    "end" => s.end = Some(here),
                    "step" => {
                        s.steps = peek.seq;
                        s.last_time_ms = here.time_ms;
                    }
                    "annotation" => {
                        let rec: AnnotationRec = serde_json::from_slice(&buf)
                            .map_err(|e| Error::Format(format!("{at}: {e}")))?;
                        s.annotations.push(rec.annotation);
                    }
                    "link" => {
                        let rec: LinkRec = serde_json::from_slice(&buf)
                            .map_err(|e| Error::Format(format!("{at}: {e}")))?;
                        links.entry(rec.annotation).or_default().push(rec.oid);
                    }
                    other => {
                        s.warnings
                            .push(format!("{at}: skipped a record of unknown kind {other:?}"));
                    }
                }
                offset += n as u64;
            }
            s.valid_len.push(offset);
        }
        if s.checkpoints.is_empty() {
            return Err(Error::Format(format!(
                "{}: no starting state recorded",
                s.dir.display()
            )));
        }
        for (i, a) in s.annotations.iter_mut().enumerate() {
            if let Some(oids) = links.remove(&a.id) {
                a.linked_oids = oids;
            }
            s.annotation_index.insert(a.id.clone(), i);
        }
        Ok(s)
    }

    /// The session's name (its directory name).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The session's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Number of steps recorded.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Engine time of the starting state.
    pub fn first_time_ms(&self) -> u64 {
        self.first_time_ms
    }

    /// Engine time after the last recorded step.
    pub fn last_time_ms(&self) -> u64 {
        self.last_time_ms
    }

    /// True when the session was closed cleanly and holds its final state.
    pub fn is_closed(&self) -> bool {
        self.end.is_some()
    }

    /// The checkpoints, in order. The first is the starting state.
    pub fn checkpoints(&self) -> &[CheckpointRef] {
        &self.checkpoints
    }

    /// Every annotation, in recorded order, with the orders each was linked to.
    pub fn annotations(&self) -> &[Annotation] {
        &self.annotations
    }

    /// Annotations whose time is in `from_ms..=to_ms`.
    pub fn annotations_between(&self, from_ms: u64, to_ms: u64) -> Vec<&Annotation> {
        self.annotations
            .iter()
            .filter(|a| (from_ms..=to_ms).contains(&a.time_ms))
            .collect()
    }

    /// What opening noticed: a torn last record, unknown record kinds.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Every record from the start, in order.
    pub fn entries(&self) -> Entries<'_> {
        self.entries_from(&self.checkpoints[0])
    }

    /// Every step, in order.
    pub fn steps_iter(&self) -> impl Iterator<Item = Result<Step, Error>> + '_ {
        self.entries().filter_map(|e| match e {
            Ok(Entry::Step(s)) => Some(Ok(s)),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
    }

    /// Steps whose resulting engine time is in `from_ms..=to_ms`, starting from the nearest
    /// checkpoint before `from_ms`.
    pub fn steps_between(
        &self,
        from_ms: u64,
        to_ms: u64,
    ) -> impl Iterator<Item = Result<Step, Error>> + '_ {
        self.entries_from(self.checkpoint_before(from_ms))
            .filter_map(move |e| match e {
                Ok(Entry::Step(s)) if s.time_ms < from_ms => None,
                Ok(Entry::Step(s)) => Some(Ok(s)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .take_while(move |s| s.as_ref().map_or(true, |s| s.time_ms <= to_ms))
    }

    /// Records starting at checkpoint `from` (included).
    pub fn entries_from(&self, from: &CheckpointRef) -> Entries<'_> {
        Entries {
            session: self,
            segment: from.segment,
            offset: from.offset,
            line: from.line.saturating_sub(1),
            reader: None,
            buf: Vec::new(),
        }
    }

    /// The last checkpoint at or before `time_ms` (the starting state when none is).
    pub fn checkpoint_before(&self, time_ms: u64) -> &CheckpointRef {
        let i = self.checkpoints.partition_point(|c| c.time_ms <= time_ms);
        &self.checkpoints[i.saturating_sub(1)]
    }

    /// The engine at a checkpoint.
    pub fn engine_at_checkpoint(&self, c: &CheckpointRef) -> Result<Engine, Error> {
        match self.entries_from(c).next() {
            Some(Ok(Entry::Checkpoint { engine, .. })) => Ok(serde_json::from_str(&engine)?),
            Some(Err(e)) => Err(e),
            _ => Err(Error::Format("checkpoint index is stale".to_string())),
        }
    }

    /// The engine after every step whose resulting time is at or before `time_ms`. Starts from
    /// the nearest checkpoint, so the cost is bounded by the checkpoint interval.
    pub fn engine_at(&self, time_ms: u64) -> Result<Engine, Error> {
        let from = self.checkpoint_before(time_ms);
        let mut engine = self.engine_at_checkpoint(from)?;
        for entry in self.entries_from(from).skip(1) {
            match entry? {
                Entry::Step(s) if s.time_ms > time_ms => break,
                Entry::Step(s) => {
                    s.input.apply(&mut engine);
                }
                _ => {}
            }
        }
        Ok(engine)
    }

    /// The engine after step `seq` (0 is the starting state).
    pub fn engine_after_step(&self, seq: u64) -> Result<Engine, Error> {
        let i = self.checkpoints.partition_point(|c| c.seq <= seq);
        let from = &self.checkpoints[i.saturating_sub(1)];
        let mut engine = self.engine_at_checkpoint(from)?;
        for entry in self.entries_from(from).skip(1) {
            match entry? {
                Entry::Step(s) if s.seq > seq => break,
                Entry::Step(s) => {
                    s.input.apply(&mut engine);
                }
                _ => {}
            }
        }
        Ok(engine)
    }

    /// Everything the telemetry view needs at `time_ms`.
    pub fn state_at(&self, time_ms: u64) -> Result<StateAt, Error> {
        let engine = self.engine_at(time_ms)?;
        let annotations = self
            .annotations
            .iter()
            .filter(|a| a.time_ms <= time_ms)
            .cloned()
            .collect();
        Ok(StateAt {
            time_ms,
            engine,
            annotations,
        })
    }
}

/// Iterator over a session's records. See [`Session::entries`].
pub struct Entries<'a> {
    session: &'a Session,
    segment: usize,
    offset: u64,
    /// Line number of the last line read.
    line: u64,
    reader: Option<BufReader<File>>,
    buf: Vec<u8>,
}

impl Entries<'_> {
    fn next_line(&mut self) -> Result<Option<Location>, Error> {
        loop {
            if self.segment >= self.session.segments.len() {
                return Ok(None);
            }
            let path = &self.session.segments[self.segment];
            if self.reader.is_none() {
                let mut file = File::open(path).map_err(io_err(path))?;
                file.seek(SeekFrom::Start(self.offset))
                    .map_err(io_err(path))?;
                self.reader = Some(BufReader::new(file));
            }
            if self.offset >= self.session.valid_len[self.segment] {
                self.segment += 1;
                self.offset = 0;
                self.line = 0;
                self.reader = None;
                continue;
            }
            let reader = self.reader.as_mut().expect("opened above");
            self.buf.clear();
            let n = reader
                .read_until(b'\n', &mut self.buf)
                .map_err(io_err(path))?;
            self.offset += n as u64;
            self.line += 1;
            return Ok(Some(Location {
                path: path.clone(),
                line: self.line,
            }));
        }
    }
}

impl Iterator for Entries<'_> {
    type Item = Result<Entry, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let at = match self.next_line() {
                Ok(Some(at)) => at,
                Ok(None) => return None,
                Err(e) => return Some(Err(e)),
            };
            let parse = || -> Result<Option<Entry>, Error> {
                let bad = |e: serde_json::Error| Error::Format(format!("{at}: {e}"));
                let peek: Peek = serde_json::from_slice(&self.buf).map_err(bad)?;
                Ok(match peek.k.as_str() {
                    "step" => {
                        let r: StepRec = serde_json::from_slice(&self.buf).map_err(bad)?;
                        Some(Entry::Step(Step {
                            seq: r.seq,
                            time_ms: r.time_ms,
                            input: r.input,
                            effects: r.effects,
                        }))
                    }
                    "checkpoint" | "end" => {
                        let r: StateRec<'_> = serde_json::from_slice(&self.buf).map_err(bad)?;
                        let engine = r.engine.get().to_string();
                        let _ = r.time_ms;
                        Some(if peek.k == "end" {
                            Entry::End {
                                seq: r.seq,
                                engine,
                                at: at.clone(),
                            }
                        } else {
                            Entry::Checkpoint {
                                seq: r.seq,
                                engine,
                                at: at.clone(),
                            }
                        })
                    }
                    "annotation" => {
                        let r: AnnotationRec = serde_json::from_slice(&self.buf).map_err(bad)?;
                        // By index: a linear search per record made iterating a session with
                        // many notes quadratic.
                        let full = self
                            .session
                            .annotation_index
                            .get(&r.annotation.id)
                            .map(|&i| self.session.annotations[i].clone())
                            .unwrap_or(r.annotation);
                        Some(Entry::Annotation(full))
                    }
                    _ => None,
                })
            };
            match parse() {
                Ok(Some(e)) => return Some(Ok(e)),
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

// --- the state at a moment ----------------------------------------------------------------------

/// The engine at a moment, with views shaped for a telemetry display.
#[derive(Clone, Debug)]
pub struct StateAt {
    /// The moment asked for.
    pub time_ms: u64,
    /// The engine after every step up to it.
    pub engine: Engine,
    /// Annotations at or before it, oldest first.
    pub annotations: Vec<Annotation>,
}

/// One account at a moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AccountState {
    /// Address.
    pub address: String,
    /// Account value: cash plus unrealized PnL at the mark.
    pub equity: Usd,
    /// Net USDC cash (`totalRawUsd`).
    pub cash: Usd,
    /// What could be withdrawn.
    pub withdrawable: Usd,
    /// Margin in use.
    pub margin_used: Usd,
    /// Open positions.
    pub positions: Vec<PositionView>,
    /// Open orders, by order id.
    pub open_orders: Vec<Order>,
}

/// The mirrored book of one coin at a moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BookState {
    /// Coin.
    pub coin: String,
    /// Bids, best first.
    pub bids: Vec<Level>,
    /// Asks, best first.
    pub asks: Vec<Level>,
    /// Time of the last full book.
    pub book_time: u64,
    /// Mid price.
    pub mid: Option<Px>,
    /// Mark price.
    pub mark_px: Option<Px>,
    /// Oracle price.
    pub oracle_px: Option<Px>,
    /// Last trade price.
    pub last_trade_px: Option<Px>,
}

impl StateAt {
    /// Every account, in address order.
    pub fn accounts(&self) -> Vec<AccountState> {
        self.engine
            .account_addresses()
            .into_iter()
            .filter_map(|a| self.account(a))
            .collect()
    }

    /// One account, if it existed at this moment.
    pub fn account(&self, address: &str) -> Option<AccountState> {
        let address = address.to_ascii_lowercase();
        if !self.engine.has_account(&address) {
            return None;
        }
        let ch = self.engine.clearinghouse_state(&address);
        Some(AccountState {
            equity: ch.margin_summary.account_value,
            cash: ch.margin_summary.total_raw_usd,
            withdrawable: ch.withdrawable,
            margin_used: ch.margin_summary.total_margin_used,
            positions: ch.asset_positions,
            open_orders: self.engine.open_orders(&address),
            address,
        })
    }

    /// The newest `limit` fills of an account, newest first.
    pub fn recent_fills(&self, address: &str, limit: usize) -> Vec<Fill> {
        self.engine.fills(&address.to_ascii_lowercase(), limit)
    }

    /// The mirrored book of `coin`.
    pub fn book(&self, coin: &str) -> Option<BookState> {
        let m = self.engine.market(coin)?;
        Some(BookState {
            coin: coin.to_string(),
            bids: m.bids.clone(),
            asks: m.asks.clone(),
            book_time: m.book_time,
            mid: m.mid(),
            mark_px: m.mark_px,
            oracle_px: m.oracle_px,
            last_trade_px: m.last_trade_px,
        })
    }

    /// Annotations of one address (as named, or the account it resolved to).
    pub fn annotations_of(&self, address: &str) -> Vec<&Annotation> {
        let address = address.to_ascii_lowercase();
        self.annotations
            .iter()
            .filter(|a| a.user == address || a.account.as_deref() == Some(&address))
            .collect()
    }
}
