//! Hex parsing, keccak256, and the `Address`, `Signature` and `Source` types.

use std::fmt;
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use sha3::{Digest, Keccak256};

use crate::SigningError;

/// keccak256 of `data`, the hash used throughout Ethereum-style signing.
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    Keccak256::digest(data).into()
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Lower-case hex of `bytes` with a `0x` prefix.
pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Parses `0x` + 1..=64 hex digits as a big-endian integer, left-padded to 32
/// bytes. This is the form `eth_utils.to_hex(int)` emits: leading zeros dropped.
pub(crate) fn parse_hex_u256(text: &str, what: &'static str) -> Result<[u8; 32], SigningError> {
    let err = |reason| SigningError::InvalidHex { what, reason };
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .ok_or_else(|| err("missing 0x prefix"))?
        .as_bytes();
    if digits.is_empty() {
        return Err(err("no digits"));
    }
    if digits.len() > 64 {
        return Err(err("more than 64 hex digits"));
    }
    let mut out = [0u8; 32];
    // Walk from the least significant digit so odd lengths pad on the left.
    for (i, c) in digits.iter().rev().enumerate() {
        let n = nibble(*c).ok_or_else(|| err("non-hex character"))?;
        out[31 - i / 2] |= n << (4 * (i % 2));
    }
    Ok(out)
}

/// Minimal hex of a 32-byte big-endian integer (`0x0` for zero), matching what
/// the Python SDK puts on the wire for `r` and `s`.
fn minimal_hex(bytes: &[u8; 32]) -> String {
    let full = to_hex(bytes);
    let trimmed = full[2..].trim_start_matches('0');
    if trimmed.is_empty() {
        "0x0".to_owned()
    } else {
        format!("0x{trimmed}")
    }
}

/// A 20-byte account address.
///
/// Displayed, serialised and compared in lower case with a `0x` prefix, which
/// is how the API prints addresses. Parsing accepts any letter case.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Address([u8; 20]);

impl Address {
    /// Wraps 20 raw bytes.
    pub const fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// The 20 raw bytes, as they are appended to the L1 hash preimage.
    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// Parses `0x` + 40 hex digits (any case); `what` names the field in the error.
    pub fn parse_named(text: &str, what: &str) -> Result<Self, SigningError> {
        let err = || SigningError::InvalidAddress {
            what: what.to_owned(),
        };
        let digits = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))
            .ok_or_else(err)?
            .as_bytes();
        if digits.len() != 40 {
            return Err(err());
        }
        let mut out = [0u8; 20];
        for (byte, [hi, lo]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
            *byte = (nibble(*hi).ok_or_else(err)? << 4) | nibble(*lo).ok_or_else(err)?;
        }
        Ok(Self(out))
    }
}

impl FromStr for Address {
    type Err = SigningError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_named(s, "address")
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&to_hex(&self.0))
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Address({self})")
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(D::Error::custom)
    }
}

/// Which network an L1 action was signed for.
///
/// It becomes the `source` string of the phantom agent and is never sent on
/// the wire, so a server has to try both (see [`crate::recover_l1_candidates`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// Mainnet, `source = "a"`.
    Mainnet,
    /// Testnet, `source = "b"`. Official SDKs use this for any non-mainnet base URL.
    Testnet,
}

impl Source {
    /// The string hashed into the phantom agent: `"a"` or `"b"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mainnet => "a",
            Self::Testnet => "b",
        }
    }

    /// The `hyperliquidChain` value user-signed actions carry for this network.
    pub const fn hyperliquid_chain(self) -> &'static str {
        match self {
            Self::Mainnet => "Mainnet",
            Self::Testnet => "Testnet",
        }
    }
}

/// An ECDSA signature as carried in the `signature` field of an exchange request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Signature {
    /// `r`, big-endian, padded to 32 bytes.
    pub r: [u8; 32],
    /// `s`, big-endian, padded to 32 bytes.
    pub s: [u8; 32],
    /// Ethereum-style recovery value, always 27 or 28.
    pub v: u8,
}

impl Signature {
    /// Builds a signature from padded `r`, `s` and a `v` of 27 or 28
    /// (0 and 1 are accepted and stored as 27 and 28).
    pub fn new(r: [u8; 32], s: [u8; 32], v: u8) -> Result<Self, SigningError> {
        let v = match v {
            27 | 28 => v,
            0 | 1 => v + 27,
            other => return Err(SigningError::InvalidRecoveryId(other.to_string())),
        };
        Ok(Self { r, s, v })
    }

    /// Parses the wire object `{"r": "0x…", "s": "0x…", "v": 27}`.
    ///
    /// `r` and `s` may have 1 to 64 hex digits (clients drop leading zeros),
    /// with or without `0x`, and are left-padded. `v` must be a JSON number.
    pub fn from_value(value: &Value) -> Result<Self, SigningError> {
        let obj = value
            .as_object()
            .ok_or(SigningError::InvalidSignature("not an object"))?;
        let text = |key: &'static str, missing, not_string| {
            obj.get(key)
                .ok_or(SigningError::InvalidSignature(missing))?
                .as_str()
                .ok_or(SigningError::InvalidSignature(not_string))
        };
        // Hyperliquid accepts `r` and `s` without the `0x` prefix (testnet capture 41).
        let hex = |t: &str| -> String {
            if t.starts_with("0x") || t.starts_with("0X") {
                t.to_owned()
            } else {
                format!("0x{t}")
            }
        };
        let r = parse_hex_u256(
            &hex(text("r", "missing r", "r is not a string")?),
            "signature.r",
        )?;
        let s = parse_hex_u256(
            &hex(text("s", "missing s", "s is not a string")?),
            "signature.s",
        )?;
        let v = obj
            .get("v")
            .ok_or(SigningError::InvalidSignature("missing v"))?;
        if !v.is_number() {
            return Err(SigningError::InvalidSignature("v is not a number"));
        }
        let v = v
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| SigningError::InvalidRecoveryId(v.to_string()))?;
        Self::new(r, s, v)
    }

    /// The wire object, with `r` and `s` in the unpadded form the Python SDK
    /// sends and keys in `r, s, v` order.
    pub fn to_value(&self) -> Value {
        json!({ "r": minimal_hex(&self.r), "s": minimal_hex(&self.s), "v": self.v })
    }

    /// `r` as `0x` + 64 hex digits.
    pub fn r_hex(&self) -> String {
        to_hex(&self.r)
    }

    /// `s` as `0x` + 64 hex digits.
    pub fn s_hex(&self) -> String {
        to_hex(&self.s)
    }
}

impl Serialize for Signature {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Signature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(&value).map_err(D::Error::custom)
    }
}
