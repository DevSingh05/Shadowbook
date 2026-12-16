//! What a recording holds: the engine inputs, annotations, and the line format on disk.
//!
//! A session is a directory of segment files (`000000.jsonl`, `000001.jsonl`, ...). Each line
//! is one JSON object whose `"k"` names the record:
//!
//! | `k` | Fields | Meaning |
//! |---|---|---|
//! | `header` | `version`, `session`, `segment`, `created_unix_ms`, `first_seq` | First line of every segment |
//! | `checkpoint` | `seq`, `time_ms`, `engine` | The whole engine after step `seq` (second line of every segment, then periodically) |
//! | `step` | `seq`, `time_ms`, `input`, `effects` | One engine input in applied order, and everything it caused |
//! | `annotation` | `seq`, `annotation` | A note a bot attached; `seq` is the last step before it |
//! | `link` | `seq`, `annotation`, `oid`, `cloid`, `time_ms`, `account`? | An annotation tied to the order it explains; `account` when the note's address was not known when it was taken (an agent approved later) |
//! | `end` | `seq`, `time_ms`, `engine` | The final engine state, written on a clean shutdown |
//!
//! `seq` counts steps from 1; checkpoint `0` is the state the session started from.
//!
//! Segments are written as plain `.jsonl`; a closed segment may be stored gzipped as
//! `.jsonl.gz` with the same lines.

use rust_decimal::Decimal;
use sb_core::MarketEvent;
use sb_engine::{Effect, Engine, Submission};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Version written in every segment header.
pub const FORMAT_VERSION: u32 = 1;

/// One thing that changed the engine, exactly as the server applied it. Replaying the inputs of
/// a session in order on its starting state rebuilds every later state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    /// [`Engine::apply_event`]: a market event (feed data or the synthetic clock).
    Event(MarketEvent),
    /// [`Engine::submit`]: a command queued for its modelled arrival time.
    Submit(Submission),
    /// [`Engine::execute`]: a command applied at once (admin and registry commands).
    Execute(Submission),
    /// [`Engine::reset_account`] (admin).
    ResetAccount {
        /// The account.
        address: String,
        /// New balance; `None` uses the configured starting balance.
        balance: Option<Decimal>,
    },
    /// [`Engine::set_mark`] (admin). Ignored when the coin is unknown.
    SetMark {
        /// Coin.
        coin: String,
        /// The mark price.
        mark_px: Decimal,
    },
    /// Move an account to another address (see [`move_account`]).
    MoveAccount {
        /// Current address.
        from: String,
        /// New address.
        to: String,
    },
}

impl Input {
    /// Applies the input. Returns whether it changed anything (a refused move or a mark for an
    /// unknown coin does not) and the effects it caused.
    pub fn apply(&self, engine: &mut Engine) -> (bool, Vec<Effect>) {
        match self {
            Input::Event(ev) => (true, engine.apply_event(ev)),
            Input::Submit(s) => {
                engine.submit(s.clone());
                (true, Vec::new())
            }
            Input::Execute(s) => (true, engine.execute(s.clone())),
            Input::ResetAccount { address, balance } => {
                (true, engine.reset_account(address, *balance))
            }
            Input::SetMark { coin, mark_px } => {
                if engine.asset(coin).is_none() {
                    return (false, Vec::new());
                }
                (true, engine.set_mark(coin, *mark_px))
            }
            Input::MoveAccount { from, to } => (move_account(engine, from, to), Vec::new()),
        }
    }
}

/// Moves the paper account `from` (positions, orders, fills, agents, cloids) to the address `to`
/// by renaming every occurrence of the address in the serialized engine. Refused (false) when
/// `from` has no account or `to` already has one.
pub fn move_account(engine: &mut Engine, from: &str, to: &str) -> bool {
    if engine.has_account(to) || !engine.has_account(from) {
        return false;
    }
    let result = serde_json::to_value(&*engine)
        .map(|mut v| {
            rename_address(&mut v, from, to);
            v
        })
        .and_then(serde_json::from_value::<Engine>);
    match result {
        Ok(renamed) => {
            *engine = renamed;
            true
        }
        Err(err) => {
            tracing::warn!(error = %err, "moving an account failed");
            false
        }
    }
}

/// Replaces every string (map keys included) equal to `from` with `to`. Addresses are 42
/// character hex strings, so nothing else in the engine state can be equal to one.
fn rename_address(v: &mut Value, from: &str, to: &str) {
    match v {
        Value::String(s) if s == from => *s = to.to_string(),
        Value::Array(items) => items.iter_mut().for_each(|i| rename_address(i, from, to)),
        Value::Object(map) => {
            if let Some(inner) = map.remove(from) {
                map.insert(to.to_string(), inner);
            }
            map.values_mut().for_each(|i| rename_address(i, from, to));
        }
        _ => {}
    }
}

/// What an annotation records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationKind {
    /// What the bot saw.
    Observation,
    /// What it asked a model.
    Prompt,
    /// What the model answered.
    Response,
    /// What it decided to do.
    Decision,
    /// Anything else.
    Note,
}

impl AnnotationKind {
    /// Parses the wire spelling (`"observation"`, `"prompt"`, ...).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "observation" => Self::Observation,
            "prompt" => Self::Prompt,
            "response" => Self::Response,
            "decision" => Self::Decision,
            "note" => Self::Note,
            _ => return None,
        })
    }
}

/// An annotation as a bot sends it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnnotationRequest {
    /// The address the note belongs to (an account or one of its agents).
    pub user: String,
    /// Exchange time the note refers to; `None` means the engine's current time.
    #[serde(default)]
    pub time: Option<u64>,
    /// What kind of note.
    pub kind: AnnotationKind,
    /// Free text.
    #[serde(default)]
    pub text: String,
    /// Arbitrary JSON.
    #[serde(default)]
    pub data: Value,
    /// Labels.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Link to the order with this client order id when it is placed. Without it, the note is
    /// linked to the next order the account places.
    #[serde(default)]
    pub cloid: Option<String>,
    /// A key the bot chooses to group the notes of one decision.
    #[serde(default)]
    pub decision_id: Option<String>,
    /// Link to the account's order with this engine order id (one already placed). Takes
    /// precedence over `cloid`.
    #[serde(default)]
    pub oid: Option<u64>,
    /// `false`: a note about no order (a decision to wait); it is not linked to the next order.
    #[serde(default = "linked_by_default")]
    pub link: bool,
}

fn linked_by_default() -> bool {
    true
}

/// A stored annotation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    /// `a<n>`, unique within the session.
    pub id: String,
    /// The address the bot named.
    pub user: String,
    /// The account it resolved to (the master of an agent), when it is known to the engine.
    pub account: Option<String>,
    /// Exchange time the note refers to, within the session: from its starting time to the
    /// engine's time when the note was taken.
    pub time_ms: u64,
    /// The time the bot asked for, when it was outside the session and `time_ms` was clamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_time_ms: Option<u64>,
    /// What kind of note.
    pub kind: AnnotationKind,
    /// Free text.
    pub text: String,
    /// Arbitrary JSON.
    pub data: Value,
    /// Labels.
    pub tags: Vec<String>,
    /// Client order id it is waiting for, if any.
    pub cloid: Option<String>,
    /// The bot's grouping key.
    pub decision_id: Option<String>,
    /// Orders it was linked to. Empty on disk; filled in by the reader from `link` records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_oids: Vec<u64>,
}

// --- line records -------------------------------------------------------------------------------

/// The fields every line has, read first to decide how to parse the rest.
#[derive(Deserialize)]
pub(crate) struct Peek {
    pub k: String,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub time_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct HeaderRec {
    pub version: u32,
    pub session: String,
    pub segment: u32,
    pub created_unix_ms: u64,
    pub first_seq: u64,
}

#[derive(Deserialize)]
pub(crate) struct StateRec<'a> {
    pub seq: u64,
    pub time_ms: u64,
    #[serde(borrow)]
    pub engine: &'a serde_json::value::RawValue,
}

#[derive(Serialize)]
pub(crate) struct StepOut<'a> {
    pub k: &'static str,
    pub seq: u64,
    pub time_ms: u64,
    pub input: &'a Input,
    pub effects: &'a [Effect],
}

#[derive(Deserialize)]
pub(crate) struct StepRec {
    pub seq: u64,
    pub time_ms: u64,
    pub input: Input,
    pub effects: Vec<Effect>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AnnotationRec {
    pub seq: u64,
    pub annotation: Annotation,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LinkRec {
    pub seq: u64,
    pub annotation: String,
    pub oid: u64,
    pub cloid: Option<String>,
    pub time_ms: u64,
    /// The account the note's address resolved to when it was linked, if it was unknown when
    /// the note was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

/// A step read back from a recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Position in the session, from 1.
    pub seq: u64,
    /// Engine time after the step.
    pub time_ms: u64,
    /// What was applied.
    pub input: Input,
    /// What it caused, as recorded.
    pub effects: Vec<Effect>,
}
