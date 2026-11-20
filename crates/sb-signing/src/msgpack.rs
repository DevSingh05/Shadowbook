//! Canonical msgpack encoding of a JSON action, byte-for-byte what
//! `msgpack.packb(action)` produces in the Python SDK.

use serde_json::Value;

use crate::SigningError;

/// Encodes `value` as msgpack, keeping object keys in the order they appear.
///
/// The crate enables serde_json's `preserve_order`, so a `Value` parsed from a
/// request body keeps the client's key order, which is the order the client
/// hashed. Every item uses the smallest msgpack form. Integers use the
/// unsigned family when non-negative and the signed family otherwise; a JSON
/// number with a fraction or exponent is written as a float64, as Python does.
pub fn msgpack_encode(value: &Value) -> Result<Vec<u8>, SigningError> {
    let mut out = Vec::with_capacity(128);
    encode(value, &mut out)?;
    Ok(out)
}

fn encode(value: &Value, out: &mut Vec<u8>) -> Result<(), SigningError> {
    match value {
        Value::Null => out.push(0xc0),
        Value::Bool(false) => out.push(0xc2),
        Value::Bool(true) => out.push(0xc3),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                encode_uint(u, out);
            } else if let Some(i) = n.as_i64() {
                encode_negative(i, out);
            } else if n.is_f64() {
                let f = n
                    .as_f64()
                    .ok_or(SigningError::Unencodable("number is not representable"))?;
                out.push(0xcb);
                out.extend_from_slice(&f.to_bits().to_be_bytes());
            } else {
                return Err(SigningError::Unencodable(
                    "integer outside the 64-bit range",
                ));
            }
        }
        Value::String(s) => encode_str(s, out)?,
        Value::Array(items) => {
            encode_len(items.len(), 0x90, 0xdc, out)?;
            for item in items {
                encode(item, out)?;
            }
        }
        Value::Object(map) => {
            encode_len(map.len(), 0x80, 0xde, out)?;
            for (key, item) in map {
                encode_str(key, out)?;
                encode(item, out)?;
            }
        }
    }
    Ok(())
}

fn encode_uint(u: u64, out: &mut Vec<u8>) {
    if u < 0x80 {
        out.push(u as u8);
    } else if let Ok(b) = u8::try_from(u) {
        out.extend_from_slice(&[0xcc, b]);
    } else if let Ok(w) = u16::try_from(u) {
        out.push(0xcd);
        out.extend_from_slice(&w.to_be_bytes());
    } else if let Ok(w) = u32::try_from(u) {
        out.push(0xce);
        out.extend_from_slice(&w.to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend_from_slice(&u.to_be_bytes());
    }
}

fn encode_negative(i: i64, out: &mut Vec<u8>) {
    if i >= -32 {
        out.push(i as u8);
    } else if let Ok(b) = i8::try_from(i) {
        out.extend_from_slice(&[0xd0, b as u8]);
    } else if let Ok(w) = i16::try_from(i) {
        out.push(0xd1);
        out.extend_from_slice(&w.to_be_bytes());
    } else if let Ok(w) = i32::try_from(i) {
        out.push(0xd2);
        out.extend_from_slice(&w.to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&i.to_be_bytes());
    }
}

fn encode_str(s: &str, out: &mut Vec<u8>) -> Result<(), SigningError> {
    let len = s.len();
    if len < 32 {
        out.push(0xa0 | len as u8);
    } else if let Ok(b) = u8::try_from(len) {
        out.extend_from_slice(&[0xd9, b]);
    } else if let Ok(w) = u16::try_from(len) {
        out.push(0xda);
        out.extend_from_slice(&w.to_be_bytes());
    } else {
        let w = u32::try_from(len).map_err(|_| SigningError::Unencodable("string too long"))?;
        out.push(0xdb);
        out.extend_from_slice(&w.to_be_bytes());
    }
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Writes an array or map header: `fix | len` up to 15, then the 16-bit form
/// `wide`, then the 32-bit form `wide + 1`.
fn encode_len(len: usize, fix: u8, wide: u8, out: &mut Vec<u8>) -> Result<(), SigningError> {
    if len < 16 {
        out.push(fix | len as u8);
    } else if let Ok(w) = u16::try_from(len) {
        out.push(wide);
        out.extend_from_slice(&w.to_be_bytes());
    } else {
        let w = u32::try_from(len).map_err(|_| SigningError::Unencodable("container too long"))?;
        out.push(wide + 1);
        out.extend_from_slice(&w.to_be_bytes());
    }
    Ok(())
}
