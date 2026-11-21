//! The deterministic paper-exchange simulator of Shadowbook.
//!
//! [`Engine`] is a pure state machine: `(state, input) -> (state, effects)`. It does no I/O, reads
//! no clock and uses no randomness, so the same inputs in the same order always give bit-identical
//! state and effects, and the whole state is serde-serializable for snapshots and replay.
//!
//! # Shape
//!
//! - **Market input**: [`Engine::apply_event`] takes one [`sb_core::MarketEvent`] and returns the
//!   [`Effect`]s it caused.
//! - **Commands**: [`Engine::submit`] queues a [`Submission`] with the exchange time at which it
//!   lands (the latency model lives outside). It is applied when market time passes that time and
//!   answered by an [`Effect::CommandResult`] with the caller's request id.
//!   [`Engine::execute`] applies one immediately.
//! - **Effects**: command results, order updates (one per status change), fills, funding payments
//!   and warnings.
//! - **Views**: `clearinghouse_state`, `open_orders`, `order_status`, `fills`, `fills_by_time`,
//!   `historical_orders`, `funding_history`, `fees`, `rate_limit`, all by account address.
//!
//! The engine uses its own domain types, not wire types; the server maps both ways. Every
//! rejection carries the exact Hyperliquid message ([`RejectReason::message`]).
//!
//! # What is modelled
//!
//! Tick, lot and $10 validation; IOC, GTC and ALO limit orders against the mirrored book; taker
//! and maker fees and builder fees; position accounting; cross margin with margin tiers; the
//! placement margin check and the re-check when a resting order fills; reduce-only; self-trade
//! prevention; resting fills through the queue estimator of
//! `docs/spec/market-data-measurements.md` section 8 ([`queue`]); hourly funding mirrored from
//! mainnet; scheduled cancels; agent wallets.
//!
//! Not modelled yet: the liquidation process, trigger and TP/SL orders, isolated margin, TWAP,
//! spot, and rate-limit enforcement. Trigger orders and TP/SL groupings are rejected with a clear
//! message; maintenance margin and the liquidation price are computed and shown in views.
//!
//! Behaviour the spec marks UNVERIFIED is collected in [`policy`].

#![warn(missing_docs)]

pub mod engine;
pub mod market;
pub mod policy;
pub mod queue;
pub mod rules;
pub mod types;

pub use engine::{Account, Engine, EngineConfig, Position};
pub use market::Market;
pub use policy::OversizedReduceOnly;
pub use queue::{QueueSource, QueueState};
pub use types::*;
