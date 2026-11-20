//! The error type shared by every function in this crate.

use thiserror::Error;

/// Everything that can go wrong while parsing, hashing, signing or recovering.
///
/// A signature that is well formed but made over different contents is *not* an
/// error: recovery simply yields some other address, exactly like the real
/// exchange. Errors are reserved for input that cannot be processed at all.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SigningError {
    /// A hex string was missing its `0x` prefix, was empty, too long, or held a
    /// non-hex character. `what` names the field.
    #[error("invalid hex in {what}: {reason}")]
    InvalidHex {
        /// The field being parsed, e.g. `signature.r`.
        what: &'static str,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// An address was not `0x` followed by exactly 40 hex digits.
    #[error("invalid address in {what}: expected 0x followed by 40 hex digits")]
    InvalidAddress {
        /// The field being parsed, e.g. `vaultAddress`.
        what: String,
    },
    /// The wire signature object was not `{r, s, v}` with the expected types.
    #[error("invalid signature object: {0}")]
    InvalidSignature(&'static str),
    /// `v` was not 27 or 28 (0 and 1 are tolerated as aliases).
    #[error("invalid signature v: expected 27 or 28, got {0}")]
    InvalidRecoveryId(String),
    /// The curve maths rejected the signature (r or s zero or out of range, or
    /// no public key exists for it).
    #[error("signature does not recover to a public key")]
    RecoveryFailed,
    /// The 32-byte private key is zero or not below the curve order.
    #[error("invalid private key")]
    InvalidPrivateKey,
    /// The action is not a JSON object, or has no string `type` field.
    #[error("invalid action: {0}")]
    InvalidAction(&'static str),
    /// The action contains a value msgpack encoding cannot represent the way
    /// the client SDKs do (for example an integer outside the i64/u64 range).
    #[error("action cannot be msgpack-encoded: {0}")]
    Unencodable(&'static str),
    /// A user-signed action is missing a field its EIP-712 type requires.
    #[error("user-signed action is missing field `{0}`")]
    MissingField(String),
    /// A field of a user-signed action has the wrong JSON type or range.
    #[error("user-signed action field `{field}` is not a valid {expected}")]
    InvalidField {
        /// Name of the offending field.
        field: String,
        /// The EIP-712 type it should have held.
        expected: &'static str,
    },
    /// The action type is signed with the L1 scheme (or is unknown), so no
    /// user-signed typed data exists for it.
    #[error("action type `{0}` is not a user-signed action")]
    NotUserSigned(String),
}
