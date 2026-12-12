//! The determinism check: re-apply a session to a fresh engine and compare.

use sb_engine::Engine;
use serde::Serialize;
use serde_json::Value;

use crate::Error;
use crate::reader::{Entry, Session};

/// Where a replay first disagreed with the recording.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Divergence {
    /// The step after which it was seen (0: the starting state).
    pub seq: u64,
    /// Engine time of the replayed engine there.
    pub time_ms: u64,
    /// `effects` (a step returned different effects), `checkpoint` or `end` (state differs).
    pub what: String,
    /// Recorded line.
    pub at: String,
    /// The first differing JSON path with both values.
    pub detail: String,
}

/// What [`Session::replay`] found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReplayReport {
    /// Session name.
    pub session: String,
    /// Steps re-applied.
    pub steps: u64,
    /// Checkpoints compared after the starting state.
    pub checkpoints_checked: u64,
    /// True when the session's final state was recorded and matched byte for byte.
    pub final_state_matched: bool,
    /// True when the session was closed cleanly (holds a final state).
    pub closed: bool,
    /// Engine time at the end of the replay.
    pub end_time_ms: u64,
    /// The first disagreement, if any.
    pub divergence: Option<Divergence>,
    /// What opening noticed (a torn last record...).
    pub warnings: Vec<String>,
}

impl ReplayReport {
    /// True when nothing diverged.
    pub fn ok(&self) -> bool {
        self.divergence.is_none()
    }
}

impl Session {
    /// Re-applies every step to the starting state and checks each step's effects, every later
    /// checkpoint and the final state against the recording. The comparison of states is byte
    /// for byte on the serialized engine. Stops at the first divergence.
    pub fn replay(&self) -> Result<ReplayReport, Error> {
        let mut report = ReplayReport {
            session: self.id().to_string(),
            steps: 0,
            checkpoints_checked: 0,
            final_state_matched: false,
            closed: self.is_closed(),
            end_time_ms: 0,
            divergence: None,
            warnings: self.warnings().to_vec(),
        };
        let mut engine: Option<Engine> = None;
        let mut seq = 0u64;
        for entry in self.entries() {
            let entry = entry?;
            let Some(e) = engine.as_mut() else {
                // The first record is the starting checkpoint.
                let Entry::Checkpoint { engine: text, .. } = entry else {
                    return Err(Error::Format(
                        "a session must start with a checkpoint".into(),
                    ));
                };
                engine = Some(serde_json::from_str(&text)?);
                continue;
            };
            match entry {
                Entry::Step(step) => {
                    let (_, fx) = step.input.apply(e);
                    seq = step.seq;
                    report.steps += 1;
                    if fx != step.effects {
                        let ours = serde_json::to_value(&fx)?;
                        let theirs = serde_json::to_value(&step.effects)?;
                        report.divergence = Some(Divergence {
                            seq,
                            time_ms: e.now(),
                            what: "effects".into(),
                            at: format!("step {seq}"),
                            detail: first_difference(&theirs, &ours, "$effects")
                                .unwrap_or_else(|| "effects differ".into()),
                        });
                        break;
                    }
                    if e.now() != step.time_ms {
                        report.divergence = Some(Divergence {
                            seq,
                            time_ms: e.now(),
                            what: "time".into(),
                            at: format!("step {seq}"),
                            detail: format!(
                                "recorded time {} != replayed {}",
                                step.time_ms,
                                e.now()
                            ),
                        });
                        break;
                    }
                }
                Entry::Checkpoint {
                    engine: text, at, ..
                } => {
                    if let Some(d) = compare_state(e, &text, seq, &at.to_string(), "checkpoint")? {
                        report.divergence = Some(d);
                        break;
                    }
                    report.checkpoints_checked += 1;
                }
                Entry::End {
                    engine: text, at, ..
                } => {
                    if let Some(d) = compare_state(e, &text, seq, &at.to_string(), "end")? {
                        report.divergence = Some(d);
                        break;
                    }
                    report.final_state_matched = true;
                }
                Entry::Annotation(_) => {}
            }
        }
        report.end_time_ms = engine.as_ref().map_or(0, Engine::now);
        Ok(report)
    }
}

fn compare_state(
    engine: &Engine,
    recorded: &str,
    seq: u64,
    at: &str,
    what: &str,
) -> Result<Option<Divergence>, Error> {
    let ours = serde_json::to_string(engine)?;
    if ours == recorded {
        return Ok(None);
    }
    let theirs: Value = serde_json::from_str(recorded)?;
    let mine: Value = serde_json::from_str(&ours)?;
    // Before ALO priority, checkpoints omitted the derived 400 ms book history.
    // Project only that schema back to its original bytes. Keep checking every
    // recorded field, including order and number spelling, and every effect.
    if !engine.config().carry_consumption
        && theirs["markets"]
            .as_object()
            .is_some_and(|ms| !ms.is_empty() && ms.values().all(|m| m.get("history").is_none()))
    {
        let mut legacy = mine.clone();
        if let Some(markets) = legacy["markets"].as_object_mut() {
            for market in markets.values_mut() {
                if let Some(m) = market.as_object_mut() {
                    m.shift_remove("history");
                }
            }
            if serde_json::to_string(&legacy)? == recorded {
                return Ok(None);
            }
        }
    }
    Ok(Some(Divergence {
        seq,
        time_ms: engine.now(),
        what: what.to_string(),
        at: at.to_string(),
        detail: first_difference(&theirs, &mine, "$engine").unwrap_or_else(|| {
            "same JSON value, different bytes (key order or number format)".into()
        }),
    }))
}

/// The first place two JSON values differ, as `path: recorded <a>, replayed <b>`.
pub fn first_difference(recorded: &Value, replayed: &Value, path: &str) -> Option<String> {
    let short = |v: &Value| {
        let s = v.to_string();
        match s.char_indices().nth(200) {
            // Cut on a character boundary: the text may hold any Unicode.
            Some((cut, _)) => format!("{}...", &s[..cut]),
            None => s,
        }
    };
    match (recorded, replayed) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, va) in a {
                match b.get(k) {
                    None => {
                        return Some(format!(
                            "{path}.{k}: recorded {}, replayed missing",
                            short(va)
                        ));
                    }
                    Some(vb) => {
                        if let Some(d) = first_difference(va, vb, &format!("{path}.{k}")) {
                            return Some(d);
                        }
                    }
                }
            }
            b.iter()
                .find(|(k, _)| !a.contains_key(*k))
                .map(|(k, vb)| format!("{path}.{k}: recorded missing, replayed {}", short(vb)))
        }
        (Value::Array(a), Value::Array(b)) => {
            for (i, (va, vb)) in a.iter().zip(b).enumerate() {
                if let Some(d) = first_difference(va, vb, &format!("{path}[{i}]")) {
                    return Some(d);
                }
            }
            (a.len() != b.len())
                .then(|| format!("{path}: recorded {} items, replayed {}", a.len(), b.len()))
        }
        (a, b) if a == b => None,
        (a, b) => Some(format!(
            "{path}: recorded {}, replayed {}",
            short(a),
            short(b)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_non_ascii_values_are_shortened_without_panicking() {
        // The opening quote and 198 ASCII bytes, then two-byte characters: byte 200 falls inside one.
        let text = format!("{}{}", "a".repeat(198), "é".repeat(50));
        let d = first_difference(&json!({"x": text}), &json!({"x": "b"}), "$").unwrap();
        assert!(d.starts_with("$.x: recorded \""), "{d}");
        assert!(d.contains("..."), "{d}");
    }
}
