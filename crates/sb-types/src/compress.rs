//! The compressed payload encoding used by the `l2` (`{"c": …}`) and `fastAssetCtxs` websocket
//! channels: JSON, raw DEFLATE (no zlib header), then standard base64.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Largest decompressed payload accepted, so a hostile frame cannot exhaust memory.
pub const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// Why a compressed payload could not be decoded or encoded.
#[derive(Debug, thiserror::Error)]
pub enum CompressError {
    /// The text is not valid base64.
    #[error("invalid base64: {0}")]
    Base64(#[from] base64::DecodeError),
    /// The bytes are not a valid DEFLATE stream, or inflate past [`MAX_DECOMPRESSED_BYTES`].
    #[error("invalid deflate stream: {0}")]
    Inflate(String),
    /// The inflated bytes are not the expected JSON (or the value could not be serialized).
    #[error("invalid json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Decodes base64 + raw DEFLATE into the JSON text it carries.
pub fn decode_bytes(b64: &str) -> Result<Vec<u8>, CompressError> {
    let packed = STANDARD.decode(b64)?;
    miniz_oxide::inflate::decompress_to_vec_with_limit(&packed, MAX_DECOMPRESSED_BYTES)
        .map_err(|e| CompressError::Inflate(e.to_string()))
}

/// Decodes base64 + raw DEFLATE + JSON into `T` (for example [`crate::ws::L2Diff`]).
pub fn decode<T: DeserializeOwned>(b64: &str) -> Result<T, CompressError> {
    Ok(serde_json::from_slice(&decode_bytes(b64)?)?)
}

/// Encodes a value as compact JSON, raw DEFLATE, then base64. The result decodes to the same
/// value but is not byte-identical to what Hyperliquid's compressor would emit.
pub fn encode<T: Serialize>(value: &T) -> Result<String, CompressError> {
    let json = serde_json::to_vec(value)?;
    Ok(STANDARD.encode(miniz_oxide::deflate::compress_to_vec(&json, 6)))
}
