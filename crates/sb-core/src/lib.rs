//! Shared domain types for Shadowbook.
//!
//! This crate is the contract between `sb-feed` (which produces [`MarketEvent`]s from Hyperliquid's
//! public data) and `sb-engine` (which consumes them). It holds no logic beyond small helpers and
//! does no I/O. Wire-format types live in `sb-types`; these are the internal, normalised forms.
//!
//! All times are exchange timestamps in milliseconds since the Unix epoch. Nothing here reads the
//! wall clock.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub mod l4;

pub use l4::{BookOrder, L4Book, OrderChange, OrderDiff};

/// A price. Exact decimal, never a float.
pub type Px = Decimal;
/// A size in base units. Exact decimal, never a float.
pub type Sz = Decimal;
/// A USDC amount.
pub type Usd = Decimal;
/// Exchange time in milliseconds since the Unix epoch.
pub type TimeMs = u64;
/// A coin name as Hyperliquid spells it: `"BTC"`, `"@107"` (spot), `"xyz:XYZ100"` (HIP-3).
pub type Coin = String;
/// A lower-cased `0x`-prefixed 20-byte address.
pub type Address = String;

/// Side of the book or of an order. Hyperliquid's wire form is `"B"` (bid/buy) and `"A"` (ask/sell).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    #[serde(rename = "B")]
    Bid,
    #[serde(rename = "A")]
    Ask,
}

impl Side {
    pub fn opposite(self) -> Self {
        match self {
            Side::Bid => Side::Ask,
            Side::Ask => Side::Bid,
        }
    }

    /// `+1` for a buy, `-1` for a sell. Multiply by size to get a signed position change.
    pub fn sign(self) -> Decimal {
        match self {
            Side::Bid => Decimal::ONE,
            Side::Ask => Decimal::NEGATIVE_ONE,
        }
    }

    pub fn is_buy(self) -> bool {
        self == Side::Bid
    }
}

/// One aggregated price level: total resting size and the number of orders making it up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub px: Px,
    pub sz: Sz,
    pub n: u32,
}

/// One tier of a margin table. A position's notional above `lower_bound` uses `max_leverage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarginTier {
    pub lower_bound: Usd,
    pub max_leverage: u32,
}

/// Static description of a market: a perp from Hyperliquid's `meta` (any dex) or a spot pair
/// from `spotMeta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetMeta {
    pub coin: Coin,
    /// The integer used in order actions (`a`). First-dex perps: index in the universe; builder
    /// dex perps: `100000 + dex index × 10000 + index`; spot: `10000 + spotMeta.universe[i].index`.
    pub asset_id: u32,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    /// Margin tiers, ascending by `lower_bound`. A single tier at 0 for simple assets.
    pub margin_tiers: Vec<MarginTier>,
    /// Asset can only be traded with isolated margin.
    pub only_isolated: bool,
    /// `marginMode: "noCross"`: isolated only, but margin may be removed (every isolated-only
    /// HIP-3 asset). An isolated-only asset without it is `strictIsolated` (`meta` docs:
    /// "strictIsolated means margin cannot be removed, noCross means only isolated margin
    /// allowed").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_cross: bool,
    pub is_delisted: bool,
    /// The two tokens of a spot pair; `None` for perps. Spot `sz_decimals` is the base token's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot: Option<SpotPairMeta>,
    /// Builder-dex (HIP-3) perps: `deployerFeeScale` from the dex's `meta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployer_fee_scale: Option<Decimal>,
    /// Builder-dex (HIP-3) perps: `growthMode: "enabled"` (fees and rebates × 0.1).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub growth_mode: bool,
    /// Perps: the dex's collateral token (`meta.collateralToken`; 0 = USDC). A unified account
    /// margins every USDC dex from one balance. 0 for spot pairs.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collateral_token: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl AssetMeta {
    /// The builder dex of a HIP-3 perp (`"xyz"` for `xyz:XYZ100`); `None` for first-dex perps
    /// and spot pairs.
    pub fn dex(&self) -> Option<&str> {
        dex_of(&self.coin)
    }

    /// True for a spot pair.
    pub fn is_spot(&self) -> bool {
        self.spot.is_some()
    }
}

/// The builder dex named by a coin string (`"xyz"` for `xyz:XYZ100`), `None` otherwise.
pub fn dex_of(coin: &str) -> Option<&str> {
    coin.split_once(':').map(|(d, _)| d)
}

/// One token of a spot pair, from `spotMeta.tokens`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotToken {
    /// `tokens[].index`.
    pub index: u32,
    /// Token name (`USDC`, `HYPE`).
    pub name: String,
    /// Decimal places allowed in sizes.
    pub sz_decimals: u32,
    /// Decimal places the token is stored with.
    pub wei_decimals: u32,
}

/// Base and quote token of a spot pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotPairMeta {
    /// The traded token.
    pub base: SpotToken,
    /// The token prices are quoted in.
    pub quote: SpotToken,
}

/// Everything the engine learns about the outside market arrives as one of these.
///
/// The feed must deliver events in non-decreasing `time_ms` order per coin, and for one block time
/// in the order: trades, then top of book, then the book snapshot. Book and top-of-book events
/// describe the state after that block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketEvent {
    /// Market metadata loaded or refreshed.
    Meta {
        time_ms: TimeMs,
        assets: Vec<AssetMeta>,
    },

    /// The full visible book (up to 20 levels a side), best price first on each side. The feed
    /// applies upstream diffs itself and always emits a complete snapshot.
    Book {
        coin: Coin,
        time_ms: TimeMs,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },

    /// Best bid and ask, per block. Finer-grained than [`MarketEvent::Book`] at the touch.
    Bbo {
        coin: Coin,
        time_ms: TimeMs,
        bid: Option<Level>,
        ask: Option<Level>,
    },

    /// One real execution: a resting order at `px` was hit for `sz`.
    Trade {
        coin: Coin,
        time_ms: TimeMs,
        px: Px,
        sz: Sz,
        /// Side of the taker. `Bid` means a buyer lifted an ask.
        aggressor: Side,
        tid: u64,
        hash: String,
    },

    /// Mark, oracle and mid prices plus the current funding rate for a coin.
    AssetCtx {
        coin: Coin,
        time_ms: TimeMs,
        mark_px: Px,
        oracle_px: Px,
        mid_px: Option<Px>,
        /// Current hourly funding rate estimate (informational; settlements use
        /// [`MarketEvent::FundingSettlement`]).
        funding: Decimal,
        open_interest: Sz,
    },

    /// An hourly funding settlement as it happened on mainnet. Positions pay
    /// `szi * oracle_px * rate` (longs pay when `rate` is positive).
    FundingSettlement {
        coin: Coin,
        time_ms: TimeMs,
        rate: Decimal,
        oracle_px: Px,
    },

    /// The feed lost continuity for `coin` (or for everything when `None`) and has resynchronised.
    /// Fills derived across the gap are less certain.
    Gap {
        coin: Option<Coin>,
        time_ms: TimeMs,
        reason: String,
    },

    /// Time passed with no market data. Lets the engine run timers (latency, cooldowns, expiries).
    Clock { time_ms: TimeMs },

    /// A HIP-4 outcome settled (`settledOutcome`): each share of side 0 (`#10o`, token `+10o`)
    /// pays `settle_fraction` of the quote token, each share of side 1 pays the rest.
    OutcomeSettled {
        time_ms: TimeMs,
        outcome: u64,
        settle_fraction: Decimal,
    },

    /// Every resting order of a coin, from an order-level source (a node's `l4Book`). Each side in
    /// priority order: best price first, then time. Sent once on (re)subscription; afterwards
    /// [`MarketEvent::OrderDiffs`] keeps it current. Only order-level sources send it.
    OrderBook {
        coin: Coin,
        time_ms: TimeMs,
        bids: Vec<BookOrder>,
        asks: Vec<BookOrder>,
    },

    /// One block's changes to the order-level book, in the order they happened. Delivered after
    /// the block's trades, which the feed derives from the same diffs.
    OrderDiffs {
        coin: Coin,
        time_ms: TimeMs,
        diffs: Vec<OrderDiff>,
    },
}

impl MarketEvent {
    pub fn time_ms(&self) -> TimeMs {
        match self {
            MarketEvent::Meta { time_ms, .. }
            | MarketEvent::Book { time_ms, .. }
            | MarketEvent::Bbo { time_ms, .. }
            | MarketEvent::Trade { time_ms, .. }
            | MarketEvent::AssetCtx { time_ms, .. }
            | MarketEvent::FundingSettlement { time_ms, .. }
            | MarketEvent::Gap { time_ms, .. }
            | MarketEvent::OrderBook { time_ms, .. }
            | MarketEvent::OrderDiffs { time_ms, .. }
            | MarketEvent::OutcomeSettled { time_ms, .. }
            | MarketEvent::Clock { time_ms } => *time_ms,
        }
    }

    pub fn coin(&self) -> Option<&str> {
        match self {
            MarketEvent::Book { coin, .. }
            | MarketEvent::Bbo { coin, .. }
            | MarketEvent::Trade { coin, .. }
            | MarketEvent::AssetCtx { coin, .. }
            | MarketEvent::FundingSettlement { coin, .. }
            | MarketEvent::OrderBook { coin, .. }
            | MarketEvent::OrderDiffs { coin, .. } => Some(coin),
            MarketEvent::Gap { coin, .. } => coin.as_deref(),
            MarketEvent::Meta { .. }
            | MarketEvent::Clock { .. }
            | MarketEvent::OutcomeSettled { .. } => None,
        }
    }
}
