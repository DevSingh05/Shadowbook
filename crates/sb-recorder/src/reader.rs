//! Reading a session: index, iterate, seek, and the state at a moment.
//!
//! The state at a moment ([`StateAt`]) remembers where in the log it is, so moving it forward
//! ([`Session::advance`]) applies only the steps in between instead of rebuilding from a
//! checkpoint, and a session that is still being written can be re-indexed in place
//! ([`Session::refresh`]) without reading what was already read.

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use sb_core::Level;
use sb_core::{Px, Usd};
use sb_engine::{Engine, Fill, Order, PositionView};
use serde::Serialize;

use crate::format::{Annotation, AnnotationRec, LinkRec, Peek, StateRec, Step, StepRec};
use crate::{Error, open_segment_at, segment_name, segment_path};

/// Moving a state forward past a checkpoint this many steps ahead rebuilds from the checkpoint
/// instead of applying every step in between.
const JUMP_STEPS: u64 = 5_000;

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
    /// The file of each segment as last seen (plain or gzipped), for locations.
    paths: Vec<PathBuf>,
    /// Bytes of each segment (uncompressed) that hold whole lines (a torn last line is past
    /// this).
    valid_len: Vec<u64>,
    /// Whole lines of each segment.
    lines: Vec<u64>,
    checkpoints: Vec<CheckpointRef>,
    annotations: Vec<Annotation>,
    /// Position of each annotation in `annotations`, by id.
    annotation_index: HashMap<String, usize>,
    /// Links read before their annotation (not written that way, but tolerated).
    early_links: BTreeMap<String, Vec<u64>>,
    steps: u64,
    first_time_ms: u64,
    last_time_ms: u64,
    end: Option<CheckpointRef>,
    warnings: Vec<String>,
    /// The last warning is about a torn last line, which a refresh may find complete.
    torn_warning: bool,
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

/// A read position in a session's segments.
pub(crate) struct Pos {
    segment: usize,
    offset: u64,
    /// Line number of the last line read.
    line: u64,
    reader: Option<Box<dyn BufRead + Send>>,
}

impl Clone for Pos {
    /// The copy reopens its file when first read.
    fn clone(&self) -> Self {
        Pos {
            segment: self.segment,
            offset: self.offset,
            line: self.line,
            reader: None,
        }
    }
}

impl std::fmt::Debug for Pos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pos")
            .field("segment", &self.segment)
            .field("offset", &self.offset)
            .field("line", &self.line)
            .finish_non_exhaustive()
    }
}

/// Where a [`StateAt`] is in the log: the read position after the last step applied, the next
/// step if it was already read, and the last applied step's number and time.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tail {
    pos: Option<Pos>,
    peeked: Option<Step>,
    seq: u64,
    last_ms: u64,
}

impl Session {
    /// Opens the session directory `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let dir = dir.as_ref().to_path_buf();
        if segment_path(&dir, 0).is_none() {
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
            paths: Vec::new(),
            valid_len: Vec::new(),
            lines: Vec::new(),
            checkpoints: Vec::new(),
            annotations: Vec::new(),
            annotation_index: HashMap::new(),
            early_links: BTreeMap::new(),
            steps: 0,
            first_time_ms: 0,
            last_time_ms: 0,
            end: None,
            warnings: Vec::new(),
            torn_warning: false,
        };
        let mut i = 0usize;
        while segment_path(&s.dir, i as u32).is_some() {
            s.scan(i, 0, 0)?;
            i += 1;
        }
        if s.checkpoints.is_empty() {
            return Err(Error::Format(format!(
                "{}: no starting state recorded",
                s.dir.display()
            )));
        }
        Ok(s)
    }

    /// Reads what was written since the session was opened or last refreshed (a session that
    /// is still being recorded), continuing where the index stopped. Returns true when
    /// anything new was found. States from [`Session::state_at`] stay valid and can be moved
    /// forward into the new part.
    pub fn refresh(&mut self) -> Result<bool, Error> {
        if self.torn_warning {
            self.warnings.pop();
            self.torn_warning = false;
        }
        let before: u64 = self.valid_len.iter().sum();
        let segments_before = self.valid_len.len();
        let last = segments_before - 1;
        self.scan(last, self.valid_len[last], self.lines[last])?;
        let mut i = segments_before;
        while segment_path(&self.dir, i as u32).is_some() {
            self.scan(i, 0, 0)?;
            i += 1;
        }
        Ok(self.valid_len.len() != segments_before || self.valid_len.iter().sum::<u64>() != before)
    }

    /// Indexes segment `i` from uncompressed byte `offset` (line `line` already read).
    fn scan(&mut self, i: usize, mut offset: u64, mut line_no: u64) -> Result<(), Error> {
        // Only the segment being written may end in a torn line, and it is the last one: a
        // segment is complete once the next exists.
        let is_last = segment_path(&self.dir, i as u32 + 1).is_none();
        let path = segment_path(&self.dir, i as u32).ok_or_else(|| {
            Error::Format(format!("{}: segment {i} vanished", self.dir.display()))
        })?;
        if i < self.paths.len() {
            self.paths[i] = path.clone();
        } else {
            self.paths.push(path.clone());
            self.valid_len.push(0);
            self.lines.push(0);
        }
        let mut reader = open_segment_at(&self.dir, i as u32, offset)?;
        let mut buf = Vec::new();
        let io = |e| crate::io_err(&path)(e);
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf).map_err(io)?;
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
                let at_end = reader.fill_buf().map_err(io)?.is_empty();
                if is_last && at_end {
                    self.warnings.push(format!(
                        "{at}: ignored a truncated last record ({n} bytes); the recorder stopped mid-write"
                    ));
                    self.torn_warning = true;
                    tracing::debug!(%at, "ignoring a truncated last record");
                    line_no -= 1;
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
                    if self.checkpoints.is_empty() {
                        self.first_time_ms = here.time_ms;
                        self.last_time_ms = here.time_ms;
                    }
                    // A segment's first checkpoint repeats the state at a rotation.
                    self.checkpoints.push(here);
                }
                "end" => self.end = Some(here),
                "step" => {
                    self.steps = peek.seq;
                    self.last_time_ms = here.time_ms;
                }
                "annotation" => {
                    let rec: AnnotationRec = serde_json::from_slice(&buf)
                        .map_err(|e| Error::Format(format!("{at}: {e}")))?;
                    let mut a = rec.annotation;
                    if let Some(oids) = self.early_links.remove(&a.id) {
                        a.linked_oids.extend(oids);
                    }
                    self.annotation_index
                        .insert(a.id.clone(), self.annotations.len());
                    self.annotations.push(a);
                }
                "link" => {
                    let rec: LinkRec = serde_json::from_slice(&buf)
                        .map_err(|e| Error::Format(format!("{at}: {e}")))?;
                    match self.annotation_index.get(&rec.annotation) {
                        Some(&k) => {
                            let a = &mut self.annotations[k];
                            a.linked_oids.push(rec.oid);
                            if a.account.is_none() {
                                a.account = rec.account;
                            }
                        }
                        None => self
                            .early_links
                            .entry(rec.annotation)
                            .or_default()
                            .push(rec.oid),
                    }
                }
                other => {
                    self.warnings
                        .push(format!("{at}: skipped a record of unknown kind {other:?}"));
                }
            }
            offset += n as u64;
        }
        self.valid_len[i] = offset;
        self.lines[i] = line_no;
        Ok(())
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

    fn pos_at(from: &CheckpointRef) -> Pos {
        Pos {
            segment: from.segment,
            offset: from.offset,
            line: from.line.saturating_sub(1),
            reader: None,
        }
    }

    /// Records starting at checkpoint `from` (included).
    pub fn entries_from(&self, from: &CheckpointRef) -> Entries<'_> {
        Entries {
            session: self,
            pos: Self::pos_at(from),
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

    /// The engine at checkpoint `from`, moved forward up to the first step `stop` refuses.
    fn engine_from(
        &self,
        from: &CheckpointRef,
        stop: impl Fn(&Step) -> bool,
    ) -> Result<(Engine, Tail), Error> {
        let mut pos = Self::pos_at(from);
        let mut buf = Vec::new();
        let mut engine: Engine = match self.next_entry(&mut pos, &mut buf) {
            Some(Ok(Entry::Checkpoint { engine, .. })) => serde_json::from_str(&engine)?,
            Some(Err(e)) => return Err(e),
            _ => return Err(Error::Format("checkpoint index is stale".to_string())),
        };
        let mut tail = Tail {
            pos: Some(pos),
            peeked: None,
            seq: from.seq,
            last_ms: from.time_ms,
        };
        self.run(&mut engine, &mut tail, stop, |_, _| {})?;
        Ok((engine, tail))
    }

    /// Applies the steps after `tail` to `engine` until `stop` refuses one (kept for next
    /// time) or the log ends, calling `each` after every applied step.
    fn run(
        &self,
        engine: &mut Engine,
        tail: &mut Tail,
        stop: impl Fn(&Step) -> bool,
        mut each: impl FnMut(&Step, &Engine),
    ) -> Result<(), Error> {
        let Some(pos) = tail.pos.as_mut() else {
            return Err(Error::Format("the state has no position in the log".into()));
        };
        let mut buf = Vec::new();
        loop {
            let step = match tail.peeked.take() {
                Some(s) => s,
                None => match self.next_entry(pos, &mut buf) {
                    None => break,
                    Some(Err(e)) => return Err(e),
                    Some(Ok(Entry::Step(s))) => s,
                    Some(Ok(_)) => continue,
                },
            };
            if stop(&step) {
                tail.peeked = Some(step);
                break;
            }
            step.input.apply(engine);
            tail.seq = step.seq;
            tail.last_ms = step.time_ms;
            each(&step, engine);
        }
        Ok(())
    }

    /// The engine after every step whose resulting time is at or before `time_ms`. Starts from
    /// the nearest checkpoint, so the cost is bounded by the checkpoint interval.
    pub fn engine_at(&self, time_ms: u64) -> Result<Engine, Error> {
        let from = self.checkpoint_before(time_ms);
        Ok(self.engine_from(from, |s| s.time_ms > time_ms)?.0)
    }

    /// The engine after step `seq` (0 is the starting state).
    pub fn engine_after_step(&self, seq: u64) -> Result<Engine, Error> {
        let i = self.checkpoints.partition_point(|c| c.seq <= seq);
        let from = &self.checkpoints[i.saturating_sub(1)];
        Ok(self.engine_from(from, |s| s.seq > seq)?.0)
    }

    fn annotations_up_to(&self, time_ms: u64) -> Vec<Annotation> {
        self.annotations
            .iter()
            .filter(|a| a.time_ms <= time_ms)
            .cloned()
            .collect()
    }

    /// Everything the telemetry view needs at `time_ms`.
    pub fn state_at(&self, time_ms: u64) -> Result<StateAt, Error> {
        let (engine, tail) =
            self.engine_from(self.checkpoint_before(time_ms), |s| s.time_ms > time_ms)?;
        Ok(StateAt {
            time_ms,
            engine,
            annotations: self.annotations_up_to(time_ms),
            tail,
        })
    }

    /// The starting state, before any step, positioned to be moved forward with
    /// [`Session::advance_with`].
    pub fn start_state(&self) -> Result<StateAt, Error> {
        let (engine, tail) = self.engine_from(&self.checkpoints[0], |_| true)?;
        Ok(StateAt {
            time_ms: self.checkpoints[0].time_ms,
            engine,
            annotations: Vec::new(),
            tail,
        })
    }

    /// Moves `state` to `time_ms`, giving what [`Session::state_at`] would. Forward, it applies
    /// only the steps in between (rebuilding from a checkpoint instead when one is far ahead);
    /// back to before its last applied step, it rebuilds.
    pub fn advance(&self, state: &mut StateAt, time_ms: u64) -> Result<(), Error> {
        let tail = &state.tail;
        let behind = time_ms < tail.last_ms && tail.seq > 0;
        let far = self.checkpoint_before(time_ms).seq > tail.seq.saturating_add(JUMP_STEPS);
        if tail.pos.is_none() || behind || far {
            *state = self.state_at(time_ms)?;
            return Ok(());
        }
        // Also at the same time: a refreshed live session may hold new steps up to it.
        if time_ms >= state.time_ms {
            self.run(
                &mut state.engine,
                &mut state.tail,
                |s| s.time_ms > time_ms,
                |_, _| {},
            )?;
        }
        state.time_ms = time_ms;
        state.annotations = self.annotations_up_to(time_ms);
        Ok(())
    }

    /// Moves `state` forward through every step whose time is at or before `time_ms`, calling
    /// `each` with each step and the engine after it. Never jumps: for walking a whole session
    /// once (and its new part after a [`Session::refresh`]).
    pub fn advance_with(
        &self,
        state: &mut StateAt,
        time_ms: u64,
        each: impl FnMut(&Step, &Engine),
    ) -> Result<(), Error> {
        self.run(
            &mut state.engine,
            &mut state.tail,
            |s| s.time_ms > time_ms,
            each,
        )?;
        state.time_ms = state.time_ms.max(time_ms);
        Ok(())
    }

    /// Reads the next line at `pos` into `buf`. Stops (without moving) at the end of the
    /// indexed part of the last segment, so a refreshed session continues from there.
    fn next_line(&self, pos: &mut Pos, buf: &mut Vec<u8>) -> Result<Option<Location>, Error> {
        loop {
            let Some(&valid) = self.valid_len.get(pos.segment) else {
                return Ok(None);
            };
            if pos.offset >= valid {
                if pos.segment + 1 >= self.valid_len.len() {
                    return Ok(None);
                }
                pos.segment += 1;
                pos.offset = 0;
                pos.line = 0;
                pos.reader = None;
                continue;
            }
            if pos.reader.is_none() {
                pos.reader = Some(open_segment_at(&self.dir, pos.segment as u32, pos.offset)?);
            }
            let path = &self.paths[pos.segment];
            let reader = pos.reader.as_mut().expect("opened above");
            buf.clear();
            let n = reader.read_until(b'\n', buf).map_err(crate::io_err(path))?;
            if n == 0 {
                return Err(Error::Format(format!(
                    "{}: shorter than when it was indexed",
                    path.display()
                )));
            }
            pos.offset += n as u64;
            pos.line += 1;
            return Ok(Some(Location {
                path: path.clone(),
                line: pos.line,
            }));
        }
    }

    fn next_entry(&self, pos: &mut Pos, buf: &mut Vec<u8>) -> Option<Result<Entry, Error>> {
        loop {
            let at = match self.next_line(pos, buf) {
                Ok(Some(at)) => at,
                Ok(None) => return None,
                Err(e) => return Some(Err(e)),
            };
            match self.parse_entry(buf, &at) {
                Ok(Some(e)) => return Some(Ok(e)),
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    fn parse_entry(&self, buf: &[u8], at: &Location) -> Result<Option<Entry>, Error> {
        let bad = |e: serde_json::Error| Error::Format(format!("{at}: {e}"));
        let peek: Peek = serde_json::from_slice(buf).map_err(bad)?;
        Ok(match peek.k.as_str() {
            "step" => {
                let r: StepRec = serde_json::from_slice(buf).map_err(bad)?;
                Some(Entry::Step(Step {
                    seq: r.seq,
                    time_ms: r.time_ms,
                    input: r.input,
                    effects: r.effects,
                }))
            }
            "checkpoint" | "end" => {
                let r: StateRec<'_> = serde_json::from_slice(buf).map_err(bad)?;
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
                let r: AnnotationRec = serde_json::from_slice(buf).map_err(bad)?;
                // By index: a linear search per record made iterating a session with many
                // notes quadratic.
                let full = self
                    .annotation_index
                    .get(&r.annotation.id)
                    .map(|&i| self.annotations[i].clone())
                    .unwrap_or(r.annotation);
                Some(Entry::Annotation(full))
            }
            _ => None,
        })
    }
}

/// Iterator over a session's records. See [`Session::entries`].
pub struct Entries<'a> {
    session: &'a Session,
    pos: Pos,
    buf: Vec<u8>,
}

impl Iterator for Entries<'_> {
    type Item = Result<Entry, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.session.next_entry(&mut self.pos, &mut self.buf)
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
    /// Where it is in the log, for [`Session::advance`].
    pub(crate) tail: Tail,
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
