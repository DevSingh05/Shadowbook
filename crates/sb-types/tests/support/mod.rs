//! Helpers shared by the conformance tests.
#![allow(dead_code)]

use std::path::PathBuf;

use serde_json::Value;

/// `<repo>/fixtures/<sub>`.
pub fn fixtures(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(sub)
}

/// Reads a fixture file to a string.
pub fn read(path: &PathBuf) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Compact JSON text of a value. With `preserve_order` this keeps key order, so comparing two of
/// these compares key order and string-vs-number types as well as values.
pub fn compact(v: &Value) -> String {
    serde_json::to_string(v).expect("serialize value")
}

/// Strict comparison of two JSON trees (key order included). Returns the path and the two
/// differing fragments of the first difference.
pub fn first_diff(expected: &Value, actual: &Value, path: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(a), Value::Object(b)) => {
            let ka: Vec<_> = a.keys().collect();
            let kb: Vec<_> = b.keys().collect();
            if ka != kb {
                return Some(format!("{path}: keys {ka:?} != {kb:?}"));
            }
            a.iter()
                .find_map(|(k, v)| first_diff(v, &b[k], &format!("{path}.{k}")))
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!("{path}: array length {} != {}", a.len(), b.len()));
            }
            a.iter()
                .zip(b)
                .enumerate()
                .find_map(|(i, (x, y))| first_diff(x, y, &format!("{path}[{i}]")))
        }
        _ if compact(expected) == compact(actual) => None,
        _ => Some(format!(
            "{path}: expected {} got {}",
            compact(expected),
            compact(actual)
        )),
    }
}

/// Asserts that re-serializing `typed` gives exactly the fixture JSON.
pub fn check_exact<T: serde::Serialize>(expected: &Value, typed: &T) -> Result<(), String> {
    let actual = serde_json::to_value(typed).map_err(|e| format!("serialize: {e}"))?;
    if let Some(d) = first_diff(expected, &actual, "$") {
        return Err(d);
    }
    // Belt and braces: the compact text must match byte for byte too.
    let text = serde_json::to_string(typed).map_err(|e| format!("serialize: {e}"))?;
    if text != compact(expected) {
        return Err("compact text differs although trees match".to_owned());
    }
    Ok(())
}
