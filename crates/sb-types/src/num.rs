//! Number formatting for Hyperliquid's wire format.
//!
//! Two string forms exist and they are not interchangeable:
//!
//! - **Response form** ([`Num`]): what the server prints. Always has a decimal point, trailing
//!   zeros stripped: `"59122.0"`, `"0.0"`, `"0.070209"`.
//! - **Action form** ([`ActionNum`], [`float_to_wire`]): what clients sign. No trailing zeros and
//!   no trailing point: `"59122"`, `"0"`, `"0.070209"`. The exact text is part of the action hash.
//!
//! Also here: the price and size precision rules (5 significant figures, decimals bounded by
//! `szDecimals`).

use std::fmt;
use std::str::FromStr;

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Why a number could not be parsed or put on the wire.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NumError {
    /// The text is not a decimal number.
    #[error("not a decimal number: {0:?}")]
    Parse(String),
    /// The value needs more than 8 decimal places, which the SDK refuses to sign.
    #[error("float_to_wire causes rounding: {0}")]
    Rounding(Decimal),
}

/// Parses a decimal from wire text. Accepts plain (`"1.5"`, `"-0"`, `"100.0"`) and scientific
/// (`"1.231e-05"`) notation, because Python clients print small floats the second way. The sign
/// of a negative zero is preserved.
pub fn parse_decimal(s: &str) -> Result<Decimal, NumError> {
    let mut d = Decimal::from_str(s)
        .or_else(|_| Decimal::from_scientific(s))
        .map_err(|_| NumError::Parse(s.to_owned()))?;
    // Keep the sign of a negative zero: the Python SDK prints `-0.0` as `"-0"`.
    if d.is_zero() && s.trim_start().starts_with('-') {
        d.set_sign_negative(true);
    }
    Ok(d)
}

/// Formats a value the way Hyperliquid prints numbers in responses: trailing zeros stripped but
/// always at least one decimal place (`59122` -> `"59122.0"`, `0` -> `"0.0"`).
pub fn to_response_string(d: Decimal) -> String {
    let n = d.normalize();
    if n.is_zero() {
        "0.0".to_owned()
    } else if n.scale() == 0 {
        format!("{n}.0")
    } else {
        n.to_string()
    }
}

/// The official SDK's `float_to_wire`: the canonical string a client signs for a price or size.
///
/// Rounds to 8 decimals and fails with [`NumError::Rounding`] if that moved the value by `1e-12`
/// or more; otherwise prints without trailing zeros, trailing point or exponent. A negative zero
/// (or a negative value that rounds to zero) prints as `"-0"`, as the Python SDK does.
pub fn float_to_wire(x: Decimal) -> Result<String, NumError> {
    let rounded = x.round_dp_with_strategy(8, RoundingStrategy::MidpointNearestEven);
    if (rounded - x).abs() >= Decimal::new(1, 12) {
        return Err(NumError::Rounding(x));
    }
    if rounded.is_zero() {
        return Ok(if x.is_sign_negative() { "-0" } else { "0" }.to_owned());
    }
    Ok(rounded.normalize().to_string())
}

/// Which precision table a market uses. Builder-dex (HIP-3) perps count as [`MarketKind::Perp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarketKind {
    /// Perpetuals: prices have at most `6 - szDecimals` decimals.
    Perp,
    /// Spot: prices have at most `8 - szDecimals` decimals.
    Spot,
}

impl MarketKind {
    /// `MAX_DECIMALS` for this market kind (6 for perps, 8 for spot).
    pub fn max_decimals(self) -> u32 {
        match self {
            MarketKind::Perp => 6,
            MarketKind::Spot => 8,
        }
    }
}

/// Most significant figures a non-integer price may have.
pub const MAX_PRICE_SIG_FIGS: u32 = 5;

/// Most decimal places a price may have on a market with this `szDecimals`.
pub fn max_price_decimals(sz_decimals: u32, kind: MarketKind) -> u32 {
    kind.max_decimals().saturating_sub(sz_decimals)
}

/// Whether `px` satisfies the tick rule: an integer, or at most 5 significant figures and at most
/// `MAX_DECIMALS - szDecimals` decimal places. Checks precision only, not sign or range.
pub fn is_valid_price(px: Decimal, sz_decimals: u32, kind: MarketKind) -> bool {
    let n = px.normalize();
    if n.scale() == 0 {
        return true;
    }
    n.scale() <= max_price_decimals(sz_decimals, kind) && sig_figs(n) <= MAX_PRICE_SIG_FIGS
}

/// Rounds a price the way the SDK does for market orders: to 5 significant figures, then to
/// `MAX_DECIMALS - szDecimals` decimals. Like the SDK this also rounds integers above 5 digits
/// (`123456` -> `123460`), although such integers are valid as they are.
pub fn round_price(px: Decimal, sz_decimals: u32, kind: MarketKind) -> Decimal {
    let strategy = RoundingStrategy::MidpointNearestEven;
    let five = px
        .round_sf_with_strategy(MAX_PRICE_SIG_FIGS, strategy)
        .unwrap_or(px);
    five.round_dp_with_strategy(max_price_decimals(sz_decimals, kind), strategy)
        .normalize()
}

/// Whether `sz` has at most `szDecimals` decimal places.
pub fn is_valid_size(sz: Decimal, sz_decimals: u32) -> bool {
    sz.normalize().scale() <= sz_decimals
}

/// Rounds a size to `szDecimals` decimal places (half to even, as Python's `round`).
pub fn round_size(sz: Decimal, sz_decimals: u32) -> Decimal {
    sz.round_dp_with_strategy(sz_decimals, RoundingStrategy::MidpointNearestEven)
        .normalize()
}

/// Significant figures of a normalised decimal: the digit count of its mantissa.
fn sig_figs(n: Decimal) -> u32 {
    let mut m = n.mantissa().unsigned_abs();
    let mut digits = 1;
    while m >= 10 {
        m /= 10;
        digits += 1;
    }
    digits
}

/// A decimal that travels as a JSON string in the server's response form.
///
/// Serializes with [`to_response_string`], so a value built from any `Decimal` comes out exactly
/// as Hyperliquid would print it. Deserializes from a JSON string (plain or scientific).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Num(pub Decimal);

impl Num {
    /// Zero, printed as `"0.0"`.
    pub const ZERO: Num = Num(Decimal::ZERO);

    /// The wrapped value.
    pub fn get(self) -> Decimal {
        self.0
    }
}

impl From<Decimal> for Num {
    fn from(d: Decimal) -> Self {
        Num(d)
    }
}

impl From<Num> for Decimal {
    fn from(n: Num) -> Self {
        n.0
    }
}

impl fmt::Display for Num {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&to_response_string(self.0))
    }
}

impl FromStr for Num {
    type Err = NumError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_decimal(s).map(Num)
    }
}

impl Serialize for Num {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&to_response_string(self.0))
    }
}

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        parse_decimal(&s).map(Num).map_err(de::Error::custom)
    }
}

/// A price or size inside a signed action (`p`, `s`, `triggerPx`).
///
/// Keeps the client's text verbatim, because that text is what the action hash covers, and the
/// parsed value alongside it. Serializes the original text unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ActionNum {
    raw: String,
    value: Decimal,
}

impl ActionNum {
    /// Builds the canonical wire form of `value` (see [`float_to_wire`]).
    pub fn new(value: Decimal) -> Result<Self, NumError> {
        Ok(ActionNum {
            raw: float_to_wire(value)?,
            value,
        })
    }

    /// Wraps text received from a client. Fails if it is not a number.
    pub fn parse(raw: &str) -> Result<Self, NumError> {
        Ok(ActionNum {
            raw: raw.to_owned(),
            value: parse_decimal(raw)?,
        })
    }

    /// The text exactly as it appears on the wire.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The numeric value.
    pub fn value(&self) -> Decimal {
        self.value
    }

    /// The same value with the text Hyperliquid's server prints when it re-serializes a parsed
    /// action for hashing: no trailing zeros, no trailing point, no exponent, and `"0"` for any
    /// zero (the server is Rust: `float_to_string_for_hashing` maps `"-0"` to `"0"`,
    /// `exchange.md` 10). Unlike [`float_to_wire`] it never fails: a value with more than 8
    /// decimals keeps its digits. The `"-0"` and over-8-decimal edge cases are UNVERIFIED
    /// against Hyperliquid; `"50000.0"` -> `"50000"` is confirmed (testnet capture 21).
    pub fn canonical(&self) -> ActionNum {
        let raw = if self.value.is_zero() {
            "0".to_owned()
        } else {
            self.value.normalize().to_string()
        };
        ActionNum {
            raw,
            value: self.value,
        }
    }

    /// Whether the text is what [`float_to_wire`] would have produced. Official SDKs always send
    /// canonical text; `"100.0"` or `"1e3"` from a hand-rolled client is not canonical.
    pub fn is_canonical(&self) -> bool {
        float_to_wire(self.value).is_ok_and(|c| c == self.raw || (self.raw == "-0" && c == "0"))
    }
}

impl fmt::Display for ActionNum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl Serialize for ActionNum {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for ActionNum {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        let value = parse_decimal(&raw).map_err(de::Error::custom)?;
        Ok(ActionNum { raw, value })
    }
}
