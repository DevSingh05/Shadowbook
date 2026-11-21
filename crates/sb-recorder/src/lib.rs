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
//! system after every batch of engine work, and synced to disk at every checkpoint. No
//! compression yet: segments rotate at a size limit, so `zstd` of closed segments can be added
//! later without changing the format (a replay-mode test session of 2860 steps is 1.1 MiB).
//!
//! # Reading
//!
//! [`Session::open`] indexes a session; [`Session::state_at`] gives the engine at any moment
//! with views for a telemetry display ([`StateAt`]); [`Session::replay`] re-runs the whole
//! log and reports the first divergence.

#![warn(missing_docs)]

pub mod format;
pub mod reader;
pub mod replay;
pub mod writer;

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

/// File name of segment `n`.
pub fn segment_name(n: u32) -> String {
    format!("{n:06}.jsonl")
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
    /// Bytes on disk.
    pub bytes: u64,
    /// The summary of a cleanly closed session; `None` while recording or after a crash.
    pub meta: Option<SessionMeta>,
}

/// The sessions under `dir`, oldest first (names sort by start time). Cheap: reads only
/// directory listings and `session.json` files.
pub fn list_sessions(dir: &Path) -> Result<Vec<SessionListing>, Error> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(io_err(dir)(e)),
    };
    for entry in entries {
        let path = entry.map_err(io_err(dir))?.path();
        if !path.join(segment_name(0)).is_file() {
            continue;
        }
        let mut segments = 0u32;
        let mut bytes = 0u64;
        while let Ok(m) = std::fs::metadata(path.join(segment_name(segments))) {
            segments += 1;
            bytes += m.len();
        }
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
            meta,
        });
    }
    out.sort_by(|a, b| a.session.cmp(&b.session));
    Ok(out)
}
