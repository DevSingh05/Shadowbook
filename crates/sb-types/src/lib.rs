//! Hyperliquid wire types for Shadowbook.
//!
//! Serde types for the three public surfaces, plus number formatting. There is no logic here
//! beyond (de)serialization: every struct lists its fields in wire key order, decimals travel as
//! strings ([`Num`] in responses, [`ActionNum`] in signed actions), and keys the server omits
//! are skipped rather than written as `null`.
//!
//! - [`info`]: `POST /info` requests and a typed response per request type.
//! - [`exchange`]: the `POST /exchange` envelope, actions and responses.
//! - [`ws`]: websocket client messages, subscriptions and server frames.
//! - [`num`]: `float_to_wire`, response number formatting, price and size precision rules.
//! - [`compress`]: the base64 + raw-DEFLATE encoding of compressed websocket payloads.
//! - [`common`]: shapes shared between the surfaces (orders, fills, books, account state).
//!
//! Parsing is tolerant where the real server is (unknown keys are ignored, optional keys may be
//! missing, addresses in any case), so upstream market data keeps parsing when Hyperliquid adds
//! fields. Serializing is exact, so our own responses match the real ones key for key.

pub mod common;
pub mod compress;
pub mod exchange;
pub mod info;
pub mod num;
pub mod ws;

pub use common::{Cloid, HexAddress, OidOrCloid, Side};
pub use exchange::{Action, ExchangeRequest, ExchangeResponse, L1Action, UserSignedAction};
pub use info::{InfoRequest, InfoResponse};
pub use num::{ActionNum, MarketKind, Num, float_to_wire};
pub use ws::{ClientMessage, ServerMessage, Subscription};
