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
/// Trigger orders are out of scope this round. Wording is Shadowbook's own.
pub const ERR_TRIGGER_UNSUPPORTED: &str = "Trigger orders are not supported by Shadowbook yet.";
/// TP/SL groupings are out of scope this round. Wording is Shadowbook's own.
pub const ERR_GROUPING_UNSUPPORTED: &str = "Order grouping is not supported by Shadowbook yet.";
/// Empty order, cancel or modify batch (`exchange.md` 12.5 names the case, not the string).
pub const ERR_EMPTY_BATCH: &str = "Empty batch.";
/// Modify target is not an open order. Recalled string.
pub const ERR_MODIFY_MISSING: &str = "Cannot modify canceled or filled order";
/// Leverage outside `1..=maxLeverage` (section 9.2: string unverified).
pub const ERR_INVALID_LEVERAGE: &str = "Invalid leverage value.";
/// Lower leverage would need more margin than the account has (section 9.2: string unverified).
pub const ERR_LEVERAGE_MARGIN: &str = "Insufficient margin to update leverage.";
/// Isolated margin is out of scope this round. Wording is Shadowbook's own.
pub const ERR_ISOLATED_UNSUPPORTED: &str = "Isolated margin is not supported by Shadowbook yet.";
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
