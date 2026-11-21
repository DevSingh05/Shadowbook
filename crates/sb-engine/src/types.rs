//! Domain types of the engine: orders, commands, effects and views.
//!
//! These are not wire types. The server maps Hyperliquid JSON to [`Command`]s and maps
//! [`Effect`]s and views back to JSON. Numbers are exact decimals and are not rounded for display
//! here, except where rounding changes money (fees and funding payments).

use rust_decimal::Decimal;
use sb_core::{Address, Coin, Px, Side, Sz, TimeMs, Usd};
use serde::{Deserialize, Serialize};

use crate::policy;
use crate::queue::{QueueSource, QueueState};

/// An order id, allocated by the engine.
pub type Oid = u64;
/// A client order id: `0x` + 32 lowercase hex digits. The caller lower-cases it.
pub type Cloid = String;

/// Time in force of a limit order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tif {
    /// Match what crosses, rest the remainder.
    Gtc,
    /// Match what crosses, cancel the remainder.
    Ioc,
    /// Post only: rejected if it would match.
    Alo,
}

/// Which kind of trigger order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tpsl {
    /// Take profit.
    Tp,
    /// Stop loss.
    Sl,
}

/// The two order forms of the wire protocol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderKind {
    /// A limit order.
    Limit {
        /// Time in force.
        tif: Tif,
    },
    /// A trigger order. Accepted as input so the server can map it, rejected by this version.
    Trigger {
        /// Becomes a market order when triggered.
        is_market: bool,
        /// Mark price that triggers it.
        trigger_px: Px,
        /// Take profit or stop loss.
        tpsl: Tpsl,
    },
}

/// Order grouping of an order batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grouping {
    /// Independent orders.
    Na,
    /// Parent order with TP/SL children. Rejected by this version.
    NormalTpsl,
    /// TP/SL on the existing position. Rejected by this version.
    PositionTpsl,
}

/// A builder fee attached to an order batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderFee {
    /// The builder's address.
    pub builder: Address,
    /// Fee in tenths of a basis point of fill notional (`10` = 1 bp).
    pub fee: u32,
}

/// One order as the client asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRequest {
    /// Coin name, already resolved from the asset id.
    pub coin: Coin,
    /// Buy or sell.
    pub side: Side,
    /// Limit price.
    pub limit_px: Px,
    /// Size in base units.
    pub sz: Sz,
    /// May only shrink the position.
    pub reduce_only: bool,
    /// Limit or trigger.
    pub kind: OrderKind,
    /// Optional client order id.
    pub cloid: Option<Cloid>,
}

/// Refers to an order by either id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderRef {
    /// Engine order id.
    Oid(Oid),
    /// Client order id.
    Cloid(Cloid),
}

/// One element of a modify batch: cancel the target and place `order`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifyRequest {
    /// The order to replace.
    pub target: OrderRef,
    /// The replacement.
    pub order: OrderRequest,
}

/// Everything a caller can ask the engine to do for one account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// Place a batch of orders.
    Order {
        /// The orders, in request order.
        orders: Vec<OrderRequest>,
        /// Grouping of the batch.
        grouping: Grouping,
        /// Builder fee for every order of the batch.
        builder: Option<BuilderFee>,
    },
    /// Cancel orders by `(coin, oid)`.
    Cancel {
        /// The cancels, in request order.
        cancels: Vec<(Coin, Oid)>,
    },
    /// Cancel orders by `(coin, cloid)`.
    CancelByCloid {
        /// The cancels, in request order.
        cancels: Vec<(Coin, Cloid)>,
    },
    /// Replace one order.
    Modify(ModifyRequest),
    /// Replace several orders.
    BatchModify {
        /// The modifies, in request order.
        modifies: Vec<ModifyRequest>,
    },
    /// Change the leverage setting of one coin.
    UpdateLeverage {
        /// Coin name.
        coin: Coin,
        /// Cross (`true`) or isolated. Isolated is rejected by this version.
        is_cross: bool,
        /// New leverage, `1..=maxLeverage`.
        leverage: u32,
    },
    /// Cancel all open orders at `time`, or remove the schedule with `None`.
    ScheduleCancel {
        /// When to cancel everything.
        time: Option<TimeMs>,
    },
    /// Admin: create the account with `balance` (or the configured starting balance). No effect
    /// when the account already exists.
    CreateAccount {
        /// Starting balance; `None` uses the configuration.
        balance: Option<Usd>,
    },
    /// Admin: add USDC to the account (creating it empty first if needed).
    Fund {
        /// Amount to add, not negative.
        amount: Usd,
    },
    /// Admin: let `agent` sign for this account.
    RegisterAgent {
        /// The agent wallet.
        agent: Address,
    },
}

/// A command with the envelope the engine needs to schedule and answer it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    /// Echoed on the [`Effect::CommandResult`].
    pub request_id: u64,
    /// The account acted on (the master, not an agent).
    pub account: Address,
    /// Exchange time at which the command lands. Chosen by the caller's latency model.
    pub apply_at: TimeMs,
    /// What to do.
    pub command: Command,
    /// Transaction hash to put on taker fills. `None` makes the engine derive one.
    pub tx_hash: Option<String>,
}

/// Status of an order, with Hyperliquid's spelling available through [`OrderStatus::as_str`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum OrderStatus {
    Open,
    Filled,
    Canceled,
    Triggered,
    Rejected,
    MarginCanceled,
    SelfTradeCanceled,
    ReduceOnlyCanceled,
    ScheduledCancel,
    LiquidatedCanceled,
    OpenInterestCapCanceled,
    DelistedCanceled,
    SiblingFilledCanceled,
    TickRejected,
    MinTradeNtlRejected,
    PerpMarginRejected,
    ReduceOnlyRejected,
    BadAloPxRejected,
    IocCancelRejected,
    BadTriggerPxRejected,
    MarketOrderNoLiquidityRejected,
    OracleRejected,
    PerpMaxPositionRejected,
}

impl OrderStatus {
    /// The status string of `orderStatus` / `historicalOrders` (`info.md` 5.5).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Filled => "filled",
            Self::Canceled => "canceled",
            Self::Triggered => "triggered",
            Self::Rejected => "rejected",
            Self::MarginCanceled => "marginCanceled",
            Self::SelfTradeCanceled => "selfTradeCanceled",
            Self::ReduceOnlyCanceled => "reduceOnlyCanceled",
            Self::ScheduledCancel => "scheduledCancel",
            Self::LiquidatedCanceled => "liquidatedCanceled",
            Self::OpenInterestCapCanceled => "openInterestCapCanceled",
            Self::DelistedCanceled => "delistedCanceled",
            Self::SiblingFilledCanceled => "siblingFilledCanceled",
            Self::TickRejected => "tickRejected",
            Self::MinTradeNtlRejected => "minTradeNtlRejected",
            Self::PerpMarginRejected => "perpMarginRejected",
            Self::ReduceOnlyRejected => "reduceOnlyRejected",
            Self::BadAloPxRejected => "badAloPxRejected",
            Self::IocCancelRejected => "iocCancelRejected",
            Self::BadTriggerPxRejected => "badTriggerPxRejected",
            Self::MarketOrderNoLiquidityRejected => "marketOrderNoLiquidityRejected",
            Self::OracleRejected => "oracleRejected",
            Self::PerpMaxPositionRejected => "perpMaxPositionRejected",
        }
    }

    /// True while the order is on the book.
    pub fn is_open(self) -> bool {
        self == Self::Open
    }
}

/// Why an order was rejected. [`RejectReason::message`] is the exact Hyperliquid string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum RejectReason {
    Tick,
    MinTradeNtl,
    PerpMargin,
    ReduceOnly,
    /// Post-only order would have matched; carries the best bid and ask it saw.
    BadAloPx {
        bid: Option<Px>,
        ask: Option<Px>,
    },
    IocCancel,
    PerpMaxPosition,
    ZeroSize,
    InvalidSize,
    InvalidPrice,
    UnknownAsset,
    DuplicateCloid,
    TooManyOpenOrders,
    BuilderFee,
    TriggerUnsupported,
}

impl RejectReason {
    /// The per-order error string (`exchange.md` 13.1; unverified ones live in [`policy`]).
    pub fn message(&self) -> String {
        match self {
            Self::Tick => "Price must be divisible by tick size.".into(),
            Self::MinTradeNtl => "Order must have minimum value of $10.".into(),
            Self::PerpMargin => "Insufficient margin to place order.".into(),
            Self::ReduceOnly => "Reduce only order would increase position.".into(),
            Self::BadAloPx { bid, ask } => format!(
                "Post only order would have immediately matched, bbo was {}.",
                policy::bbo_string(*bid, *ask)
            ),
            Self::IocCancel => {
                "Order could not immediately match against any resting orders.".into()
            }
            Self::PerpMaxPosition => {
                "Order would cause position to exceed margin tier limit at current leverage".into()
            }
            Self::ZeroSize => policy::ERR_ZERO_SIZE.into(),
            Self::InvalidSize => policy::ERR_INVALID_SIZE.into(),
            Self::InvalidPrice => policy::ERR_INVALID_PRICE.into(),
            Self::UnknownAsset => policy::ERR_UNKNOWN_ASSET.into(),
            Self::DuplicateCloid => policy::ERR_DUPLICATE_CLOID.into(),
            Self::TooManyOpenOrders => policy::ERR_TOO_MANY_OPEN_ORDERS.into(),
            Self::BuilderFee => policy::ERR_BUILDER_FEE.into(),
            Self::TriggerUnsupported => policy::ERR_TRIGGER_UNSUPPORTED.into(),
        }
    }

    /// The terminal status the rejected order gets in `historicalOrders`.
    pub fn status(&self) -> OrderStatus {
        match self {
            Self::Tick => OrderStatus::TickRejected,
            Self::MinTradeNtl => OrderStatus::MinTradeNtlRejected,
            Self::PerpMargin => OrderStatus::PerpMarginRejected,
            Self::ReduceOnly => OrderStatus::ReduceOnlyRejected,
            Self::BadAloPx { .. } => OrderStatus::BadAloPxRejected,
            Self::IocCancel => OrderStatus::IocCancelRejected,
            Self::PerpMaxPosition => OrderStatus::PerpMaxPositionRejected,
            _ => OrderStatus::Rejected,
        }
    }
}

/// An order and its current state. Also the row type of every order view: `sz` is the remaining
/// size, `orig_sz` the original. Fields a non-trigger order always has on the wire
/// (`triggerCondition "N/A"`, `isTrigger false`, `triggerPx "0.0"`, `children []`,
/// `isPositionTpsl false`, `orderType "Limit"`) are constants the server fills in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    /// Order id.
    pub oid: Oid,
    /// Owning account.
    pub account: Address,
    /// Coin.
    pub coin: Coin,
    /// Side.
    pub side: Side,
    /// Limit price.
    pub limit_px: Px,
    /// Remaining size.
    pub sz: Sz,
    /// Original size.
    pub orig_sz: Sz,
    /// Reduce-only flag.
    pub reduce_only: bool,
    /// Time in force.
    pub tif: Tif,
    /// Client order id.
    pub cloid: Option<Cloid>,
    /// Builder fee charged on this order's fills.
    pub builder: Option<BuilderFee>,
    /// Placement time.
    pub timestamp: TimeMs,
    /// Current status.
    pub status: OrderStatus,
    /// Time of the last status change.
    pub status_timestamp: TimeMs,
    /// Queue estimate while the order rests; `None` before it rests.
    pub queue: Option<QueueState>,
}

/// How a resting fill was derived (ARCHITECTURE principle 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueFillInfo {
    /// The rule that brought the order to the front, or `TradeThrough` / `Resync`.
    pub source: QueueSource,
    /// Point estimate of the size ahead at the start of the block that filled.
    pub ahead: Option<Sz>,
    /// Optimistic bound at the start of that block.
    pub ahead_lo: Sz,
    /// Pessimistic bound at the start of that block; `None` = unknown.
    pub ahead_hi: Option<Sz>,
}

/// One fill, with every field of a Hyperliquid fill row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    /// Coin.
    pub coin: Coin,
    /// Execution price.
    pub px: Px,
    /// Executed size.
    pub sz: Sz,
    /// Side of this account's order.
    pub side: Side,
    /// Exchange time.
    pub time: TimeMs,
    /// Signed position before the fill.
    pub start_position: Sz,
    /// `Open Long`, `Close Short`, `Long > Short`, ...
    pub dir: String,
    /// Realised PnL of the closed part, gross of fees.
    pub closed_pnl: Usd,
    /// Transaction hash: the taker's.
    pub hash: String,
    /// Order id.
    pub oid: Oid,
    /// True when this account was the taker.
    pub crossed: bool,
    /// Exchange fee paid (negative = rebate), truncated to 6 decimals. Excludes `builder_fee`.
    pub fee: Usd,
    /// Trade id, unique per paper fill.
    pub tid: u64,
    /// Client order id of the order, if it had one.
    pub cloid: Option<Cloid>,
    /// Builder fee charged on top, when the order carried one and it is not zero.
    pub builder_fee: Option<Usd>,
    /// Always `"USDC"` for perps.
    pub fee_token: String,
    /// Estimator details; `Some` on resting (maker) fills only.
    pub queue: Option<QueueFillInfo>,
}

/// One hourly funding payment (`userFunding` row).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FundingPayment {
    /// Settlement time.
    pub time: TimeMs,
    /// Coin.
    pub coin: Coin,
    /// Signed change to the balance, 6 decimals; positive = received.
    pub usdc: Usd,
    /// Signed position at the settlement.
    pub szi: Sz,
    /// The hourly rate applied.
    pub funding_rate: Decimal,
}

/// Per-order result of an order or modify command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceStatus {
    /// The order rests with nothing filled.
    Resting {
        /// Order id.
        oid: Oid,
        /// Client order id.
        cloid: Option<Cloid>,
    },
    /// The order filled, fully or partly.
    Filled {
        /// Order id.
        oid: Oid,
        /// Total filled size.
        total_sz: Sz,
        /// Size-weighted average price.
        avg_px: Px,
        /// Client order id.
        cloid: Option<Cloid>,
    },
    /// The order was rejected.
    Error {
        /// Exact Hyperliquid message.
        message: String,
        /// The oid the rejected order got (it appears in historical orders), if any.
        oid: Option<Oid>,
    },
}

/// Per-cancel result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CancelStatus {
    /// Canceled.
    Success,
    /// Not canceled, with the exact Hyperliquid message.
    Error(String),
}

/// Result of one command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandOutcome {
    /// One status per order, in request order (response type `order`).
    Order(Vec<PlaceStatus>),
    /// One status per cancel, in request order (response type `cancel`).
    Cancel(Vec<CancelStatus>),
    /// One status per modify, in request order. Each success carries the new oid.
    Modify(Vec<PlaceStatus>),
    /// Success with no data (response type `default`).
    Default,
    /// Whole-request error (`{"status":"err","response":"..."}`).
    Error(String),
}

/// Something the engine wants an operator or the bot's owner to know.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Warning {
    /// The order is large relative to visible depth; the simulation cannot model market impact.
    LargeOrder {
        /// Order id.
        oid: Oid,
        /// Coin.
        coin: Coin,
        /// Order size.
        sz: Sz,
        /// Visible size on the side of the book the order interacts with.
        visible_sz: Sz,
    },
    /// The feed lost continuity; fills derived across the gap are tagged `Resync`.
    FeedGap {
        /// Affected coin, or all.
        coin: Option<Coin>,
        /// The feed's reason.
        reason: String,
    },
}

/// Everything the engine reports. The same inputs always give the same effects in the same order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    /// Answer to a submitted command.
    CommandResult {
        /// The submission's request id.
        request_id: u64,
        /// Account the command acted on.
        account: Address,
        /// Exchange time the command was applied.
        time_ms: TimeMs,
        /// The result.
        outcome: CommandOutcome,
    },
    /// An order changed status (one per change, like `orderUpdates`). The order carries the new
    /// status and its timestamp.
    OrderUpdate {
        /// The order after the change.
        order: Order,
    },
    /// A fill.
    Fill {
        /// Account that was filled.
        account: Address,
        /// The fill row.
        fill: Fill,
    },
    /// A funding payment.
    Funding {
        /// Account that paid or received.
        account: Address,
        /// The payment row.
        payment: FundingPayment,
    },
    /// A warning.
    Warning {
        /// Account concerned, if any.
        account: Option<Address>,
        /// The warning.
        warning: Warning,
    },
}

/// The four numbers of a margin summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarginSummary {
    /// `total_raw_usd + Σ szi × mark`.
    pub account_value: Usd,
    /// `Σ |szi| × mark`.
    pub total_ntl_pos: Usd,
    /// Net USDC cash.
    pub total_raw_usd: Usd,
    /// `Σ position margin used`.
    pub total_margin_used: Usd,
}

/// `cumFunding` of a position; positive = paid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CumFunding {
    /// Since the account first held the coin.
    pub all_time: Usd,
    /// Since the position was opened.
    pub since_open: Usd,
    /// Since the position size last changed.
    pub since_change: Usd,
}

/// One position of `clearinghouseState`. Leverage type is always cross in this version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionView {
    /// Coin.
    pub coin: Coin,
    /// Signed size.
    pub szi: Sz,
    /// Leverage setting.
    pub leverage: u32,
    /// Size-weighted average entry price.
    pub entry_px: Px,
    /// `|szi| × mark`.
    pub position_value: Usd,
    /// `szi × (mark − entry)`.
    pub unrealized_pnl: Usd,
    /// `unrealized_pnl / (|szi| × entry / leverage)`.
    pub return_on_equity: Decimal,
    /// Estimated liquidation price; `None` when the formula gives a non-positive price.
    pub liquidation_px: Option<Px>,
    /// `position_value / leverage`.
    pub margin_used: Usd,
    /// The asset's maximum leverage.
    pub max_leverage: u32,
    /// Funding paid.
    pub cum_funding: CumFunding,
}

/// `clearinghouseState`, recomputed from the latest mark prices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearinghouseState {
    /// Whole account.
    pub margin_summary: MarginSummary,
    /// Cross account; identical to `margin_summary` while only cross margin exists.
    pub cross_margin_summary: MarginSummary,
    /// `Σ maintenance margin` over cross positions.
    pub cross_maintenance_margin_used: Usd,
    /// What could be withdrawn.
    pub withdrawable: Usd,
    /// Non-zero positions, by coin name.
    pub asset_positions: Vec<PositionView>,
    /// Exchange time of the snapshot.
    pub time: TimeMs,
}

/// Volume of one UTC day (`userFees.dailyUserVlm`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyVolume {
    /// Days since the Unix epoch.
    pub day: u64,
    /// Taker volume.
    pub user_cross: Usd,
    /// Maker volume.
    pub user_add: Usd,
}

/// What `userFees` needs: the base schedule and the user's rates (equal at the base tier).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeView {
    /// Base perp taker rate.
    pub cross: Decimal,
    /// Base perp maker rate.
    pub add: Decimal,
    /// The user's perp taker rate.
    pub user_cross_rate: Decimal,
    /// The user's perp maker rate.
    pub user_add_rate: Decimal,
    /// Paper volume per UTC day, oldest first; days without volume are absent.
    pub daily_user_vlm: Vec<DailyVolume>,
}

/// What `userRateLimit` needs. Counters are reported, not enforced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitView {
    /// Cumulative traded notional.
    pub cum_vlm: Usd,
    /// Requests counted so far (a batch of `n` counts `n`).
    pub n_requests_used: u64,
    /// `10000 + floor(cum_vlm)`.
    pub n_requests_cap: u64,
    /// Always 0 in this version.
    pub n_requests_surplus: u64,
}
