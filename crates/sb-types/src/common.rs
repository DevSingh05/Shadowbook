//! Shapes shared by `/info` responses and websocket frames: addresses, book levels, candles,
//! orders, fills, asset contexts and account state.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;

pub use sb_core::Side;

use crate::num::Num;

/// `skip_serializing_if` helper for flags that are only ever sent as `true`.
pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

/// Why an address or client order id was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HexError {
    /// Not `0x` (optional for addresses) followed by 40 hex digits.
    #[error("invalid address: {0:?}")]
    Address(String),
    /// Not `0x` followed by 32 hex digits.
    #[error("invalid cloid: {0:?}")]
    Cloid(String),
}

/// A user or builder address in a request, parsed the way Hyperliquid parses it.
///
/// Accepts 40 hex digits in any letter case, with or without a lower-case `0x` prefix; rejects
/// `0X`, wrong lengths and non-hex text (the server answers those with a 422). Always stored and
/// serialized lower-case with `0x`, which is how the server echoes addresses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HexAddress(String);

impl HexAddress {
    /// Parses and lower-cases an address.
    pub fn parse(s: &str) -> Result<Self, HexError> {
        let hex = s.strip_prefix("0x").unwrap_or(s);
        if hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(HexAddress(format!("0x{}", hex.to_ascii_lowercase())))
        } else {
            Err(HexError::Address(s.to_owned()))
        }
    }

    /// The lower-case `0x…` form.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HexAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for HexAddress {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for HexAddress {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        HexAddress::parse(&s).map_err(de::Error::custom)
    }
}

/// A client order id used as a lookup key: `0x` + 32 hex digits, case-insensitive on input and
/// lower-case on output.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cloid(String);

impl Cloid {
    /// Parses and lower-cases a client order id.
    pub fn parse(s: &str) -> Result<Self, HexError> {
        match s.strip_prefix("0x") {
            Some(hex) if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Ok(Cloid(s.to_ascii_lowercase()))
            }
            _ => Err(HexError::Cloid(s.to_owned())),
        }
    }

    /// The lower-case `0x…` form.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Cloid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for Cloid {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Cloid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Cloid::parse(&s).map_err(de::Error::custom)
    }
}

/// An order looked up either by exchange order id (JSON number) or by client order id (string).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OidOrCloid {
    /// Exchange-assigned order id.
    Oid(u64),
    /// Client-assigned order id.
    Cloid(Cloid),
}

/// One aggregated book level as the server sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    /// Price.
    pub px: Num,
    /// Total resting size at the price.
    pub sz: Num,
    /// Number of resting orders making up the level.
    pub n: u32,
}

/// An order book snapshot: the `l2Book` info response, the `l2Book` channel payload and the
/// snapshot frame of the `l2` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L2Book {
    /// Coin string, echoing the request.
    pub coin: String,
    /// Block time of the state shown, ms.
    pub time: u64,
    /// `[bids, asks]`, best price first on each side, at most 20 levels each.
    pub levels: [Vec<Level>; 2],
    /// True (unaggregated) spread; present only when the request set `nSigFigs`. Seen in the
    /// captured fixtures, not described in the spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread: Option<Num>,
    /// Present (as `true`) only on websocket frames of a `fast:true` subscription.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fast: bool,
}

/// Candle bucket widths the server accepts. Anything else is a deserialization error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum CandleInterval {
    #[serde(rename = "1m")]
    M1,
    #[serde(rename = "3m")]
    M3,
    #[serde(rename = "5m")]
    M5,
    #[serde(rename = "15m")]
    M15,
    #[serde(rename = "30m")]
    M30,
    #[serde(rename = "1h")]
    H1,
    #[serde(rename = "2h")]
    H2,
    #[serde(rename = "4h")]
    H4,
    #[serde(rename = "8h")]
    H8,
    #[serde(rename = "12h")]
    H12,
    #[serde(rename = "1d")]
    D1,
    #[serde(rename = "3d")]
    D3,
    #[serde(rename = "1w")]
    W1,
    /// A fixed 30-day window, not a calendar month.
    #[serde(rename = "1M")]
    Mo1,
}

/// One OHLCV candle (`candleSnapshot` rows and `candle` channel frames).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candle {
    /// Open time, ms.
    #[serde(rename = "t")]
    pub open_time: u64,
    /// Close time, ms (next open minus one).
    #[serde(rename = "T")]
    pub close_time: u64,
    /// Coin.
    #[serde(rename = "s")]
    pub coin: String,
    /// Interval.
    #[serde(rename = "i")]
    pub interval: CandleInterval,
    /// Open price.
    #[serde(rename = "o")]
    pub open: Num,
    /// Close price.
    #[serde(rename = "c")]
    pub close: Num,
    /// High price.
    #[serde(rename = "h")]
    pub high: Num,
    /// Low price.
    #[serde(rename = "l")]
    pub low: Num,
    /// Volume in base units.
    #[serde(rename = "v")]
    pub volume: Num,
    /// Number of trades.
    #[serde(rename = "n")]
    pub trades: u64,
}

/// Live context of one perp: an element of `metaAndAssetCtxs[1]` and the `ctx` of the
/// `activeAssetCtx` channel. All ten keys are always present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpAssetCtx {
    /// Current hourly funding rate.
    pub funding: Num,
    /// Open interest in base units.
    pub open_interest: Num,
    /// Price 24 hours ago.
    pub prev_day_px: Num,
    /// 24h notional volume.
    pub day_ntl_vlm: Num,
    /// Premium; `null` on an empty book.
    pub premium: Option<Num>,
    /// Oracle price.
    pub oracle_px: Num,
    /// Mark price.
    pub mark_px: Num,
    /// Mid price; `null` when the book is not two-sided.
    pub mid_px: Option<Num>,
    /// `[bid, ask]` impact prices; `null` on an empty book.
    pub impact_pxs: Option<[Num; 2]>,
    /// 24h volume in base units.
    pub day_base_vlm: Num,
}

/// Live context of one spot pair: an element of `spotMetaAndAssetCtxs[1]` and the `ctx` of the
/// `activeSpotAssetCtx` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotAssetCtx {
    /// Price 24 hours ago (`"0.0"` if never traded).
    pub prev_day_px: Num,
    /// 24h notional volume.
    pub day_ntl_vlm: Num,
    /// Mark price.
    pub mark_px: Num,
    /// Mid price; `null` when the book is not two-sided.
    pub mid_px: Option<Num>,
    /// Circulating supply of the base token.
    pub circulating_supply: Num,
    /// Coin string (`@107`, `PURR/USDC`, `#…`). Join to the universe on this, never by position.
    pub coin: String,
    /// Total supply of the base token.
    pub total_supply: Num,
    /// 24h volume in base units.
    pub day_base_vlm: Num,
}

/// The short order row: `/info` `openOrders` and the `order` of websocket `orderUpdates`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BasicOrder {
    /// Coin.
    pub coin: String,
    /// `B` or `A`.
    pub side: Side,
    /// Limit price.
    pub limit_px: Num,
    /// Remaining size.
    pub sz: Num,
    /// Order id.
    pub oid: u64,
    /// Placement time, ms.
    pub timestamp: u64,
    /// Original size.
    pub orig_sz: Num,
    /// Client order id. The key is absent, not `null`, when the order has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloid: Option<String>,
}

/// The long order row with all 16 keys always present: `frontendOpenOrders`, `orderStatus`,
/// `historicalOrders` and the websocket `openOrders` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendOrder {
    /// Coin.
    pub coin: String,
    /// `B` or `A`.
    pub side: Side,
    /// Limit price.
    pub limit_px: Num,
    /// Remaining size (`"0.0"` once filled).
    pub sz: Num,
    /// Order id.
    pub oid: u64,
    /// Placement time, ms.
    pub timestamp: u64,
    /// `N/A`, `Price above 136.77`, `Price below 121.6` or `Triggered`.
    pub trigger_condition: String,
    /// Whether this is a trigger (TP/SL) order.
    pub is_trigger: bool,
    /// Trigger price; `"0.0"` when not a trigger order.
    pub trigger_px: Num,
    /// TP/SL children attached to this order.
    pub children: Vec<FrontendOrder>,
    /// Whether this is a position-level TP/SL.
    pub is_position_tpsl: bool,
    /// Reduce-only flag.
    pub reduce_only: bool,
    /// `Limit`, `Market`, `Stop Market`, `Take Profit Market`, `Stop Limit`, `Take Profit Limit`.
    pub order_type: String,
    /// Original size.
    pub orig_sz: Num,
    /// `Gtc`, `Alo`, `Ioc`, `FrontendMarket`, `LiquidationMarket`, or `null` on an untriggered
    /// trigger order.
    pub tif: Option<String>,
    /// Client order id; the key is always present here and `null` when unset.
    pub cloid: Option<String>,
}

/// Lifecycle state of an order as reported by `orderStatus`, `historicalOrders` and
/// `orderUpdates`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(missing_docs)]
pub enum OrderStatus {
    Open,
    Filled,
    Canceled,
    Triggered,
    Rejected,
    MarginCanceled,
    VaultWithdrawalCanceled,
    OpenInterestCapCanceled,
    SelfTradeCanceled,
    ReduceOnlyCanceled,
    SiblingFilledCanceled,
    DelistedCanceled,
    LiquidatedCanceled,
    ScheduledCancel,
    TickRejected,
    MinTradeNtlRejected,
    PerpMarginRejected,
    ReduceOnlyRejected,
    BadAloPxRejected,
    IocCancelRejected,
    BadTriggerPxRejected,
    MarketOrderNoLiquidityRejected,
    PositionIncreaseAtOpenInterestCapRejected,
    PositionFlipAtOpenInterestCapRejected,
    TooAggressiveAtOpenInterestCapRejected,
    OpenInterestIncreaseRejected,
    InsufficientSpotBalanceRejected,
    OracleRejected,
    PerpMaxPositionRejected,
}

/// An order together with its status: a `historicalOrders` row and the body of `orderStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderWithStatus<O = FrontendOrder> {
    /// The order row.
    pub order: O,
    /// Its state at `status_timestamp`.
    pub status: OrderStatus,
    /// When the state was entered, ms.
    pub status_timestamp: u64,
}

/// Liquidation details attached to a fill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FillLiquidation {
    /// Address that was liquidated.
    pub liquidated_user: String,
    /// Mark price at liquidation.
    pub mark_px: Num,
    /// `market` or another method name.
    pub method: String,
}

/// One fill: rows of `userFills`, `userFillsByTime`, and of the websocket `userFills` and `user`
/// channels. Field order is the wire order: optional `builderFee` after `fee`, optional `cloid`
/// and `liquidation` between `tid` and `feeToken`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fill {
    /// Coin.
    pub coin: String,
    /// Fill price.
    pub px: Num,
    /// Fill size.
    pub sz: Num,
    /// `B` or `A`: the user's side.
    pub side: Side,
    /// Block time, ms.
    pub time: u64,
    /// Signed position before the fill (base balance for spot).
    pub start_position: Num,
    /// `Open Long`, `Close Short`, `Long > Short`, `Buy`, `Sell`, …
    pub dir: String,
    /// Realised PnL of the closed part.
    pub closed_pnl: Num,
    /// Transaction hash, `0x` + 64 hex.
    pub hash: String,
    /// Order id.
    pub oid: u64,
    /// `true` when the user was the taker.
    pub crossed: bool,
    /// Fee in `fee_token`, the builder fee included; negative for rebates.
    pub fee: Num,
    /// The builder's share of `fee`; absent when zero. Mainnet puts it right after `fee`
    /// (live fills, 2026-12-16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_fee: Option<Num>,
    /// Trade id.
    pub tid: u64,
    /// Client order id; absent when the order had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloid: Option<String>,
    /// Present on liquidation fills only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation: Option<FillLiquidation>,
    /// Token the fee was charged in.
    pub fee_token: String,
    /// TWAP id; always present, `null` for ordinary fills.
    pub twap_id: Option<u64>,
}

/// Margin totals of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarginSummary {
    /// Account equity.
    pub account_value: Num,
    /// Total notional of open positions.
    pub total_ntl_pos: Num,
    /// Raw USD balance.
    pub total_raw_usd: Num,
    /// Margin in use.
    pub total_margin_used: Num,
}

/// Leverage setting of a position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Leverage {
    /// Cross margin.
    Cross {
        /// Leverage multiple.
        value: u32,
    },
    /// Isolated margin.
    Isolated {
        /// Leverage multiple.
        value: u32,
        /// USD allocated to the position.
        raw_usd: Num,
    },
}

/// Funding paid or received by a position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CumFunding {
    /// Since the account first held the coin.
    pub all_time: Num,
    /// Since the position was opened.
    pub since_open: Num,
    /// Since the position size last changed.
    pub since_change: Num,
}

/// One open perp position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    /// Coin.
    pub coin: String,
    /// Signed size.
    pub szi: Num,
    /// Leverage setting.
    pub leverage: Leverage,
    /// Average entry price.
    pub entry_px: Num,
    /// Notional value at mark.
    pub position_value: Num,
    /// Unrealised PnL.
    pub unrealized_pnl: Num,
    /// Unrealised PnL over margin.
    pub return_on_equity: Num,
    /// Liquidation price, `null` when none exists.
    pub liquidation_px: Option<Num>,
    /// Margin used by the position.
    pub margin_used: Num,
    /// Maximum leverage of the asset.
    pub max_leverage: u32,
    /// Funding totals.
    pub cum_funding: CumFunding,
}

/// Position mode tag. Only `oneWay` exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PositionType {
    /// One net position per coin.
    #[default]
    OneWay,
}

/// Wrapper the server puts around each position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetPosition {
    /// Always `oneWay`.
    #[serde(rename = "type")]
    pub kind: PositionType,
    /// The position.
    pub position: Position,
}

/// Perp account state: the `clearinghouseState` info response and the inner object of the
/// websocket channel of the same name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearinghouseState {
    /// Totals across cross and isolated positions.
    pub margin_summary: MarginSummary,
    /// Totals for cross positions only.
    pub cross_margin_summary: MarginSummary,
    /// Maintenance margin used by cross positions.
    pub cross_maintenance_margin_used: Num,
    /// Amount that can be withdrawn.
    pub withdrawable: Num,
    /// Non-zero positions only.
    pub asset_positions: Vec<AssetPosition>,
    /// Server time, ms.
    pub time: u64,
}

/// One spot token balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotBalance {
    /// Token name (`USDC`, `HYPE`).
    pub coin: String,
    /// Token index.
    pub token: u32,
    /// Total balance.
    pub total: Num,
    /// Part reserved by open orders.
    pub hold: Num,
    /// Entry notional.
    pub entry_ntl: Num,
}

/// Spot account state: the `spotClearinghouseState` info response and the `spotState` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotClearinghouseState {
    /// Token balances; empty for an unused address.
    pub balances: Vec<SpotBalance>,
    /// `[token, amount]` pairs; the key is absent for most users.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_to_available_after_maintenance: Option<Vec<(u32, Num)>>,
}

/// A JSON value whose shape the spec could not verify. Kept opaque so parsing never fails on it.
pub type Unverified = Value;
