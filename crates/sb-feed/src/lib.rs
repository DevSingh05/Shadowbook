//! `sb-feed`: Hyperliquid's public mainnet data as a stream of [`sb_core::MarketEvent`].
//!
//! The crate only ever reads public data: websocket market subscriptions and `POST /info`. It
//! never signs, never calls `/exchange` and never sends anything on a user's behalf.
//!
//! # Pieces
//!
//! - [`Feed::spawn`] starts the live feed and returns a [`FeedHandle`] plus the event stream.
//!   Coins are subscribed on demand with [`FeedHandle::subscribe`]; each gets the `l2` diff
//!   channel, `bbo`, `trades` and `activeAssetCtx` (and, by default, the slow `l2Book` channel
//!   as a cross-check). Meta is loaded over REST and refreshed; hourly funding settlements are
//!   polled from `fundingHistory`.
//! - [`replay::Replay`] / [`replay::spawn_replay`] read a recording and yield the events the
//!   live feed would have produced from those frames.
//! - [`core::FeedCore`] is the logic both share: it applies diffs, de-duplicates trades, orders
//!   events and decides when a book has to be resynced. It does no I/O and reads no clock.
//! - [`cache::MarketCache`] holds the latest book, bbo, context and recent trades per coin in
//!   wire types, so the server can answer market-data requests without an upstream round trip.
//!
//! # Guarantees on the event stream
//!
//! - Per coin, `time_ms` never decreases. Within one block time the order is trades, bbo, book.
//!   With a single upstream connection the stream is in practice ordered across coins too.
//! - Every `Book` is a full snapshot of up to 20 levels a side. A level's `n` is `0` when its
//!   order count is unknown, because diffs do not carry counts.
//! - `AssetCtx` frames carry no exchange time; they are stamped with the latest exchange time
//!   seen for their coin.
//! - `Clock` is emitted when nothing else was for [`config::CoreConfig::clock_interval_ms`],
//!   stamped conservatively behind local time (see [`config::CoreConfig::clock_margin_ms`]).
//! - Lost continuity is always announced with `Gap`: a reconnect (`coin: None`), a broken or
//!   diverged book, a stale coin, trades that could not be backfilled, a rejected coin.
//!
//! # Added delay
//!
//! Events are held for [`config::CoreConfig::reorder_delay_ms`] (150 ms by default) after their
//! frame arrives so they can be put in exchange-time order. Nothing else is delayed.
//!
//! # Approximations (UNVERIFIED upstream behaviour)
//!
//! - The oracle price of a funding settlement is taken from the asset context held just after
//!   the hour ([`funding`]).
//! - A zero-size entry in a diff is read as a removal ([`book::zero_size_removes_level`]).
//! - Margin table ids below 50 are implicit single tiers ([`meta::FIRST_EXPLICIT_MARGIN_TABLE_ID`]).

pub mod archive;
pub mod book;
pub mod cache;
pub mod config;
pub mod core;
pub mod error;
pub mod fast;
pub mod funding;
pub mod live;
pub mod meta;
pub mod replay;
pub mod rest;

pub use cache::{CoinCache, MarketCache};
pub use config::{CoreConfig, FeedConfig};
pub use error::FeedError;
pub use fast::{FastCtxs, LatestFrame};
pub use live::{Feed, FeedHandle, FeedStats};
pub use replay::{Pace, Replay, spawn_replay};
pub use rest::RestClient;
