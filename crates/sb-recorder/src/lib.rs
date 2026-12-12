//! The Flight Recorder of Shadowbook: an append-only log of everything the engine did, and
//! deterministic replay of it.
//!
//! # What is recorded
//!
//! A session is one server run. It starts with the whole engine as it was when the run began
//! (a checkpoint), then holds every engine input in the order it was applied ([`Input`]: market
//! events, the synthetic clock, queued and immediate commands, admin changes) with the effects
//! each one returned (fills, order updates, liquidations, funding, command results), so a
//! reader can show what happened without replaying anything. Bots can add [`Annotation`]s. A
//! clean shutdown writes the final state.
//!
//! # Format
//!
//! JSON lines, one record per line ([`format`] has the table), in segment files of a session
//! directory. JSON lines because a crash can only tear the last line, which the reader can
//! detect and drop; because a recording can be read with `grep` and `jq`; and because the
//! engine's state is already serde-serializable, so the checkpoint text *is* what the
//! determinism check compares byte for byte. Lines are buffered and handed to the operating
//! system after every batch of engine work, and synced to disk at every checkpoint. Segments
//! rotate at a size limit; with [`RecorderConfig::compress_closed`] each closed segment is
//! gzipped in the background (`000000.jsonl.gz`) and the reader takes either form, so the
//! format of a line does not change (a replay-mode test session of 2860 steps is 1.1 MiB
//! plain). Idle ticks of the synthetic clock are not written one by one: see
//! [`Recorder::clock`].
//!
//! # Reading
//!
//! [`Session::open`] indexes a session; [`Session::state_at`] gives the engine at any moment
//! with views for a telemetry display ([`StateAt`]); [`Session::replay`] re-runs the whole
//! log and reports the first divergence.

#![warn(missing_docs)]

mod capital;
pub use capital::{Capital, SessionCapital};
pub mod format;
pub mod reader;
pub mod replay;
pub mod writer;

use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use format::{Annotation, AnnotationKind, AnnotationRequest, Input, Step, move_account};
pub use reader::{AccountState, BookState, CheckpointRef, Entry, Location, Session, StateAt};
pub use replay::{Divergence, ReplayReport, first_difference};
pub use writer::{Recorder, RecorderConfig, session_name};

/// The summary written next to a cleanly closed session.
pub const META_FILE: &str = "session.json";

/// Why a recording could not be written or read.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A file operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// JSON could not be written or read.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// The recording is not in the expected shape.
    #[error("{0}")]
    Format(String),
}

pub(crate) fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// File name of segment `n`, uncompressed.
pub fn segment_name(n: u32) -> String {
    format!("{n:06}.jsonl")
}

/// File name of segment `n` once it is closed and gzipped.
pub fn segment_name_gz(n: u32) -> String {
    format!("{n:06}.jsonl.gz")
}

/// Where segment `n` of the session in `dir` is: the plain file while it exists (it is being
/// written, or not compressed), else the gzipped one. `None` when there is no such segment.
pub fn segment_path(dir: &Path, n: u32) -> Option<PathBuf> {
    [segment_name(n), segment_name_gz(n)]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}

fn is_gz(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "gz")
}

/// Opens segment `n` for reading from uncompressed byte `offset`. A plain segment seeks; a
/// gzipped one is decompressed from its start and the first `offset` bytes skipped. The path
/// is looked up again on every open, so a segment compressed while it is being read is found.
pub(crate) fn open_segment_at(
    dir: &Path,
    n: u32,
    offset: u64,
) -> Result<Box<dyn BufRead + Send>, Error> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    let missing = || Error::Format(format!("{}: segment {n} is missing", dir.display()));
    // A segment being compressed can vanish between the lookup and the open: look again once.
    let (path, file) = match segment_path(dir, n) {
        None => return Err(missing()),
        Some(p) => match std::fs::File::open(&p) {
            Ok(f) => (p, f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let p = segment_path(dir, n).ok_or_else(missing)?;
                let f = std::fs::File::open(&p).map_err(io_err(&p))?;
                (p, f)
            }
            Err(e) => return Err(io_err(&p)(e)),
        },
    };
    if is_gz(&path) {
        let mut r = BufReader::with_capacity(
            1 << 16,
            flate2::read::MultiGzDecoder::new(BufReader::new(file)),
        );
        let skipped = std::io::copy(&mut (&mut r).take(offset), &mut std::io::sink())
            .map_err(io_err(&path))?;
        if skipped < offset {
            return Err(Error::Format(format!(
                "{}: shorter than the indexed {offset} bytes",
                path.display()
            )));
        }
        Ok(Box::new(r))
    } else {
        let mut file = file;
        file.seek(SeekFrom::Start(offset)).map_err(io_err(&path))?;
        Ok(Box::new(BufReader::with_capacity(1 << 16, file)))
    }
}

/// A session at a glance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Name (directory name).
    pub session: String,
    /// Wall-clock start, Unix milliseconds.
    pub created_unix_ms: u64,
    /// Segment files.
    pub segments: u32,
    /// Steps recorded.
    pub steps: u64,
    /// Annotations recorded.
    pub annotations: u64,
    /// Engine time of the starting state.
    pub first_time_ms: u64,
    /// Engine time at the end.
    pub last_time_ms: u64,
    /// True when it was closed cleanly.
    pub closed: bool,
}

/// One entry of [`list_sessions`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionListing {
    /// Name (directory name).
    pub session: String,
    /// Directory.
    pub path: PathBuf,
    /// Segment files.
    pub segments: u32,
    /// Bytes on disk (compressed segments count as stored).
    pub bytes: u64,
    /// Wall-clock start from the first segment's header, Unix milliseconds: what the listing
    /// is ordered by.
    pub created_unix_ms: Option<u64>,
    /// The summary of a cleanly closed session; `None` while recording or after a crash.
    pub meta: Option<SessionMeta>,
}

/// The sessions under `dir`, oldest first by the start time in their first header (a
/// directory name is only the tie-break: names can be anything, and `-10` sorts before `-2`).
/// Cheap: reads directory listings, `session.json` files and one line per session.
pub fn list_sessions(dir: &Path) -> Result<Vec<SessionListing>, Error> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(io_err(dir)(e)),
    };
    for entry in entries {
        let path = entry.map_err(io_err(dir))?.path();
        if segment_path(&path, 0).is_none() {
            continue;
        }
        let mut segments = 0u32;
        let mut bytes = 0u64;
        while let Some(m) = segment_path(&path, segments).and_then(|p| std::fs::metadata(p).ok()) {
            segments += 1;
            bytes += m.len();
        }
        let created_unix_ms = read_header(&path).map(|h| h.created_unix_ms);
        let meta = std::fs::read(path.join(META_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        out.push(SessionListing {
            session: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path,
            segments,
            bytes,
            created_unix_ms,
            meta,
        });
    }
    out.sort_by(|a, b| {
        let when = |l: &SessionListing| {
            l.created_unix_ms
                .or_else(|| l.meta.as_ref().map(|m| m.created_unix_ms))
        };
        when(a)
            .cmp(&when(b))
            .then(a.session.len().cmp(&b.session.len()))
            .then_with(|| a.session.cmp(&b.session))
    });
    Ok(out)
}

/// The header of the first segment of the session in `dir`.
fn read_header(dir: &Path) -> Option<format::HeaderRec> {
    let mut line = Vec::new();
    open_segment_at(dir, 0, 0)
        .ok()?
        .read_until(b'\n', &mut line)
        .ok()?;
    serde_json::from_slice(&line).ok()
}
