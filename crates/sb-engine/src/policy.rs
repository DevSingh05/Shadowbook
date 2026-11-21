//! Every behaviour the spec marks UNVERIFIED, in one place.
//!
//! Each item here is the spec's stated best guess (or, where the spec states none, the choice that
//! keeps a well-behaved client working). When a testnet capture settles one of them, change it
//! here and nowhere else. Section numbers refer to `docs/spec/trading-rules.md` unless prefixed.

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use sb_core::{Px, Side, Usd};
use serde::{Deserialize, Serialize};

use crate::types::OrderStatus;

/// Minimum order value in USD (section 3). The value is documented; which price it uses is not.
pub const MIN_ORDER_NTL: Decimal = dec!(10);

/// Largest price or size the engine accepts. Not a Hyperliquid rule: it keeps every product inside
/// `Decimal`'s range so arithmetic can never overflow. Anything larger is rejected as invalid.
pub const MAX_MAGNITUDE: Decimal = dec!(1000000000000);

/// Largest builder fee on perps, in tenths of a basis point (section 7.3: 0.1%).
pub const MAX_BUILDER_FEE_PERP: u32 = 100;

/// Open-order cap before volume credit, the volume per extra order, and the hard cap (section 5).
pub const OPEN_ORDER_BASE_CAP: u64 = 1000;
/// Volume in USD that buys one more open order (section 5).
pub const OPEN_ORDER_VLM_PER_SLOT: Decimal = dec!(5000000);
/// Hard cap on open orders (section 5).
pub const OPEN_ORDER_HARD_CAP: u64 = 5000;

/// `scheduleCancel` must be at least this far in the future, ms (section 5).
pub const SCHEDULE_CANCEL_MIN_DELAY_MS: u64 = 5000;
/// `scheduleCancel` triggers allowed per UTC day (section 5).
pub const SCHEDULE_CANCEL_MAX_PER_DAY: u32 = 10;

/// Initial request allowance reported by `userRateLimit` (section 13.2).
pub const RATE_LIMIT_BASE_CAP: u64 = 10000;

/// Size is zero. String from ccxt only (section 3).
pub const ERR_ZERO_SIZE: &str = "Order has zero size.";
/// Size has too many decimals or is out of range. String from ccxt only (section 3).
pub const ERR_INVALID_SIZE: &str = "Order has invalid size.";
/// Price is not positive or is out of range. Recalled string (`exchange.md` 13.2).
pub const ERR_INVALID_PRICE: &str = "Order has invalid price.";
/// The coin is not in the mirrored `meta` or is delisted. Wording is Shadowbook's own.
pub const ERR_UNKNOWN_ASSET: &str = "Invalid asset.";
/// The cloid belongs to an order that is still open. Wording is Shadowbook's own.
pub const ERR_DUPLICATE_CLOID: &str = "Client order id is already in use by an open order.";
/// Open-order cap reached (section 5: string unverified). Wording is Shadowbook's own.
pub const ERR_TOO_MANY_OPEN_ORDERS: &str = "Too many open orders.";
/// Builder fee above the cap. Recalled string (`exchange.md` 13.2).
pub const ERR_BUILDER_FEE: &str = "Builder fee has not been approved.";
/// A `normalTpsl` / `positionTpsl` batch whose TP/SL legs are not reduce-only trigger orders.
/// `exchange.md` 12.5 names the case as a whole-request pre-validation error; the wording is
/// unknown (`exchange.md` 13.2), this one is Shadowbook's own.
pub const ERR_TPSL_GROUPING: &str =
    "TP/SL orders in a grouping must be reduce-only trigger orders.";
/// A `normalTpsl` child whose parent was rejected or ended unfilled. Wording is Shadowbook's own.
pub const ERR_PARENT_NOT_PLACED: &str = "Parent order was not placed.";
/// Empty order, cancel or modify batch (`exchange.md` 12.5 names the case, not the string).
pub const ERR_EMPTY_BATCH: &str = "Empty batch.";
/// Modify target is not an open order. Recalled string.
pub const ERR_MODIFY_MISSING: &str = "Cannot modify canceled or filled order";
/// Leverage outside `1..=maxLeverage` (section 9.2: string unverified).
pub const ERR_INVALID_LEVERAGE: &str = "Invalid leverage value.";
/// Lower leverage would need more margin than the account has (section 9.2: string unverified).
pub const ERR_LEVERAGE_MARGIN: &str = "Insufficient margin to update leverage.";
/// Switching cross <-> isolated with an open position (section 9.2: rules and string
/// unverified). Recalled wording.
pub const ERR_MARGIN_MODE_SWITCH: &str = "Cannot switch leverage type with open position.";
/// `isCross: true` on an isolated-only asset (section 9.1). Wording is Shadowbook's own.
pub const ERR_CROSS_NOT_ALLOWED: &str = "Cross margin is not allowed for this asset.";
/// `updateIsolatedMargin` without an open isolated position (`docs/compat` case 13: string
/// masked on testnet). Wording is Shadowbook's own.
pub const ERR_NO_ISOLATED_POSITION: &str =
    "Cannot update isolated margin without an open isolated position.";
/// Adding more isolated margin than the cross account can transfer, or removing more than the
/// transfer requirement leaves (section 10.1). Wording is Shadowbook's own.
pub const ERR_ISOLATED_MARGIN: &str = "Insufficient margin to update isolated margin.";
/// Removing margin from a strict-isolated position (section 9.1). Wording is Shadowbook's own.
pub const ERR_STRICT_ISOLATED: &str = "Margin cannot be removed from a strict isolated position.";
/// A cancel with `f: true` that names a trigger order (`exchange.md` 11.2 states the rule, not the
/// string). Wording is Shadowbook's own.
pub const ERR_FAST_CANCEL_TRIGGER: &str = "Orders with f: true cannot cancel trigger orders.";
/// `scheduleCancel` time too close (section 5 gives the rule, not the string).
pub const ERR_SCHEDULE_TOO_SOON: &str =
    "Scheduled cancel time must be at least 5 seconds in the future.";
/// Amount in an admin command is negative or out of range. Wording is Shadowbook's own.
pub const ERR_INVALID_AMOUNT: &str = "Invalid amount.";

/// Whole-request error for an address with no paper account (`exchange.md` 13.2, verbatim).
pub fn err_must_deposit(user: &str) -> String {
    format!("Must deposit before performing actions. User: {user}")
}

/// What to do with a reduce-only order larger than the position (section 2.4, open question 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OversizedReduceOnly {
    /// Reject with `Reduce only order would increase position.` The spec's "presumably".
    Reject,
    /// Shrink the order to the position size.
    Clip,
}

/// Price used for the $10 minimum (section 3: "limit price is the natural reading").
pub fn min_notional_px(limit_px: Px, _mark_px: Option<Px>) -> Px {
    limit_px
}

/// Whether an order skips the $10 minimum (open question 2). Reduce-only orders do, so that a
/// position worth less than $10 can still be closed.
pub fn min_notional_exempt(reduce_only: bool) -> bool {
    reduce_only
}

/// Price used for the placement margin check and the margin-tier check (section 10.1: buying power
/// uses mark, but an order can never trade at a price worse than its limit). A buy is costed at
/// `min(limit, mark)`, a sell at `max(limit, mark)`.
pub fn placement_margin_px(side: Side, limit_px: Px, mark_px: Option<Px>) -> Px {
    match (side, mark_px) {
        (_, None) => limit_px,
        (Side::Bid, Some(m)) => limit_px.min(m),
        (Side::Ask, Some(m)) => limit_px.max(m),
    }
}

/// Margin one resting order reserves (section 10.1, open question 3): `sz × px / leverage` for the
/// part that would grow the position beyond its current size, at the limit price.
pub fn resting_order_reserve(increase_sz: Decimal, limit_px: Px, leverage: u32) -> Usd {
    increase_sz * limit_px / Decimal::from(leverage.max(1))
}

/// The `{bbo}` part of the post-only rejection (`exchange.md` 13.1: recalled as `bid@ask`).
pub fn bbo_string(bid: Option<Px>, ask: Option<Px>) -> String {
    let f = |p: Option<Px>| {
        p.map(|p| p.normalize().to_string())
            .unwrap_or_else(|| "0".into())
    };
    format!("{}@{}", f(bid), f(ask))
}

/// Fee rounding (section 7.2, open question 11): truncate toward zero at 6 decimals.
pub fn round_fee(fee: Usd) -> Usd {
    fee.round_dp_with_strategy(6, RoundingStrategy::ToZero)
}

/// Funding payment rounding (section 8.4: `usdc` has 6 decimals; the worked example rounds
/// `0.073960875` to `0.073961`, i.e. to nearest).
pub fn round_funding(usdc: Usd) -> Usd {
    usdc.round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero)
}

/// Final status of an IOC order that filled only partly. The response is `filled` with the partial
/// size (section 2.1); the stored status of the canceled remainder is not documented.
pub const PARTIAL_IOC_STATUS: OrderStatus = OrderStatus::Canceled;

/// Fill direction for a fill that flips a position (section 12: recalled).
pub fn flip_dir(was_long: bool) -> &'static str {
    if was_long {
        "Long > Short"
    } else {
        "Short > Long"
    }
}

/// Default leverage for an asset the account never touched (section 9.2, live).
pub fn default_leverage(asset_max_leverage: u32) -> u32 {
    asset_max_leverage.clamp(1, 20)
}

/// Slippage bound of a triggered market TP/SL (section 2.2: 10%, documented).
pub const TRIGGER_MARKET_SLIPPAGE: Decimal = dec!(0.1);

/// Limit price of a triggered market TP/SL (section 2.3, open question 5): the server's own 10%
/// bound around the **mark** at trigger time, not the request's `p`, rounded like an SDK market
/// order (5 significant figures, `6 − szDecimals` decimals). The live fixture supports this: a
/// triggered `Take Profit Market` buy showed `limitPx` `131.33` before and `134.37` after.
pub fn trigger_market_px(side: Side, mark: Px, sz_decimals: u32) -> Px {
    bounded_market_px(side, mark, TRIGGER_MARKET_SLIPPAGE, sz_decimals)
}

/// `mark × (1 ± slippage)` rounded to a valid perp price.
pub fn bounded_market_px(side: Side, mark: Px, slippage: Decimal, sz_decimals: u32) -> Px {
    let raw = mark * (Decimal::ONE + side.sign() * slippage);
    let sig = raw.round_sf(5).unwrap_or(raw);
    sig.round_dp(6u32.saturating_sub(sz_decimals))
}

/// Status a resting reduce-only order (including an untriggered reduce-only trigger) gets when it
/// stops reducing the position (section 2.4).
pub const REDUCE_ONLY_STALE_STATUS: OrderStatus = OrderStatus::ReduceOnlyCanceled;
/// Status a `positionTpsl` order gets when its position closes. The live fixture shows the
/// surviving leg of a filled position TP/SL as plain `canceled`.
pub const POSITION_TPSL_FLAT_STATUS: OrderStatus = OrderStatus::Canceled;

// Response status of a `normalTpsl` child (`exchange.md` 12.2: which bare string applies is
// unverified; recollection is `"waitingForFill"`). nofx and Hummingbot can only decode object
// statuses, so every accepted child, and every accepted standalone trigger, is answered
// `{"resting":{"oid":…}}`, waiting or not (`Engine::place`).

/// Whether the trigger condition is checked against the mark at placement for `normalTpsl`
/// children that wait for their parent (section 2.3 "Invalid TP/SL price" stated for triggers in
/// general).
pub const CHECK_WAITING_CHILD_TRIGGER: bool = true;

/// An IOC parent that filled only partly activates its children sized as sent (section 2.5 rule 4
/// says so for a margin cancel; the IOC case is not documented).
pub const PARTIAL_IOC_PARENT_ACTIVATES: bool = true;

/// Untriggered trigger orders reserve no margin (section 2.3: unverified); a non-reduce-only
/// trigger is margin-checked at placement and again when it triggers (`marginCanceled`).
pub const UNTRIGGERED_RESERVES_MARGIN: bool = false;

/// Triggers of a coin are evaluated before liquidations on each mark update, so a stop loss that
/// would close the position runs first (not documented).
pub const TRIGGERS_BEFORE_LIQUIDATION: bool = true;

/// Liquidation: notional above which only a share is sent (section 11.3; testnet uses 10000).
pub const LIQ_PARTIAL_THRESHOLD: Decimal = dec!(100000);
/// Share of a large position sent per partial liquidation (section 11.3).
pub const LIQ_PARTIAL_SHARE: Decimal = dec!(0.2);
/// Cooldown after a partial liquidation, ms (section 11.3).
pub const LIQ_COOLDOWN_MS: u64 = 30_000;
/// Backstop when equity falls below 2/3 of maintenance margin (section 11.3). Compared as
/// `3 × equity < 2 × maintenance` so that no rounded 2/3 enters.
pub fn below_backstop(equity: Usd, maintenance: Usd) -> bool {
    equity * dec!(3) < maintenance * dec!(2)
}
/// Slippage bound of a book liquidation's market order around the mark. Not documented; the
/// TP/SL market bound is reused. What the book cannot fill inside it goes to the backstop.
pub const LIQ_SLIPPAGE: Decimal = dec!(0.1);
/// `method` of a backstop liquidation fill (section 11.3: recalled).
pub const BACKSTOP_METHOD: &str = "backstop";
/// `orderType` and `tif` of a liquidation order. `LiquidationMarket` is a live `tif` value
/// (`info.md` 5.4); the `orderType` that goes with it is not captured.
pub const LIQUIDATION_ORDER_TYPE: &str = "Market";
/// See [`LIQUIDATION_ORDER_TYPE`].
pub const LIQUIDATION_TIF: &str = "LiquidationMarket";
/// The `liquidator` of the websocket `liquidation` event. The liquidator vault's address is not
/// in the spec; Shadowbook names no real address.
pub const LIQUIDATOR_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// The liquidated account's fill `dir` (section 11.3: recalled).
pub fn liquidation_dir(isolated: bool, was_long: bool) -> String {
    format!(
        "Liquidated {} {}",
        if isolated { "Isolated" } else { "Cross" },
        if was_long { "Long" } else { "Short" }
    )
}

/// Order in which a multi-position cross account is liquidated (open question 7): largest
/// notional first, ties by coin name; the account is re-checked after each position and the
/// liquidation stops once it is above maintenance again.
pub const LIQ_LARGEST_FIRST: bool = true;

/// Which open orders a liquidation cancels (`liquidatedCanceled`, section 11.3): every open order
/// for a cross liquidation, the coin's orders for an isolated one.
pub const LIQ_CANCELS_ALL_ORDERS_ON_CROSS: bool = true;

/// Isolated margin: the opening fee is charged to the cross balance, not the isolated margin
/// (open question 6; the worked example of section 11.4 uses the full `295.595` as margin).
pub const ISOLATED_FEE_FROM_CROSS: bool = true;

/// Isolated margin: a reducing fill releases the closed share of the position's equity to the
/// cross balance (documented for strict isolated only, section 9.1).
pub const ISOLATED_RELEASE_PROPORTIONAL: bool = true;

/// Isolated-only assets (`onlyIsolated`) are treated as `strictIsolated`: the one such main-dex
/// asset is (section 9.1).
pub fn strict_isolated(only_isolated: bool) -> bool {
    only_isolated
}

/// Negative balance left after a **book** liquidation closed everything is written off, and an
/// isolated liquidation never takes from the cross balance. (ADL runs only in the backstop, see
/// [`adl_applies`]; a book liquidation has already closed against the book.)
pub const WRITE_OFF_NEGATIVE_AFTER_LIQUIDATION: bool = true;

// ---------------------------------------------------------------------------------------------
// Auto-deleveraging (section 11.3 step 4)
// ---------------------------------------------------------------------------------------------
//
// The spec gives the trigger ("an account or isolated position goes negative"), the ranking and
// the price ("the previous mark price"). Shadowbook's reading, for a backstop liquidation:
//
// - ADL runs when the backstopped scope's equity at the mark is negative ([`adl_applies`]); a
//   backstop with equity still >= 0 goes to the liquidator vault alone.
// - Each of the scope's positions is closed against the **paper accounts** holding the opposite
//   side of that coin, best rank first ([`adl_rank`]), each up to its whole position; what they
//   cannot cover goes to the liquidator vault (which is not a paper account).
// - Both legs fill at the mark that triggered the backstop (the latest mark before the closes: the
//   spec's "previous mark price"), with no fee, so a counterparty's realised PnL equals the
//   unrealised PnL it had at that mark and its account value does not move.
// - The liquidated account's deficit is written off as in a plain backstop.

/// Whether a backstop liquidation auto-deleverages paper counterparties: only when the scope's
/// equity (cross account value, or isolated margin with PnL) is negative.
pub fn adl_applies(equity: Usd) -> bool {
    equity < Decimal::ZERO
}

/// ADL ranking key of a counterparty position, higher first (ties by address): the documented
/// `(mark / entry) × (notional / account_value)` for a long, and `(entry / mark) × (...)` for a
/// short, so that for both sides the more profitable and more levered position goes first (the
/// docs state the key for one side only). `account_value` is the counterparty's cross account
/// value, or its isolated equity for an isolated position; `None` when it is not positive (such an
/// account is itself due for liquidation and is skipped).
pub fn adl_rank(
    long: bool,
    mark: Px,
    entry: Px,
    notional: Usd,
    account_value: Usd,
) -> Option<Decimal> {
    if account_value <= Decimal::ZERO || mark <= Decimal::ZERO || entry <= Decimal::ZERO {
        return None;
    }
    let pnl = if long { mark / entry } else { entry / mark };
    Some(pnl * notional / account_value)
}

/// `method` of an ADL counterparty's fill. Not in the spec: Shadowbook's own spelling.
pub const ADL_METHOD: &str = "adl";
/// `dir` of an ADL counterparty's fill. Recalled, UNVERIFIED (no fixture has an ADL fill).
pub const ADL_DIR: &str = "Auto-Deleveraging";

// ---------------------------------------------------------------------------------------------
// topUpIsolatedOnlyMargin (`exchange.md` 11.8: "targets a leverage instead of a USD amount")
// ---------------------------------------------------------------------------------------------

/// USDC `topUpIsolatedOnlyMargin` adds to an isolated position: what brings its equity at the mark
/// up to `notional / leverage`, rounded up to 6 decimals; zero when it is already there (a top-up
/// never removes margin). Shadowbook's reading: it applies to any isolated position (not only
/// `onlyIsolated` assets), the leverage must be in `1..=maxLeverage` and may be fractional (the
/// value type is UNVERIFIED; a number or a numeric string is accepted on the wire), and an amount
/// above what the cross account can transfer is refused whole with [`ERR_ISOLATED_MARGIN`].
pub fn top_up_amount(notional: Usd, equity: Usd, leverage: Decimal) -> Usd {
    let need =
        (notional / leverage - equity).round_dp_with_strategy(6, RoundingStrategy::AwayFromZero);
    need.max(Decimal::ZERO)
}

// ---------------------------------------------------------------------------------------------
// Websocket `nonUserCancel` (websocket.md 5.15)
// ---------------------------------------------------------------------------------------------

/// Whether an order update goes out as a `userEvents` `nonUserCancel` `{coin, oid}`: every
/// status that names a system cancel (`marginCanceled`, `selfTradeCanceled`,
/// `reduceOnlyCanceled`, `scheduledCancel`, `liquidatedCanceled`, `openInterestCapCanceled`,
/// `delistedCanceled`, `siblingFilledCanceled`). Plain `canceled` is excluded, so the
/// [`POSITION_TPSL_FLAT_STATUS`] cancel and a partial IOC's remainder are not reported. Which
/// statuses mainnet includes is UNVERIFIED (the one live frame does not say why MINA was
/// canceled); `scheduledCancel` is counted because the cancel happens without a request.
pub fn non_user_cancel(status: OrderStatus) -> bool {
    matches!(
        status,
        OrderStatus::MarginCanceled
            | OrderStatus::SelfTradeCanceled
            | OrderStatus::ReduceOnlyCanceled
            | OrderStatus::ScheduledCancel
            | OrderStatus::LiquidatedCanceled
            | OrderStatus::OpenInterestCapCanceled
            | OrderStatus::DelistedCanceled
            | OrderStatus::SiblingFilledCanceled
    )
}

// ---------------------------------------------------------------------------------------------
// Order-view display of trigger orders (fixture `info/historicalOrders.response.json`)
// ---------------------------------------------------------------------------------------------
//
// Untriggered `limitPx`. The three untriggered market-trigger rows of the fixture all show
// `limitPx = triggerPx × (1 ± 0.08)` at 5 significant figures: TRB `Stop Market` buy above 136.77
// -> 147.71, TRB `Take Profit Market` buy below 121.6 -> 131.33, BIGTIME `Stop Market` sell below
// 0.235 -> 0.2162. 8% is the web frontend's default slippage, so the rows are equally explained by
// the frontend sending that `p` and the server echoing it; they cannot show a server-side
// recompute. Shadowbook keeps the request's `p` until the order triggers (then
// [`trigger_market_px`] applies), which reproduces every row for a client that sends what the
// frontend sends. Settle with a testnet capture that sends a market trigger with an unusual `p`.

/// A `normalTpsl` child nested under its parent in `frontendOpenOrders` / `historicalOrders`
/// shows the **parent's** oid while it waits for the parent to fill: the fixture's BIGTIME row
/// nests a `Stop Market` child whose `oid` equals the parent's (3922959955). Once placed, the
/// child is its own row with its own oid (the oid the order response gave it, which is also what
/// `cancel` and `orderStatus` take throughout).
pub const WAITING_CHILD_SHOWS_PARENT_OID: bool = true;

/// Decimals kept when isolated margin is split or moved.
pub const ISOLATED_DP: u32 = 12;
