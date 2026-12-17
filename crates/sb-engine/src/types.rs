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
    /// A trigger order: rests untriggered until the mark price crosses `trigger_px`
    /// (trading-rules 2.3), then becomes a market-style IOC or a limit order at `limit_px`.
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
    /// First order is the parent, the following reduce-only trigger orders are its children
    /// (trading-rules 2.5).
    NormalTpsl,
    /// Reduce-only trigger orders attached to the existing position; size `0` means the whole
    /// position at trigger time.
    PositionTpsl,
    /// Independent orders paying Hyperliquid's priority fee at rate `p / 1e8`. Every order must be
    /// IOC, or every order a non-reduce-only ALO limit. An ALO jumps the part of its level placed
    /// within the last 400 ms; the fee itself is not charged, since it comes out of staked HYPE.
    Priority(u64),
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
    /// `always_place` (`exchange.md` 11.5): place the replacement even when the target is no
    /// longer open. Without it the replacement must be passive (see
    /// [`policy::MODIFY_PASSIVE_WITHOUT_ALWAYS_PLACE`]).
    #[serde(default)]
    pub always_place: bool,
}

/// One balance of an account: a perp dex's cross collateral or the spot balances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pool {
    /// The clearinghouse of a perp dex: `""` is the first dex, otherwise a builder dex name.
    Perp(String),
    /// Spot balances.
    Spot,
}

/// Account mode (`userAbstraction`). Portfolio margin is not modelled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Abstraction {
    /// Never set: standard mode, reported as `"default"`.
    #[default]
    Default,
    /// Standard mode chosen explicitly, reported as `"disabled"`.
    Disabled,
    /// Unified account: one USDC balance for spot and first-dex cross margin, reported as
    /// `"unifiedAccount"`. Free spot USDC is swept into the cross balance after every command
    /// and event, and the cross balance tops up spot USDC before an order that may spend it.
    Unified,
}

impl Abstraction {
    /// The `userAbstraction` wire string.
    pub fn wire(self) -> &'static str {
        match self {
            Abstraction::Default => "default",
            Abstraction::Disabled => "disabled",
            Abstraction::Unified => "unifiedAccount",
        }
    }

    /// `true` for [`Abstraction::Default`] (left out of serialized state).
    pub fn is_default_mode(&self) -> bool {
        *self == Abstraction::Default
    }
}

/// A spot token by name and `spotMeta` index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRef {
    /// Token name (`USDC`).
    pub name: String,
    /// `spotMeta.tokens[].index`.
    pub index: u32,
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
    /// Change the leverage setting and margin mode of one coin.
    UpdateLeverage {
        /// Coin name.
        coin: Coin,
        /// Cross (`true`) or isolated (`false`).
        is_cross: bool,
        /// New leverage, `1..=maxLeverage`.
        leverage: u32,
    },
    /// Add (positive) or remove (negative) USDC from the isolated margin of the open isolated
    /// position in `coin` (`updateIsolatedMargin`; the wire's `ntli` divided by 1e6).
    UpdateIsolatedMargin {
        /// Coin name.
        coin: Coin,
        /// Signed amount in USDC.
        amount: Usd,
    },
    /// Add isolated margin to the open isolated position in `coin` until its margin is
    /// `notional / leverage` at the mark (`topUpIsolatedOnlyMargin`; never removes margin).
    TopUpIsolatedOnlyMargin {
        /// Coin name.
        coin: Coin,
        /// Target leverage, `1..=maxLeverage`; not necessarily an integer.
        leverage: Decimal,
    },
    /// `reserveRequestWeight`: buy `weight` extra requests at [`policy::RESERVE_REQUEST_COST`]
    /// each from the perp balance, for the signer or for `destination`.
    ReserveRequestWeight {
        /// Requests to reserve.
        weight: u64,
        /// The account credited; `None` is the signer.
        destination: Option<Address>,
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
    /// Admin: the account's fee discounts (trading-rules 7.1). `None` leaves a value unchanged.
    SetFeeDiscounts {
        /// HYPE staked, for the staking discount tier.
        hype_staked: Option<Decimal>,
        /// A referral code is set (4% off for the first $25M of volume).
        referred: Option<bool>,
    },
    /// Admin, not tied to the account it is sent for: the coins at their open-interest cap,
    /// mirrored from mainnet's `perpsAtOpenInterestCap` (trading-rules 4.3). Replaces the list.
    SetOpenInterestCapped {
        /// Coin names.
        coins: Vec<Coin>,
    },
    /// Admin, not tied to the account it is sent for: accept only ALO orders for the next `ms`
    /// milliseconds, as mainnet does "immediately after a network upgrade". `0` ends the window.
    SetPostOnlyWindow {
        /// Length of the window from now.
        ms: u64,
    },
    /// Admin: add USDC to the account (creating it empty first if needed).
    Fund {
        /// Amount to add, not negative.
        amount: Usd,
    },
    /// Start a TWAP (`twapOrder`).
    TwapOrder {
        /// Coin.
        coin: Coin,
        /// Buy or sell.
        side: Side,
        /// Total size.
        sz: Sz,
        /// Every slice is reduce-only.
        reduce_only: bool,
        /// Running time in minutes.
        minutes: u64,
        /// Vary slice sizes by up to ±20%.
        randomize: bool,
    },
    /// Stop a running TWAP (`twapCancel`).
    TwapCancel {
        /// Coin the TWAP trades.
        coin: Coin,
        /// TWAP id.
        twap_id: u64,
    },
    /// Place a trailing stop (`trailingStop`): `order` is a stop-market trigger whose trigger
    /// price the engine sets and then moves with the mark.
    TrailingStop {
        /// The order: coin, side, size, reduce-only.
        order: OrderRequest,
        /// Distance behind the best mark.
        retracement: Retracement,
        /// Mark price that starts the trailing; `None` starts it at once.
        activation_px: Option<Px>,
    },
    /// `userSetAbstraction`: the account's mode.
    SetAbstraction {
        /// The new mode.
        mode: Abstraction,
    },
    /// Move a token between this account's balances: `usdClassTransfer` (USDC, first perp dex
    /// and spot) and `sendAsset` to oneself (any dex's collateral token). The server checks
    /// that `token` is the collateral of every perp dex named.
    Transfer {
        /// Where the amount leaves.
        from: Pool,
        /// Where it arrives.
        to: Pool,
        /// The token moved.
        token: TokenRef,
        /// Amount, positive.
        amount: Decimal,
    },
    /// Admin: let `agent` sign for this account.
    RegisterAgent {
        /// The agent wallet.
        agent: Address,
    },
    /// Admin: the account's prop-firm challenge rules ([`crate::challenge`]). Rules start a new
    /// challenge at the current equity (and unlock a locked account); `None` or empty rules
    /// remove it.
    SetChallengeRules {
        /// The rules.
        rules: Option<crate::challenge::ChallengeRules>,
    },
    /// `userOutcome`: a HIP-4 share conversion ([`crate::outcome`]).
    UserOutcome {
        /// The conversion.
        op: crate::outcome::OutcomeOp,
    },
    /// `createSubAccount`: open the empty sub-account `sub` of this account
    /// ([`crate::subaccount`]). The caller picks the address.
    CreateSubAccount {
        /// The new sub-account's address.
        sub: Address,
        /// Its name.
        name: String,
    },
    /// `subAccountModify`: rename this account's sub-account `sub`.
    RenameSubAccount {
        /// The sub-account.
        sub: Address,
        /// Its new name.
        name: String,
    },
    /// `subAccountTransfer` (USDC of the first perp dex) and `subAccountSpotTransfer` (a spot
    /// token): move `amount` between this account and its sub-account `sub`.
    SubAccountTransfer {
        /// The sub-account.
        sub: Address,
        /// `true` moves from this account to the sub-account, `false` back.
        is_deposit: bool,
        /// The balance both sides move it in.
        pool: Pool,
        /// The token moved.
        token: TokenRef,
        /// Amount, positive.
        amount: Decimal,
    },
    /// `createVault`: open the vault `vault` led by this account with `initial` USDC of its
    /// own ([`crate::vault`]). The caller picks the address.
    CreateVault {
        /// The new vault's address.
        vault: Address,
        /// Name.
        name: String,
        /// Description.
        description: String,
        /// The leader's first deposit, USDC.
        initial: Decimal,
    },
    /// `vaultTransfer`: deposit USDC of the first perp dex into `vault`, or withdraw.
    VaultTransfer {
        /// The vault.
        vault: Address,
        /// `true` deposits.
        is_deposit: bool,
        /// USDC, positive. A withdrawal pays exactly this.
        amount: Decimal,
    },
    /// `vaultModify` by the leader; `None` keeps a setting.
    VaultModify {
        /// The vault.
        vault: Address,
        /// Whether others may deposit.
        allow_deposits: Option<bool>,
        /// The close-on-withdraw flag.
        always_close_on_withdraw: Option<bool>,
    },
    /// `vaultDistribute` by the leader: pay `amount` USDC to all holders pro rata.
    VaultDistribute {
        /// The vault.
        vault: Address,
        /// USDC, positive.
        amount: Decimal,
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
    VaultWithdrawalCanceled,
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
    InsufficientSpotBalanceRejected,
    PositionIncreaseAtOpenInterestCapRejected,
    PositionFlipAtOpenInterestCapRejected,
    TooAggressiveAtOpenInterestCapRejected,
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
            Self::VaultWithdrawalCanceled => "vaultWithdrawalCanceled",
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
            Self::InsufficientSpotBalanceRejected => "insufficientSpotBalanceRejected",
            Self::PositionIncreaseAtOpenInterestCapRejected => {
                "positionIncreaseAtOpenInterestCapRejected"
            }
            Self::PositionFlipAtOpenInterestCapRejected => "positionFlipAtOpenInterestCapRejected",
            Self::TooAggressiveAtOpenInterestCapRejected => {
                "tooAggressiveAtOpenInterestCapRejected"
            }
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
    /// A builder fee above the venue's cap.
    BuilderFeeTooHigh,
    /// A non-ALO order during a post-only window.
    PostOnlyWindow,
    /// A trigger order whose condition already holds at the current mark price.
    BadTriggerPx,
    /// A server-side market order (triggered TP/SL) found no liquidity within its bound.
    MarketOrderNoLiquidity,
    /// A `normalTpsl` child whose parent was rejected or canceled unfilled.
    ParentNotPlaced,
    /// Spot order below 10 units of the quote token; carries the quote token's name.
    MinTradeSpotNtl(String),
    /// Spot order the balance (less what open orders hold) cannot cover.
    InsufficientSpotBalance,
    /// Order value above the cap of trading-rules 4.2.
    MaxOrderValue {
        cap: Usd,
    },
    /// Would grow (`flip: false`) or flip a position in a coin at its open-interest cap (4.3).
    OiCapIncrease {
        flip: bool,
    },
    /// Priced more aggressively than the oracle in a coin at its open-interest cap (4.3).
    OiCapAggressive,
    /// A modify without `always_place` whose replacement is a trigger or IOC order.
    ModifyNeedsAlwaysPlace,
    /// A vault ordering anything but a validator-operated perp.
    VaultMarket,
    /// A reduce-only order on a spot pair.
    SpotReduceOnly,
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
            Self::VaultMarket => policy::ERR_VAULT_MARKET.into(),
            Self::SpotReduceOnly => policy::ERR_SPOT_REDUCE_ONLY.into(),
            Self::DuplicateCloid => policy::ERR_DUPLICATE_CLOID.into(),
            Self::TooManyOpenOrders => policy::ERR_TOO_MANY_OPEN_ORDERS.into(),
            Self::BuilderFee => policy::ERR_BUILDER_FEE.into(),
            Self::BuilderFeeTooHigh => policy::ERR_BUILDER_FEE_TOO_HIGH.into(),
            Self::PostOnlyWindow => policy::ERR_POST_ONLY_WINDOW.into(),
            Self::BadTriggerPx => "Invalid TP/SL price.".into(),
            Self::MarketOrderNoLiquidity => "No liquidity available for market order.".into(),
            Self::ParentNotPlaced => policy::ERR_PARENT_NOT_PLACED.into(),
            Self::MinTradeSpotNtl(quote) => format!("Order must have minimum value of 10 {quote}."),
            Self::InsufficientSpotBalance => policy::ERR_INSUFFICIENT_SPOT_BALANCE.into(),
            Self::MaxOrderValue { cap } => policy::err_max_order_value(*cap),
            Self::OiCapIncrease { .. } => policy::ERR_OI_CAP_INCREASE.into(),
            Self::OiCapAggressive => policy::ERR_OI_CAP_AGGRESSIVE.into(),
            Self::ModifyNeedsAlwaysPlace => policy::ERR_MODIFY_NEEDS_ALWAYS_PLACE.into(),
        }
    }

    /// The live server appends ` asset=<id>` to these errors. Captured on testnet for reduce-only,
    /// minimum value, IOC no-match and missing-cancel (tickwright research notes, 2026-10), and in
    /// client reports for margin (`asset=15`) and TP/SL price (`asset=0`). A captured post-only
    /// error has no suffix; the tick error has no capture either way.
    pub fn has_asset_suffix(&self) -> bool {
        matches!(
            self,
            Self::ReduceOnly
                | Self::MinTradeNtl
                | Self::IocCancel
                | Self::PerpMargin
                | Self::BadTriggerPx
        )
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
            Self::BadTriggerPx => OrderStatus::BadTriggerPxRejected,
            Self::MarketOrderNoLiquidity => OrderStatus::MarketOrderNoLiquidityRejected,
            Self::MinTradeSpotNtl(_) => OrderStatus::MinTradeNtlRejected,
            Self::InsufficientSpotBalance => OrderStatus::InsufficientSpotBalanceRejected,
            Self::OiCapIncrease { flip: false } => {
                OrderStatus::PositionIncreaseAtOpenInterestCapRejected
            }
            Self::OiCapIncrease { flip: true } => {
                OrderStatus::PositionFlipAtOpenInterestCapRejected
            }
            Self::OiCapAggressive => OrderStatus::TooAggressiveAtOpenInterestCapRejected,
            _ => OrderStatus::Rejected,
        }
    }
}

/// The trigger part of a trigger order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerState {
    /// Becomes a market-style IOC (true) or a limit order at `limit_px` (false).
    pub is_market: bool,
    /// Mark price that triggers it.
    pub trigger_px: Px,
    /// Take profit or stop loss.
    pub tpsl: Tpsl,
    /// Set once the mark price crossed `trigger_px`.
    pub triggered: bool,
    /// A trailing stop's state: `trigger_px` follows the mark (`trailingStop` action).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trailing: Option<Trailing>,
}

/// How far a trailing stop's trigger sits behind the best mark price.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Retracement {
    /// A fraction of the best mark (`"1%"` on the wire is `0.01`).
    Pct(Decimal),
    /// A fixed price distance.
    Px(Px),
}

/// A trailing stop: a stop-market order whose trigger follows the highest mark since activation
/// (a sell) or the lowest (a buy), and never moves back (order-types docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trailing {
    /// Distance behind the best mark.
    pub retracement: Retracement,
    /// Mark price that starts the trailing; `None` starts it at placement.
    pub activation_px: Option<Px>,
    /// Set once trailing started; until then the order cannot fire.
    pub active: bool,
    /// Best mark since activation: highest for a sell, lowest for a buy.
    pub extreme: Px,
}

impl Trailing {
    /// The trigger price for the best mark `extreme`, rounded away from the mark to a valid
    /// perp price so it never fires early. `None` when the distance reaches zero or below.
    pub fn level(&self, side: Side, extreme: Px, sz_decimals: u32) -> Option<Px> {
        use rust_decimal::RoundingStrategy::{AwayFromZero, ToZero};
        let sell = !side.is_buy();
        let raw = match (self.retracement, sell) {
            (Retracement::Pct(p), true) => extreme * (Decimal::ONE - p),
            (Retracement::Pct(p), false) => extreme * (Decimal::ONE + p),
            (Retracement::Px(d), true) => extreme - d,
            (Retracement::Px(d), false) => extreme + d,
        };
        let strategy = if sell { ToZero } else { AwayFromZero };
        let sig = raw.round_sf_with_strategy(5, strategy).unwrap_or(raw);
        let px = sig.round_dp_with_strategy(6u32.saturating_sub(sz_decimals), strategy);
        (px > Decimal::ZERO).then_some(px)
    }
}

impl TriggerState {
    /// True when the order fires as the mark rises to `trigger_px`, false when it fires as the
    /// mark falls to it (trading-rules 2.3).
    pub fn fires_above(&self, side: Side) -> bool {
        (self.tpsl == Tpsl::Sl) == side.is_buy()
    }

    /// Moves a trailing stop's trigger with the mark `mark`: starts trailing once the mark
    /// reaches the activation price (at or above it for a sell, at or below for a buy), then
    /// tracks the best mark. The trigger only ever moves toward the mark.
    pub fn trail(&mut self, side: Side, mark: Px, sz_decimals: u32) {
        let Some(t) = self.trailing.as_mut() else {
            return;
        };
        let sell = !side.is_buy();
        if !t.active {
            if t.activation_px
                .is_some_and(|a| if sell { mark < a } else { mark > a })
            {
                return;
            }
            t.active = true;
            t.extreme = mark;
            if let Some(px) = t.level(side, mark, sz_decimals) {
                self.trigger_px = px;
            }
            return;
        }
        if (sell && mark > t.extreme) || (!sell && mark < t.extreme) {
            t.extreme = mark;
        }
        if let Some(px) = t.level(side, t.extreme, sz_decimals)
            && ((sell && px > self.trigger_px) || (!sell && px < self.trigger_px))
        {
            self.trigger_px = px;
        }
    }

    /// True when the mark price `mark` satisfies the trigger condition.
    pub fn is_due(&self, side: Side, mark: Px) -> bool {
        if self.trailing.as_ref().is_some_and(|t| !t.active) {
            return false;
        }
        if self.fires_above(side) {
            mark >= self.trigger_px
        } else {
            mark <= self.trigger_px
        }
    }
}

/// How a liquidation order or fill came about (trading-rules 11.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiquidationMethod {
    /// Sent to the book as a market order.
    Market,
    /// Taken over by the liquidator at the mark price.
    Backstop,
    /// An opposite-side position closed by auto-deleveraging (trading-rules 11.3 step 4).
    Adl,
}

impl LiquidationMethod {
    /// The `method` string of a fill's `liquidation` object.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Market => "market",
            Self::Backstop => policy::BACKSTOP_METHOD,
            Self::Adl => policy::ADL_METHOD,
        }
    }
}

/// Marks an order the engine placed to liquidate its owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderLiquidation {
    /// Book or backstop.
    pub method: LiquidationMethod,
    /// Mark price that triggered the liquidation.
    pub mark_px: Px,
    /// True when an isolated position was liquidated.
    pub isolated: bool,
    /// The liquidated account when it is not the order's owner (an ADL counterparty's order).
    #[serde(default)]
    pub liquidated_user: Option<Address>,
}

/// An order and its current state. Also the row type of every order view: `sz` is the remaining
/// size, `orig_sz` the original. The wire strings of the trigger fields (`orderType`,
/// `triggerCondition`, `tif`) come from [`Order::order_type`], [`Order::trigger_condition`] and
/// [`Order::display_tif`].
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
    /// Trigger details of a trigger order.
    #[serde(default)]
    pub trigger: Option<TriggerState>,
    /// A `positionTpsl` order.
    #[serde(default)]
    pub is_position_tpsl: bool,
    /// The parent of a `normalTpsl` child.
    #[serde(default)]
    pub parent: Option<Oid>,
    /// The children of a `normalTpsl` parent.
    #[serde(default)]
    pub children: Vec<Oid>,
    /// A `normalTpsl` child whose parent has not filled yet: not placed, not in the open orders.
    #[serde(default)]
    pub waiting: bool,
    /// Set on the orders the engine places to liquidate the account.
    #[serde(default)]
    pub liquidation: Option<OrderLiquidation>,
}

impl Order {
    /// True for a trigger order that has not triggered yet.
    pub fn is_untriggered(&self) -> bool {
        self.trigger.as_ref().is_some_and(|t| !t.triggered)
    }

    /// `orderType` of the order views (trading-rules 2.3).
    pub fn order_type(&self) -> &'static str {
        if self.liquidation.is_some() {
            return policy::LIQUIDATION_ORDER_TYPE;
        }
        match &self.trigger {
            None => "Limit",
            Some(t) => match (t.tpsl, t.is_market) {
                (Tpsl::Sl, true) => "Stop Market",
                (Tpsl::Sl, false) => "Stop Limit",
                (Tpsl::Tp, true) => "Take Profit Market",
                (Tpsl::Tp, false) => "Take Profit Limit",
            },
        }
    }

    /// `tif` of the order views: `None` while a trigger order is untriggered, `Gtc` once it has
    /// triggered (live fixture, even for market triggers).
    pub fn display_tif(&self) -> Option<&'static str> {
        if self.liquidation.is_some() {
            return Some(policy::LIQUIDATION_TIF);
        }
        match &self.trigger {
            Some(t) if !t.triggered => None,
            Some(_) => Some("Gtc"),
            None => Some(match self.tif {
                Tif::Gtc => "Gtc",
                Tif::Ioc => "Ioc",
                Tif::Alo => "Alo",
            }),
        }
    }

    /// `(triggerCondition, isTrigger, triggerPx)` of the order views: `("N/A", false, 0)` for
    /// plain orders, `("Price above X", true, X)` while untriggered, `("Triggered", false, 0)`
    /// afterwards.
    pub fn trigger_condition(&self) -> (String, bool, Px) {
        match &self.trigger {
            None => ("N/A".into(), false, Decimal::ZERO),
            Some(t) if t.triggered => ("Triggered".into(), false, Decimal::ZERO),
            Some(t) => {
                let dir = if t.fires_above(self.side) {
                    "above"
                } else {
                    "below"
                };
                (
                    format!("Price {dir} {}", t.trigger_px.normalize()),
                    true,
                    t.trigger_px,
                )
            }
        }
    }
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
    /// The optional large-taker depth stress model was applied to this walk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub modelled: bool,
    /// Exchange fee paid (negative = rebate), truncated to 6 decimals. Excludes `builder_fee`.
    pub fee: Usd,
    /// Trade id, unique per paper fill.
    pub tid: u64,
    /// Client order id of the order, if it had one.
    pub cloid: Option<Cloid>,
    /// Builder fee charged on top, when the order carried one and it is not zero.
    pub builder_fee: Option<Usd>,
    /// `"USDC"` for perps; for spot the token received: the base on a buy, the quote on a sell.
    pub fee_token: String,
    /// Estimator details; `Some` on resting (maker) fills only.
    pub queue: Option<QueueFillInfo>,
    /// Present on the liquidated account's liquidation fills.
    #[serde(default)]
    pub liquidation: Option<FillLiquidation>,
    /// The TWAP that sent the slice, on TWAP slice fills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twap_id: Option<u64>,
}

impl Fill {
    /// Everything the fill cost: the exchange fee plus the builder fee. Mainnet's fill `fee`
    /// is this total, with the builder's share repeated in `builderFee`.
    pub fn total_fee(&self) -> Usd {
        self.fee + self.builder_fee.unwrap_or_default()
    }
}

/// The `liquidation` object of a fill (trading-rules 11.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillLiquidation {
    /// The liquidated account.
    pub liquidated_user: Address,
    /// Mark price that triggered the liquidation.
    pub mark_px: Px,
    /// Book or backstop.
    pub method: LiquidationMethod,
}

/// One liquidation of an account's cross positions or of one isolated position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiquidationEvent {
    /// Liquidation id, unique per engine.
    pub lid: u64,
    /// The liquidated account.
    pub liquidated_user: Address,
    /// The coin of the isolated position, `None` for a cross liquidation.
    pub isolated_coin: Option<Coin>,
    /// `Backstop` when the backstop took over any part, else `Market`.
    pub method: LiquidationMethod,
    /// Notional of the liquidated positions at the mark when it started.
    pub liquidated_ntl_pos: Usd,
    /// Equity of the liquidated cross account or isolated position when it started.
    pub liquidated_account_value: Usd,
    /// Notional actually closed (a partial liquidation closes less than `liquidated_ntl_pos`).
    pub closed_ntl: Usd,
    /// USDC added to (positive) or taken from (negative) the account outside its fills: the
    /// backstop taking the remaining margin, or a negative balance written off.
    pub balance_adjustment: Usd,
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
    /// A `twapOrder` or `twapCancel` answer (`data.status`): `Ok(Some(id))` running,
    /// `Ok(None)` success, `Err` the error text inside an "ok" response.
    Twap(Result<Option<u64>, String>),
}

/// Where a TWAP is in its life (`twapHistory` `status.status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TwapStatus {
    /// Executing (`"activated"`).
    Running,
    /// Ran its full time (`"finished"`).
    Finished,
    /// Canceled by its owner (`"terminated"`).
    Canceled,
    /// Stopped by an error (`"error"` with a description).
    Error(String),
}

impl TwapStatus {
    /// The wire name.
    pub fn wire(&self) -> &'static str {
        match self {
            Self::Running => "activated",
            Self::Finished => "finished",
            Self::Canceled => "terminated",
            Self::Error(_) => "error",
        }
    }
}

/// A TWAP order: `sz` split into slices sent every 30 s over `minutes` (order-types docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Twap {
    /// TWAP id.
    pub id: u64,
    /// Coin.
    pub coin: Coin,
    /// Buy or sell.
    pub side: Side,
    /// Total size.
    pub sz: Sz,
    /// Every slice is reduce-only.
    pub reduce_only: bool,
    /// Running time.
    pub minutes: u64,
    /// Slice sizes vary by up to ±20%.
    pub randomize: bool,
    /// Exchange time it started.
    pub start: TimeMs,
    /// Number of slices, fixed at the start: one per 30 s, but no more than one per 10 USDC of
    /// the order's value at the start.
    pub slice_count: u64,
    /// Slices sent so far.
    pub slices_done: u64,
    /// Size filled so far.
    pub executed_sz: Sz,
    /// Notional filled so far.
    pub executed_ntl: Usd,
    /// Order ids of the slices that traded.
    pub slice_oids: Vec<Oid>,
    /// Current status.
    pub status: TwapStatus,
    /// Exchange time it stopped running.
    pub ended: Option<TimeMs>,
}

impl Twap {
    /// Shortest interval between slices (order-types docs: "Intervals are a minimum of 30
    /// seconds").
    pub const MIN_SLICE_MS: u64 = 30_000;

    /// The slice count for a TWAP of `minutes` worth `value` USDC. The docs' examples fix it:
    /// "$10,000 order over 1 hour is split into ~121 suborders of ~$83, sent every 30 seconds"
    /// and "$10,000 order over 4 days is split into ~1,000 suborders of ~$10, sent roughly every
    /// 6 minutes", so a slice is every 30 s unless that would make slices worth under 10 USDC.
    pub fn slice_count_for(minutes: u64, value: Decimal) -> u64 {
        let by_time = minutes * 60_000 / Self::MIN_SLICE_MS;
        let by_value = (value / Decimal::TEN)
            .floor()
            .to_string()
            .parse::<u64>()
            .unwrap_or(u64::MAX);
        by_time.min(by_value).max(1)
    }

    /// Number of slices.
    pub fn slices(&self) -> u64 {
        self.slice_count.max(1)
    }

    /// Exchange time of slice `k` (1-based): evenly spaced over the running time.
    pub fn slice_time(&self, k: u64) -> TimeMs {
        self.start + k * self.minutes * 60_000 / self.slices()
    }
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
    /// A reduce-only IOC sent with size "0" was sized to the whole position, as mainnet did in a
    /// reported case. Usually a client rounding a small size down to zero.
    ZeroSizeClosedPosition {
        /// Order id.
        oid: Oid,
        /// Coin.
        coin: Coin,
        /// The position size it took.
        sz: Sz,
    },
    /// The feed lost continuity; fills derived across the gap are tagged `Resync`.
    FeedGap {
        /// Affected coin, or all.
        coin: Option<Coin>,
        /// The feed's reason.
        reason: String,
    },
    /// The account broke a challenge loss rule: its orders were canceled, its positions sent
    /// to the book and it is locked ([`crate::challenge`]).
    ChallengeBreached {
        /// The rule broken.
        rule: crate::challenge::ChallengeRule,
        /// Its limit.
        limit: Usd,
        /// The loss measured against it.
        loss: Usd,
        /// Challenge equity at detection.
        equity: Usd,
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
    /// A liquidation (one per liquidated cross account or isolated position and mark update).
    Liquidation {
        /// The liquidated account.
        account: Address,
        /// What happened.
        event: LiquidationEvent,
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
    /// A TWAP started or stopped (finished, canceled or failed). Slice fills are
    /// [`Effect::Fill`]s with `twap_id` set.
    TwapUpdate {
        /// The TWAP's owner.
        account: Address,
        /// The TWAP after the change.
        twap: Twap,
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

/// One position of `clearinghouseState`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionView {
    /// Coin.
    pub coin: Coin,
    /// Signed size.
    pub szi: Sz,
    /// Leverage setting.
    pub leverage: u32,
    /// `Some(rawUsd)` for an isolated position (trading-rules 12), `None` for cross.
    pub isolated_raw_usd: Option<Usd>,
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
    /// Cross: `position_value / leverage`. Isolated: `raw_usd + szi × mark`.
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
    /// Cross account: cross balance and cross positions only.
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
    /// VIP tier (0-6) from the 14 completed UTC days of volume before today.
    #[serde(default)]
    pub tier: u32,
    /// Active staking discount (`activeStakingDiscount.discount`).
    #[serde(default)]
    pub staking_discount: Decimal,
    /// Its `bpsOfMaxSupply`.
    #[serde(default)]
    pub staking_bps_of_max_supply: Decimal,
    /// Active referral discount (`activeReferralDiscount`), not folded into the user rates.
    #[serde(default)]
    pub referral_discount: Decimal,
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
