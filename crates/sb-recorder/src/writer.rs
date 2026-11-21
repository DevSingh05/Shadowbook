//! Writing a session.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use sb_engine::{CommandOutcome, Effect, Engine, OrderRef, PlaceStatus};
use serde::Serialize;

use crate::format::{
    Annotation, AnnotationRec, AnnotationRequest, FORMAT_VERSION, HeaderRec, Input, LinkRec,
    StepOut,
};
use crate::{Error, SessionMeta, io_err, segment_name};

/// Where and how often a session is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecorderConfig {
    /// Directory that holds one sub-directory per session.
    pub dir: PathBuf,
    /// Start a new segment file once the current one is this large.
    pub segment_bytes: u64,
    /// Write a checkpoint after this much exchange time since the last one.
    pub checkpoint_every_ms: u64,
    /// ... or after this many steps, whichever comes first.
    pub checkpoint_every_steps: u64,
}

impl RecorderConfig {
    /// Defaults for `dir`: 256 MiB segments, a checkpoint every minute of exchange time or
    /// every 20000 steps.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            segment_bytes: 256 * 1024 * 1024,
            checkpoint_every_ms: 60_000,
            checkpoint_every_steps: 20_000,
        }
    }
}

/// Annotations kept waiting for an order to link to; the oldest go first past this.
const MAX_PENDING_LINKS: usize = 10_000;

struct PendingLink {
    id: String,
    account: String,
    cloid: Option<String>,
    /// The newest request id recorded before the note. A note without a cloid explains the
    /// next order request, so a request already in flight (submitted before the note, landing
    /// after it) is not the one it is linked to.
    after_request: Option<u64>,
}

/// Appends one session to disk. Every line is flushed to the operating system after each
/// [`Recorder::flush`] (the server calls it after every batch of engine work), and synced to
/// disk at every checkpoint, rotation and at [`Recorder::finish`].
pub struct Recorder {
    cfg: RecorderConfig,
    session: String,
    dir: PathBuf,
    created_unix_ms: u64,
    segment: u32,
    out: BufWriter<File>,
    segment_written: u64,
    seq: u64,
    steps_since_checkpoint: u64,
    last_checkpoint_ms: u64,
    first_time_ms: u64,
    last_time_ms: u64,
    next_annotation: u64,
    annotations: u64,
    pending: Vec<PendingLink>,
    /// The newest request id among the recorded `submit` and `execute` inputs.
    last_request: Option<u64>,
}

impl Recorder {
    /// Starts a new session under `cfg.dir`, named after the wall-clock time `now_unix_ms`
    /// (`20261121T030800Z`, with `-2`, `-3`... when taken), whose starting state is `engine`.
    pub fn create(cfg: RecorderConfig, engine: &Engine, now_unix_ms: u64) -> Result<Self, Error> {
        std::fs::create_dir_all(&cfg.dir).map_err(io_err(&cfg.dir))?;
        let base = session_name(now_unix_ms);
        let mut session = base.clone();
        let mut n = 2;
        let dir = loop {
            let dir = cfg.dir.join(&session);
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    session = format!("{base}-{n}");
                    n += 1;
                }
                Err(e) => return Err(io_err(&dir)(e)),
            }
        };
        let out = open_segment(&dir, 0)?;
        let mut r = Self {
            cfg,
            session,
            dir,
            created_unix_ms: now_unix_ms,
            segment: 0,
            out,
            segment_written: 0,
            seq: 0,
            steps_since_checkpoint: 0,
            last_checkpoint_ms: engine.now(),
            first_time_ms: engine.now(),
            last_time_ms: engine.now(),
            next_annotation: 1,
            annotations: 0,
            pending: Vec::new(),
            last_request: None,
        };
        r.write_header()?;
        r.checkpoint(engine)?;
        Ok(r)
    }

    /// The session's name.
    pub fn session_id(&self) -> &str {
        &self.session
    }

    /// The session's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Steps written so far.
    pub fn steps(&self) -> u64 {
        self.seq
    }

    /// Applies `input` to `engine` and records it. The convenience for in-process sessions.
    pub fn apply(&mut self, engine: &mut Engine, input: Input) -> Result<Vec<Effect>, Error> {
        let (_, fx) = input.apply(engine);
        self.step(&input, &fx, engine)?;
        Ok(fx)
    }

    /// Records one step that was just applied to `engine` and returned `effects`, then links
    /// waiting annotations to the orders it placed and writes a checkpoint or starts a new
    /// segment when due.
    pub fn step(
        &mut self,
        input: &Input,
        effects: &[Effect],
        engine: &Engine,
    ) -> Result<(), Error> {
        self.seq += 1;
        if let Input::Submit(s) | Input::Execute(s) = input {
            self.last_request = Some(
                self.last_request
                    .map_or(s.request_id, |r| r.max(s.request_id)),
            );
        }
        let time_ms = engine.now();
        self.last_time_ms = time_ms;
        self.line(&StepOut {
            k: "step",
            seq: self.seq,
            time_ms,
            input,
            effects,
        })?;
        self.link(effects, time_ms)?;
        self.steps_since_checkpoint += 1;
        if self.segment_written >= self.cfg.segment_bytes {
            self.rotate(engine)?;
        } else if self.steps_since_checkpoint >= self.cfg.checkpoint_every_steps
            || time_ms.saturating_sub(self.last_checkpoint_ms) >= self.cfg.checkpoint_every_ms
        {
            self.checkpoint(engine)?;
        }
        Ok(())
    }

    /// Stores an annotation. Its time defaults to the engine's; its account is the one the user
    /// resolves to. It is linked to the order carrying its `cloid` (at once when that order is
    /// already placed) or, without one, to the next order request its account sends.
    pub fn annotate(
        &mut self,
        request: AnnotationRequest,
        engine: &Engine,
    ) -> Result<Annotation, Error> {
        let user = request.user.to_ascii_lowercase();
        let account = engine.resolve_signer(&user).map(str::to_string);
        // A note about an order that is already placed links to it at once.
        let placed = match (&account, &request.cloid) {
            (Some(acct), Some(c)) => engine
                .order_status(acct, &OrderRef::Cloid(c.clone()))
                // Cloids are hex, so their case does not matter; the engine keeps them as sent.
                .or_else(|| {
                    engine
                        .open_orders(acct)
                        .into_iter()
                        .chain(engine.historical_orders(acct, usize::MAX))
                        .find(|o| {
                            o.cloid
                                .as_deref()
                                .is_some_and(|x| x.eq_ignore_ascii_case(c))
                        })
                })
                .map(|o| (o.oid, o.cloid.map(|c| c.to_ascii_lowercase()))),
            _ => None,
        };
        let annotation = Annotation {
            id: format!("a{}", self.next_annotation),
            account: account.clone(),
            user: user.clone(),
            time_ms: request.time.unwrap_or_else(|| engine.now()),
            kind: request.kind,
            text: request.text,
            data: request.data,
            tags: request.tags,
            cloid: request.cloid.map(|c| c.to_ascii_lowercase()),
            decision_id: request.decision_id,
            linked_oids: Vec::new(),
        };
        self.next_annotation += 1;
        self.line(&Tagged {
            k: "annotation",
            rec: &AnnotationRec {
                seq: self.seq,
                annotation: annotation.clone(),
            },
        })?;
        self.annotations += 1;
        if let Some((oid, cloid)) = placed {
            self.line(&Tagged {
                k: "link",
                rec: &LinkRec {
                    seq: self.seq,
                    annotation: annotation.id.clone(),
                    oid,
                    cloid,
                    time_ms: engine.now(),
                },
            })?;
            return Ok(Annotation {
                linked_oids: vec![oid],
                ..annotation
            });
        }
        if self.pending.len() >= MAX_PENDING_LINKS {
            self.pending.remove(0);
        }
        self.pending.push(PendingLink {
            id: annotation.id.clone(),
            // An address the engine does not know yet opens its account on its first order.
            account: account.unwrap_or(user),
            cloid: annotation.cloid.clone(),
            after_request: self.last_request,
        });
        Ok(annotation)
    }

    /// Pushes buffered lines to the operating system.
    pub fn flush(&mut self) -> Result<(), Error> {
        self.out.flush().map_err(io_err(&self.dir))
    }

    /// Writes the final state and a `session.json` summary, and syncs everything to disk.
    pub fn finish(mut self, engine: &Engine) -> Result<SessionMeta, Error> {
        let engine_json = serde_json::to_string(engine)?;
        self.raw_line(&format!(
            r#"{{"k":"end","seq":{},"time_ms":{},"engine":{engine_json}}}"#,
            self.seq,
            engine.now()
        ))?;
        self.sync()?;
        let meta = SessionMeta {
            session: self.session.clone(),
            created_unix_ms: self.created_unix_ms,
            segments: self.segment + 1,
            steps: self.seq,
            annotations: self.annotations,
            first_time_ms: self.first_time_ms,
            last_time_ms: engine.now(),
            closed: true,
        };
        let path = self.dir.join(crate::META_FILE);
        std::fs::write(&path, serde_json::to_vec_pretty(&meta)?).map_err(io_err(&path))?;
        Ok(meta)
    }

    fn link(&mut self, effects: &[Effect], time_ms: u64) -> Result<(), Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut links: Vec<(String, u64, Option<String>)> = Vec::new();
        for effect in effects {
            match effect {
                // An order that carries the cloid a note waits for.
                Effect::OrderUpdate { order } => {
                    let Some(c) = order.cloid.as_deref().map(str::to_ascii_lowercase) else {
                        continue;
                    };
                    self.pending.retain(|p| {
                        let hit = p.account == order.account && p.cloid.as_deref() == Some(&c);
                        if hit {
                            links.push((p.id.clone(), order.oid, Some(c.clone())));
                        }
                        !hit
                    });
                }
                // The first order of the account's next order request.
                Effect::CommandResult {
                    request_id,
                    account,
                    outcome: CommandOutcome::Order(statuses),
                    ..
                } => {
                    let first = statuses.iter().find_map(|s| match s {
                        PlaceStatus::Resting { oid, cloid } => Some((*oid, cloid.clone())),
                        PlaceStatus::Filled { oid, cloid, .. } => Some((*oid, cloid.clone())),
                        PlaceStatus::Error { oid, .. } => oid.map(|o| (o, None)),
                    });
                    let Some((oid, cloid)) = first else { continue };
                    self.pending.retain(|p| {
                        let hit = p.account == *account
                            && p.cloid.is_none()
                            && p.after_request.is_none_or(|r| *request_id > r);
                        if hit {
                            links.push((p.id.clone(), oid, cloid.clone()));
                        }
                        !hit
                    });
                }
                _ => {}
            }
        }
        for (annotation, oid, cloid) in links {
            self.line(&Tagged {
                k: "link",
                rec: &LinkRec {
                    seq: self.seq,
                    annotation,
                    oid,
                    cloid,
                    time_ms,
                },
            })?;
        }
        Ok(())
    }

    fn write_header(&mut self) -> Result<(), Error> {
        self.line(&Tagged {
            k: "header",
            rec: &HeaderRec {
                version: FORMAT_VERSION,
                session: self.session.clone(),
                segment: self.segment,
                created_unix_ms: self.created_unix_ms,
                first_seq: self.seq,
            },
        })
    }

    fn checkpoint(&mut self, engine: &Engine) -> Result<(), Error> {
        let engine_json = serde_json::to_string(engine)?;
        self.raw_line(&format!(
            r#"{{"k":"checkpoint","seq":{},"time_ms":{},"engine":{engine_json}}}"#,
            self.seq,
            engine.now()
        ))?;
        self.steps_since_checkpoint = 0;
        self.last_checkpoint_ms = engine.now();
        self.sync()
    }

    fn rotate(&mut self, engine: &Engine) -> Result<(), Error> {
        self.sync()?;
        self.segment += 1;
        self.out = open_segment(&self.dir, self.segment)?;
        self.segment_written = 0;
        self.write_header()?;
        self.checkpoint(engine)
    }

    fn sync(&mut self) -> Result<(), Error> {
        self.flush()?;
        self.out.get_ref().sync_data().map_err(io_err(&self.dir))
    }

    fn line<T: Serialize>(&mut self, value: &T) -> Result<(), Error> {
        let text = serde_json::to_string(value)?;
        self.raw_line(&text)
    }

    fn raw_line(&mut self, text: &str) -> Result<(), Error> {
        self.out
            .write_all(text.as_bytes())
            .and_then(|()| self.out.write_all(b"\n"))
            .map_err(io_err(&self.dir))?;
        self.segment_written += text.len() as u64 + 1;
        Ok(())
    }
}

/// A record body with its `k` in front.
#[derive(Serialize)]
struct Tagged<'a, T: Serialize> {
    k: &'static str,
    #[serde(flatten)]
    rec: &'a T,
}

fn open_segment(dir: &Path, segment: u32) -> Result<BufWriter<File>, Error> {
    let path = dir.join(segment_name(segment));
    let file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(&path)
        .map_err(io_err(&path))?;
    Ok(BufWriter::with_capacity(1 << 16, file))
}

/// `YYYYMMDDTHHMMSSZ` for a Unix time in milliseconds (UTC).
pub fn session_name(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    let (y, mo, d) = civil_from_days((secs / 86_400) as i64);
    format!("{y:04}{mo:02}{d:02}T{h:02}{m:02}{s:02}Z")
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names_are_utc_timestamps() {
        assert_eq!(session_name(0), "19700101T000000Z");
        // 2026-11-21 03:08:00 UTC
        assert_eq!(session_name(1_795_230_480_000), "20261121T030800Z");
        assert_eq!(session_name(951_782_400_000), "20000229T000000Z");
    }
}
