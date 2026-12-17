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
//! and maker fees and builder fees; position accounting; cross and isolated margin with margin
//! tiers; the placement margin check and the re-check when a resting order fills; reduce-only;
//! self-trade prevention; resting fills through the queue estimator of
//! `docs/spec/market-data-measurements.md` section 8 ([`queue`]); trigger (TP/SL) orders fired on
//! the mirrored mark price, with the `normalTpsl` and `positionTpsl` groupings; the liquidation
//! process ([`liquidation`]); hourly funding mirrored from mainnet; scheduled cancels; agent
//! wallets. The 80% price band, maximum order values, open-interest caps and `always_place` on
//! modify; perp fee tiers by 14-day volume with staking and referral discounts ([`limits`]).
//! Maker rebate tiers are not modelled (they depend on the exchange's maker volume).
//!
//! Spot pairs trade against token balances (fees in the token received, `Buy` / `Sell` fills);
//! every builder (HIP-3) perp dex is its own clearinghouse with its own collateral balance, and
//! its fees carry the deployer fee scale and growth-mode discount.
//!
//! Not modelled yet: TWAP, trailing stops, and rate-limit enforcement. ADL closes paper
//! counterparties only (the liquidator vault is not a paper account).
//!
//! Behaviour the spec marks UNVERIFIED is collected in [`policy`].

#![warn(missing_docs)]

pub mod challenge;
pub mod engine;
pub mod limits;
pub mod liquidation;
pub mod market;
pub mod outcome;
pub mod policy;
pub mod portfolio;
pub mod queue;
pub mod rules;
pub mod subaccount;
pub mod types;
pub mod vault;

pub use challenge::{Breach, Challenge, ChallengeRule, ChallengeRules};
pub use engine::{
    Account, Engine, EngineConfig, Position, Retention, SpotBalance, calibrated_queue_params,
    coin_dex,
};
pub use market::Market;
pub use outcome::OutcomeOp;
pub use policy::OversizedReduceOnly;
pub use queue::{QueueParams, QueueSource, QueueState};
pub use subaccount::SubAccountLink;
pub use types::*;
pub use vault::{HolderValue, Vault, VaultHolding};
