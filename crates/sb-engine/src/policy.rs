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

/// Whole-request error for an action naming an asset id that does not exist: mainnet's text for
/// `updateLeverage` (ccxt issue 28004: `Asset 91000000 is out of range.`), also used for the other
/// single-asset actions (`updateIsolatedMargin`, `topUpIsolatedOnlyMargin`, `twapOrder`,
/// `twapCancel`, `trailingStop`). An order in an unknown asset is still the per-order
/// [`ERR_UNKNOWN_ASSET`].
pub fn err_asset_out_of_range(asset: u32) -> String {
    format!("Asset {asset} is out of range.")
}
/// The cloid belongs to an order that is still open. Wording is Shadowbook's own.
pub const ERR_DUPLICATE_CLOID: &str = "Client order id is already in use by an open order.";
/// Open-order cap reached (section 5: string unverified). Wording is Shadowbook's own.
pub const ERR_TOO_MANY_OPEN_ORDERS: &str = "Too many open orders.";
/// Builder fee above the cap. Recalled string (`exchange.md` 13.2).
pub const ERR_BUILDER_FEE: &str = "Builder fee has not been approved.";
/// A builder fee above the venue's cap (0.1% perps, 1% spot), on an order or in
/// `approveBuilderFee`. [NODE]
pub const ERR_BUILDER_FEE_TOO_HIGH: &str = "Builder fee is too high.";
/// A non-ALO order while only post-only orders are accepted. The node's text is
/// `Only post-only orders allowed {}`; this filling is what mainnet sent per order on 2023-12-19
/// (hummingbot issues 6730 and 6800, `statuses[i].error`).
pub const ERR_POST_ONLY_WINDOW: &str =
    "Only post-only orders allowed immediately after a network upgrade";
/// `approveAgent` naming the signer itself. [NODE]
pub const ERR_AGENT_IS_USER: &str = "Cannot use existing user address as agent";
/// Longest agent name (the `nktkas/hyperliquid` SDK validates the same 16).
pub const AGENT_NAME_MAX_CHARS: usize = 16;
/// An agent name over [`AGENT_NAME_MAX_CHARS`]. [NODE]
pub const ERR_AGENT_NAME: &str = "Extra agent name must be between 1 and 16 characters long.";
/// "Each user can have a maximum of 10 active builder code approvals at a time" (docs: builder
/// codes).
pub const MAX_BUILDER_APPROVALS: usize = 10;
/// An eleventh active builder approval. [NODE]
pub const ERR_TOO_MANY_BUILDERS: &str =
    "Too many builders approved. Remove a builder by calling approve with max fee of 0.";
// TP/SL groupings (`exchange.md` 12.5): whole-request refusals, texts from the node's error
// table ([NODE], see the leverage block below).
/// A TP/SL leg that is not reduce-only. [NODE]
pub const ERR_TPSL_GROUPING: &str = "Trigger order is not reduce only.";
/// A TP/SL leg that is not a trigger order. [NODE]
pub const ERR_TPSL_LEG_TYPE: &str = "Trigger order has unexpected type.";
/// A TP/SL leg on the same side as the `normalTpsl` main order. [NODE]
pub const ERR_TPSL_LEG_SIDE: &str = "Trigger order has unexpected side.";
/// A TP/SL leg in another asset than the main order (or than the other leg). [NODE]
pub const ERR_TPSL_LEG_ASSET: &str = "Trigger order asset does not match main order.";
/// A `normalTpsl` whose first order is a trigger. [NODE]
pub const ERR_TPSL_MAIN_TRIGGER: &str = "Main order cannot be trigger order.";
/// No TP/SL leg, or more than two (one take profit, one stop loss). [NODE]
pub const ERR_TPSL_COUNT: &str = "Unexpected number of trigger orders.";
/// A `normalTpsl` child whose parent was rejected or ended unfilled. Wording is Shadowbook's own.
pub const ERR_PARENT_NOT_PLACED: &str = "Parent order was not placed.";
// Priority groupings (docs: for-developers/api/priority-fees). Texts are [NODE].
/// A priority order that is neither IOC nor a non-reduce-only ALO limit.
pub const ERR_PRIORITY_TIF: &str = "Priority order must be IOC or ALO";
/// IOC and ALO orders mixed in one priority grouping.
pub const ERR_PRIORITY_GROUPING: &str = "Priority orders must be all IOC or all ALO";
/// A rate above 100% (`p` over 100000000).
pub const ERR_PRIORITY_RATE: &str = "Invalid priority";
/// A priority order on a HIP-4 outcome asset ("every order is on a non-outcome asset").
pub const ERR_PRIORITY_ASSET: &str = "Invalid asset for priority order";
/// A reduce-only IOC with size "0" closes the whole position instead of being rejected for zero
/// size. One production report (ccxt#30036): a dust amount rounded to "0" was accepted and the
/// remaining position closed in full. Not seen on testnet.
pub const ZERO_SIZE_REDUCE_ONLY_IOC_CLOSES_ALL: bool = true;

/// Most orders, cancels or modifies one action may carry; a larger action is refused whole and
/// costs no rate limit (testnet probes P4 and P8: 200 accepted, 201 to 3000 refused).
pub const MAX_ACTION_WEIGHT: usize = 200;

/// The refusal for an action over [`MAX_ACTION_WEIGHT`] (testnet capture, verbatim).
pub const ERR_OVER_WEIGHT: &str = "Signed action over weight limit of 200.";

/// Empty cancel or modify batch (`exchange.md` 12.5 names the case, not the string; Shadowbook's
/// own wording).
pub const ERR_EMPTY_BATCH: &str = "Empty batch.";
/// Empty order batch. [NODE]
pub const ERR_ORDERS_EMPTY: &str = "Orders are empty.";
/// Modify target is not an open order. Recalled string.
pub const ERR_MODIFY_MISSING: &str = "Cannot modify canceled or filled order";
// Leverage and isolated margin. Every text below is the node's error table (release #115,
// reconstructed from the binary in github.com/lalalune/hyperliquid-source,
// `src/action-wire/src/error_display/messages.rs`, read 2026-12-16): "[NODE]".

/// Leverage outside `1..=maxLeverage` (section 9.2). [NODE], no trailing period.
pub const ERR_INVALID_LEVERAGE: &str = "Invalid leverage value";
/// Lower cross leverage would need more margin than the account has (section 9.2). [NODE]
pub const ERR_LEVERAGE_MARGIN: &str = "Cross position does not have sufficient margin available to decrease leverage. To decrease leverage, deposit more collateral.";
/// Lower isolated leverage would need more margin than the position has. [NODE]
pub const ERR_LEVERAGE_MARGIN_ISOLATED: &str = "Isolated position does not have sufficient margin available to decrease leverage. To decrease leverage, add margin to the position.";
/// Switching cross <-> isolated with an open position (section 9.2). [NODE]
pub const ERR_MARGIN_MODE_SWITCH: &str = "Cannot switch leverage type with open position.";
/// `isCross: true` on an isolated-only asset (section 9.1). [NODE]
pub const ERR_CROSS_NOT_ALLOWED: &str = "Cross margin is not allowed for this asset.";
/// `updateIsolatedMargin` / `topUpIsolatedOnlyMargin` without a position. [NODE]
pub const ERR_NO_ISOLATED_POSITION: &str = "Cannot update margin for empty position.";
/// `updateIsolatedMargin` on a cross position. [NODE]
pub const ERR_NOT_ISOLATED: &str = "Position does not use isolated margin.";
/// `updateIsolatedMargin` with `ntli: 0`. [NODE]
pub const ERR_ISOLATED_ZERO: &str = "Update to isolated margin cannot be zero.";
/// Adding more isolated margin than the cross account can transfer (section 10.1). [NODE]
pub const ERR_ISOLATED_MARGIN: &str =
    "Account does not have sufficient margin available for increase.";
/// Removing more isolated margin than the transfer requirement leaves (section 10.1). [NODE]
pub const ERR_ISOLATED_MARGIN_REMOVE: &str =
    "Position does not have sufficient margin for reduction.";
/// Removing margin from a strict-isolated position (section 9.1). [NODE]
pub const ERR_STRICT_ISOLATED: &str =
    "Cannot remove isolated margin for this asset. To remove margin, reduce the position.";
/// `topUpIsolatedOnlyMargin` on an asset that is not strict isolated. [NODE]; the nktkas SDK's
/// testnet test tops up a strict-isolated asset (ANIME) with `leverage: "0.5"`.
pub const ERR_NOT_STRICT_ISOLATED: &str = "Asset not strict isolated";

/// Leverage above what the margin tier at the current position size allows. [NODE]
pub fn err_tier_leverage(max: u32) -> String {
    format!(
        "Max leverage at current position size is {max}x. To increase leverage, reduce position size."
    )
}
/// A cancel with `f: true` that names a trigger order (`exchange.md` 11.2 states the rule, not the
/// string). Wording is Shadowbook's own.
pub const ERR_FAST_CANCEL_TRIGGER: &str = "Orders with f: true cannot cancel trigger orders.";
/// `scheduleCancel` time too close (section 5). The text is the node's error table (release #115,
/// reconstructed in github.com/lalalune/hyperliquid-source,
/// `src/action-wire/src/error_display/messages.rs`).
pub const ERR_SCHEDULE_TOO_SOON: &str =
    "Scheduled cancel time too early, must be at least 5 seconds from now.";
/// Traded volume mainnet requires before `scheduleCancel` (set or clear): $1,000,000, from a
/// mainnet reply quoted in ccxt's `hyperliquid.ts` (`Required: $1000000. Traded: $373.47205.`) and
/// the node's error table. Applied when `EngineConfig::schedule_cancel_min_volume` is set to it.
pub const SCHEDULE_CANCEL_VOLUME: Decimal = dec!(1000000);

/// `scheduleCancel` before the account traded `required` (see [`SCHEDULE_CANCEL_VOLUME`]). The
/// nktkas SDK's testnet test asserts the prefix for both a set and a cleared time.
pub fn err_schedule_cancel_volume(required: Decimal, traded: Decimal) -> String {
    format!(
        "Cannot set scheduled cancel time until enough volume traded. Required: ${}. Traded: ${}.",
        required.normalize(),
        traded.normalize()
    )
}

/// Setting a `scheduleCancel` time after the day's [`SCHEDULE_CANCEL_MAX_PER_DAY`] triggers
/// (node error table; when mainnet checks it is Shadowbook's reading: at set time, since a trigger
/// itself has no reply).
pub fn err_schedule_cancel_daily_limit() -> String {
    format!(
        "Too many scheduled cancels triggered for the day. Limit is {SCHEDULE_CANCEL_MAX_PER_DAY}."
    )
}
/// Amount in an admin command is negative or out of range. Wording is Shadowbook's own.
pub const ERR_INVALID_AMOUNT: &str = "Invalid amount.";

// ---------------------------------------------------------------------------------------------
// Sub-accounts (`docs/spec/exchange.md` 7.2, 11.11)
// ---------------------------------------------------------------------------------------------

/// Sub-accounts a master may hold before extra volume: "Up to 10 sub-accounts can be created
/// after reaching $100,000 in volume" (docs, Trading → Sub-accounts).
pub const SUB_ACCOUNTS_BASE: usize = 10;
/// "Every additional $100M in volume enables the ability to create 1 additional sub-account".
pub const SUB_ACCOUNT_EXTRA_VOLUME: Decimal = dec!(100_000_000);
/// The volume after which the base allowance applies ($100,000) and above which the extra
/// allowance is counted.
pub const SUB_ACCOUNT_VOLUME: Decimal = dec!(100_000);
/// "... up to a maximum of 80 sub-accounts."
pub const MAX_SUB_ACCOUNTS: usize = 80;
/// Longest sub-account name. Not in the official docs; the `nktkas/hyperliquid` SDK validates
/// `minLength(1), maxLength(16)`.
pub const SUB_ACCOUNT_NAME_MAX_CHARS: usize = 16;
/// `createSubAccount` before the master traded enough: the prefix the `nktkas/hyperliquid` SDK
/// test asserts against testnet. The full text is [`err_sub_account_volume`].
pub const ERR_SUB_ACCOUNT_VOLUME: &str = "Cannot create sub-accounts until enough volume traded";
/// The whole refusal. [NODE]
pub fn err_sub_account_volume(required: Decimal, traded: Decimal) -> String {
    format!(
        "{ERR_SUB_ACCOUNT_VOLUME}. Required: ${}. Traded: ${}.",
        required.normalize(),
        traded.normalize()
    )
}
/// An empty or over-long name. [NODE]
pub const ERR_SUB_ACCOUNT_NAME: &str = "Sub-account name must be between 1 and 16 characters long.";
/// A name the master already uses. [NODE]
pub const ERR_SUB_ACCOUNT_NAME_TAKEN: &str = "Sub-account name already taken.";
/// A master at its sub-account allowance. [NODE]
pub const ERR_TOO_MANY_SUB_ACCOUNTS: &str = "Too many sub-accounts.";
/// A sub-account asking for a sub-account. [NODE]
pub const ERR_SUB_ACCOUNT_OF_SUB_ACCOUNT: &str = "Sub-account may not perform this action.";
/// The derived address is already an account (cannot happen with the server's derivation).
pub const ERR_SUB_ACCOUNT_ADDRESS_TAKEN: &str = "Sub-account address already in use.";

/// Sub-accounts a master with traded volume `vlm` may hold.
pub fn sub_account_allowance(vlm: Decimal) -> usize {
    use rust_decimal::prelude::ToPrimitive;
    let extra = ((vlm - SUB_ACCOUNT_VOLUME).max(Decimal::ZERO) / SUB_ACCOUNT_EXTRA_VOLUME)
        .floor()
        .to_usize()
        .unwrap_or(MAX_SUB_ACCOUNTS);
    SUB_ACCOUNTS_BASE
        .saturating_add(extra)
        .min(MAX_SUB_ACCOUNTS)
}

/// A transfer naming a sub-account the master does not own. The `nktkas/hyperliquid` SDK test
/// asserts the prefix `Invalid sub-account transfer from` on testnet; the rest is Shadowbook's.
pub fn err_sub_account_transfer(from: &str, to: &str) -> String {
    format!("Invalid sub-account transfer from {from} to {to}")
}

/// `subAccountModify` naming a sub-account the master does not own. The `nktkas/hyperliquid`
/// SDK test asserts the prefix `Sub-account 0x… is not registered to`; [NODE] ends it with a
/// period.
pub fn err_sub_account_not_registered(sub: &str, master: &str) -> String {
    format!("Sub-account {sub} is not registered to {master}.")
}

// ---------------------------------------------------------------------------------------------
// Vaults (`crate::vault`; hypercore/vaults docs, read 2026-12-16)
// ---------------------------------------------------------------------------------------------

/// Mainnet's `createVault` fee ("Creating a vault requires a 10k USDC gas fee"), charged when
/// `EngineConfig::vault_create_fee` is set to it.
pub const VAULT_CREATE_FEE: Decimal = dec!(10000);
/// Smallest `initialUsd` of `createVault` ("Deposit a minimum of 100 USDC into your vault").
pub const VAULT_MIN_CREATE_USD: Decimal = dec!(100);
/// Vault name length (`nktkas/hyperliquid` `createVault` schema: 3 to 50).
pub const VAULT_NAME_MIN_CHARS: usize = 3;
/// See [`VAULT_NAME_MIN_CHARS`].
pub const VAULT_NAME_MAX_CHARS: usize = 50;
/// Vault description length (same schema: 10 to 250).
pub const VAULT_DESCRIPTION_MIN_CHARS: usize = 10;
/// See [`VAULT_DESCRIPTION_MIN_CHARS`].
pub const VAULT_DESCRIPTION_MAX_CHARS: usize = 250;
/// Lockup of a user vault deposit ("User vaults have a lock-up period of 1 day").
pub const VAULT_LOCKUP_MS: u64 = 86_400_000;
/// The leader's share of profit withdrawn ("a 10% profit share"; `leaderCommission` 0.1 live).
pub const VAULT_LEADER_COMMISSION: Decimal = dec!(0.1);
/// The leader's minimum part of the vault ("you must maintain ≥5% of the vault at all times").
pub const VAULT_LEADER_MIN_FRACTION: Decimal = dec!(0.05);
/// `createVault` beyond the leader's balance: asserted on testnet by the `nktkas/hyperliquid`
/// SDK test.
pub const ERR_VAULT_CREATE_BALANCE: &str = "Insufficient balance to create vault";
/// `vaultModify` / `vaultDistribute` by someone else: the prefix the same SDK's test asserts;
/// [NODE] ends it with a period.
pub const ERR_VAULT_ONLY_LEADER: &str = "Only leader can perform this vault action.";
/// A vault name under [`VAULT_NAME_MIN_CHARS`]. [NODE]
pub const ERR_VAULT_NAME: &str = "Vault name is shorter than 3 characters.";
/// A vault name over [`VAULT_NAME_MAX_CHARS`]. [NODE]
pub const ERR_VAULT_NAME_LONG: &str = "Vault name is longer than 50 characters.";
/// A description under [`VAULT_DESCRIPTION_MIN_CHARS`]. [NODE]
pub const ERR_VAULT_DESCRIPTION: &str = "Vault description is shorter than 10 characters.";
/// A description over [`VAULT_DESCRIPTION_MAX_CHARS`]. [NODE]
pub const ERR_VAULT_DESCRIPTION_LONG: &str = "Vault description is longer than 250 characters.";
/// `initialUsd` under [`VAULT_MIN_CREATE_USD`]. [NODE]
pub const ERR_VAULT_INITIAL: &str = "Initial deposit in vault is less than $100.";
/// Smallest `vaultTransfer` deposit. The node's text states the rule: `Vault deposits must be at
/// least $5.`
pub const VAULT_MIN_DEPOSIT: Decimal = dec!(5);
/// A deposit under [`VAULT_MIN_DEPOSIT`]. [NODE]
pub const ERR_VAULT_MIN_DEPOSIT: &str = "Vault deposits must be at least $5.";
/// Shadowbook's text (no capture).
pub const ERR_VAULT_ADDRESS_TAKEN: &str = "Vault address already in use.";
/// A vault creating or depositing into vaults. [NODE]
pub const ERR_VAULT_ACTION_BY_VAULT: &str = "Vault may not perform this action.";
/// A deposit into a vault with `allowDeposits` off. [NODE]
pub const ERR_VAULT_DEPOSITS_CLOSED: &str = "This vault does not accept deposits.";
/// Shadowbook's text (no capture).
pub const ERR_VAULT_NO_EQUITY: &str = "Vault has no equity.";
/// A withdrawal by someone holding no shares. [NODE]
pub const ERR_VAULT_NO_SHARES: &str = "Cannot withdraw with zero balance in vault.";
/// A withdrawal above the holder's equity (after the leader's profit share). Mainnet's text, as
/// a client quotes it from the L1 (nktkas/hyperliquid issue 209).
pub const ERR_VAULT_WITHDRAW_TOO_MUCH: &str = "Insufficient vault equity for withdrawal";
/// A leader withdrawal that leaves the leader under [`VAULT_LEADER_MIN_FRACTION`]. [NODE]
pub const ERR_VAULT_LEADER_FLOOR: &str =
    "Leader must provide at least 5% of liquidity in the vault.";
/// Shadowbook's text: mainnet would close positions to free margin; Shadowbook refuses.
pub const ERR_VAULT_NOT_RELEASABLE: &str =
    "Vault does not have enough free margin for this withdrawal; the leader must reduce positions.";
/// Shadowbook's text (no capture).
pub const ERR_VAULT_MARKET: &str = "Vaults can only trade validator-operated perps.";

/// A `vaultTransfer` naming no vault (Shadowbook's text, after the server's
/// `Vault not registered` prefix).
pub fn err_vault_not_registered(vault: &str) -> String {
    format!("Vault not registered: {vault}")
}

/// A withdrawal inside the lockup. [NODE]
pub const ERR_VAULT_LOCKED: &str = "Cannot withdraw during lockup period after depositing.";

// ---------------------------------------------------------------------------------------------
// Spot and builder-dex (HIP-3) markets (sections 3, 7.3, 7.4; `exchange.md` 11.9, 13.1)
// ---------------------------------------------------------------------------------------------

/// Largest builder fee on spot, in tenths of a basis point (section 7.3: 1%).
pub const MAX_BUILDER_FEE_SPOT: u32 = 1000;
/// Minimum spot order value, in units of the quote token (section 3).
pub const MIN_SPOT_ORDER_NTL: Decimal = dec!(10);
/// Spot order the balance cannot cover. `exchange.md` 13.1 prints it as
/// `(Spot-only) Order has insufficient spot balance to trade`; the prefix is read as an
/// annotation and the period-less form kept (punctuation UNVERIFIED).
pub const ERR_INSUFFICIENT_SPOT_BALANCE: &str = "Order has insufficient spot balance to trade";
/// A transfer (`usdClassTransfer`, `sendAsset`) larger than what the source can release. The
/// string is not documented; wording is Shadowbook's own.
pub const ERR_INSUFFICIENT_TRANSFER: &str = "Insufficient balance for transfer.";
/// A reduce-only spot order is refused: spot has no position to reduce.
pub const SPOT_REDUCE_ONLY_REJECTED: bool = true;
/// The refusal of a reduce-only spot order. [NODE]
pub const ERR_SPOT_REDUCE_ONLY: &str = "Reduce-only is invalid for spot trading.";
/// Spot fees are truncated at 8 decimals (section 7.2), and never below the fee token's own
/// precision (`weiDecimals`; PURR has 5, matching the `0.01259` PURR fee of the `userFills`
/// fixture).
pub const SPOT_FEE_DECIMALS: u32 = 8;
/// USDC's `weiDecimals` in `spotMeta` (the quote of every HIP-4 outcome).
pub const USDC_WEI_DECIMALS: u32 = 8;
/// What a spot sell realises: proceeds minus the sold share of the base token's `entryNtl`,
/// gross of fees like perp `closedPnl`. The fixture's `@107` sell (`closedPnl -364.68983366`)
/// fits this form but cannot confirm it without the account's entry notional.
pub const SPOT_CLOSED_PNL_GROSS: bool = true;
/// Open spot orders hold balance (`spotClearinghouseState.hold`): a sell holds its remaining
/// size of the base token, a buy its remaining size times its limit price of the quote token.
/// Untriggered trigger orders hold nothing until they fire (assumed).
pub const SPOT_TRIGGER_HOLDS: bool = false;

/// Fee multiplier of a builder-dex perp (section 7.4 `scaleIfHip3`): `1 + scale` below 1,
/// `2 × scale` from 1 up.
pub fn hip3_fee_scale(deployer_fee_scale: Decimal) -> Decimal {
    if deployer_fee_scale < Decimal::ONE {
        Decimal::ONE + deployer_fee_scale
    } else {
        deployer_fee_scale * Decimal::TWO
    }
}

/// Base-tier spot taker rate (section 7.1 `spotCross`).
pub const SPOT_TAKER_FEE_RATE: Decimal = dec!(0.0007);
/// Base-tier spot maker rate (section 7.1 `spotAdd`).
pub const SPOT_MAKER_FEE_RATE: Decimal = dec!(0.0004);
/// Fee scale of a spot pair whose base is itself a quote token (section 7.4 "stable pair": "80%
/// lower taker fees, maker rebates"). [LIVE] fills on `@150` (USDE/USDC) and `@166` (USDT0/USDC),
/// 2026-12-16: base-tier taker 0.0007 paid 0.00014, maker 0.0004 paid 0.00008, a -0.00001 rebate
/// got -0.000002, i.e. every rate × 0.2, maker fees included.
pub const STABLE_PAIR_FEE_SCALE: Decimal = dec!(0.2);

/// The fee rate of a fill on a perp market given the account's rate: a builder-dex perp scales a
/// fee (not a rebate) by [`hip3_fee_scale`], and growth mode scales fees and rebates by
/// [`GROWTH_MODE_FEE_SCALE`] (section 7.4: `xyz:XYZ100` taker `0.00045 × 2 × 0.1 = 0.00009`).
/// First-dex perps carry neither and keep `rate`.
pub fn market_fee_rate(
    rate: Decimal,
    deployer_fee_scale: Option<Decimal>,
    growth: bool,
) -> Decimal {
    let mut rate = rate;
    if let Some(scale) = deployer_fee_scale
        && rate > Decimal::ZERO
    {
        rate *= hip3_fee_scale(scale);
    }
    if growth {
        rate *= GROWTH_MODE_FEE_SCALE;
    }
    rate
}

/// Fee multiplier of a builder-dex market in growth mode (section 7.4: fees, rebates and volume
/// contribution × 0.1).
pub const GROWTH_MODE_FEE_SCALE: Decimal = dec!(0.1);

/// Spot fee truncation for a fee paid in a token with `wei_decimals` (see
/// [`SPOT_FEE_DECIMALS`]).
pub fn round_spot_fee(fee: Decimal, wei_decimals: u32) -> Decimal {
    fee.round_dp_with_strategy(
        SPOT_FEE_DECIMALS.min(wei_decimals),
        RoundingStrategy::ToZero,
    )
}

// ---------------------------------------------------------------------------------------------
// Price band, maximum order value, open-interest caps (section 4)
// ---------------------------------------------------------------------------------------------

/// Largest distance of a limit price from the reference price, as a share of it (section 4.1:
/// the 80% figure is ccxt only).
pub const PRICE_BAND: Decimal = dec!(0.8);
/// Whole-request pre-validation error for a price outside [`PRICE_BAND`] (section 4.1: ccxt
/// string, UNVERIFIED against a primary source).
pub const ERR_PRICE_BAND: &str =
    "Order price cannot be more than 80% away from the reference price";

/// Reference price of the band (section 4.1: "what reference price is (mark, oracle or mid) is
/// UNVERIFIED ... the 80% rule against mark covers every realistic client"). Mark first, then the
/// oracle, then the engine's own fallback (book mid, last trade). `None` skips the check.
pub fn band_reference_px(mark: Option<Px>, oracle: Option<Px>, fallback: Option<Px>) -> Option<Px> {
    mark.or(oracle).or(fallback)
}

/// True when an order on `side` at `px` is outside the band around `reference`, which only bounds
/// the aggressive direction: a buy above `5×` the reference (the node admits
/// `px / reference − 1 <= 1 / (1 − 0.8) − 1`, so exactly 5x passes), a sell at or below `0.2×`
/// (the node's lower edge `0.8 > |r|` is strict). Release #115 band gate, github.com/lalalune/
/// hyperliquid-source `RE-004-order-band-gates-115`.
///
/// Passive orders are not bounded. [LIVE] (`frontendOpenOrders`, `historicalOrders` and
/// `candleSnapshot`, 2026-12-16), from accounts that are neither exempt nor special (`userRole`
/// `user`): SOL bids resting at 5.0 placed when SOL traded at 54.8–55.6 (0.09×), at 10.0 near
/// 53.9 (0.186×) and at 10.1 near 54 (0.184–0.188×); an ONDO bid at 0.029 (0.12×), a MET bid at
/// 0.08×; a plain GTC ALGO ask at 0.95 placed at 10.3–10.8× the price. A resting order far on the passive side can only be seen this way;
/// that the aggressive side is still refused rests on the gate and ccxt's error string, since a
/// refused order leaves no trace in public data.
pub fn outside_price_band(side: Side, px: Px, reference: Px) -> bool {
    if reference <= Decimal::ZERO {
        return false;
    }
    match side {
        Side::Bid => px * (Decimal::ONE - PRICE_BAND) > reference,
        Side::Ask => reference - px >= reference * PRICE_BAND,
    }
}

/// Accounts the perp band gate admits without a check: the node's exemption test (binary
/// `0x421a520`, called through GOT slot `0x64e5ae8` before the band) compares the user with these
/// eight 20-byte constants. Their mainnet `userRole` (2026-12-16): HLP and its Strategy A and B
/// children are vaults, two are plain users, three are unknown to `userRole` (`missing`).
pub const PRICE_BAND_EXEMPT: [&str; 8] = [
    "0x010461c14e146ac35fe42271bdc1134ee31c703a",
    "0x31ca8395cf837de08b24da3f660e77761dfb974b",
    "0x768484f7e2ebb675c57838366c02ae99ba2a9b08",
    "0xc64cc00b46101bd40aa1c3121195e85c0b0918d8",
    "0x07bed5c08306e026797e5ea93c293abc5673c2ad",
    "0x93e2551d821dda1080a372f0b04b86468320333d",
    "0xa15099a30bbf2e68942d6f4c43d70d04faeab0a0",
    "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303",
];

/// The per-order oracle check (`Order price too far from oracle`, `oracleRejected`, section 4.1)
/// is not applied: its threshold is not documented, and any threshold Shadowbook picked would
/// reject orders mainnet accepts or the reverse.
pub const ORACLE_CHECK: bool = false;

/// `maxMarketOrderNtls` (section 4.2, live): `(minimum asset max leverage, cap in USD)`, highest
/// first. An asset below the last row's leverage uses the last row.
pub const MAX_MARKET_ORDER_NTLS: [(u32, Decimal); 4] = [
    (25, dec!(30000000)),
    (20, dec!(5000000)),
    (10, dec!(2000000)),
    (1, dec!(500000)),
];
/// Limit-order cap as a multiple of the market-order cap (section 4.2, docs).
pub const LIMIT_ORDER_NTL_MULTIPLE: Decimal = dec!(10);

/// Which orders the market-order cap applies to (section 4.2: "only `FrontendMarket`, or any
/// marketable IOC" is UNVERIFIED). Shadowbook's reading: every IOC order and every market trigger;
/// GTC, ALO and limit triggers get the limit cap.
pub fn is_market_for_cap(ioc: bool, market_trigger: bool) -> bool {
    ioc || market_trigger
}

/// Largest order value for an asset with this max leverage (section 4.2).
pub fn max_order_value(asset_max_leverage: u32, market: bool) -> Usd {
    let cap = MAX_MARKET_ORDER_NTLS
        .iter()
        .find(|(lev, _)| asset_max_leverage >= *lev)
        .map_or(MAX_MARKET_ORDER_NTLS[3].1, |r| r.1);
    if market {
        cap
    } else {
        cap * LIMIT_ORDER_NTL_MULTIPLE
    }
}

/// Price an order's value is measured at for the cap: its limit price (section 4.2 does not
/// say; a market order's limit is its slippage bound, so this is the most it can cost).
pub fn order_value_px(limit_px: Px) -> Px {
    limit_px
}

/// Per-order error above the cap (section 4.2). [NODE] text.
pub fn err_max_order_value(cap: Usd) -> String {
    format!("Order value too large. Max is ${}.", cap.normalize())
}

/// Order that would grow or flip a position in a coin at its open-interest cap (section 4.3,
/// docs error table).
pub const ERR_OI_CAP_INCREASE: &str =
    "Order would increase open interest while open interest is capped";
/// Order priced more aggressively than the oracle in a coin at its cap (section 4.3, docs).
pub const ERR_OI_CAP_AGGRESSIVE: &str =
    "Order rejected due to price more aggressive than oracle while at open interest cap";

/// Which orders the "more aggressive than oracle" rule of section 4.3 applies to. The docs list
/// it without saying; Shadowbook applies it to the non-trigger orders the increase rule lets
/// through (those that only reduce a position): a buy above the oracle or a sell below it is
/// rejected. Trigger orders are exempt, so a position TP/SL can still be placed. Without an oracle
/// price the rule is skipped.
pub fn too_aggressive_vs_oracle(side: Side, limit_px: Px, oracle: Option<Px>) -> bool {
    match (side, oracle) {
        (_, None) => false,
        (Side::Bid, Some(o)) => limit_px > o,
        (Side::Ask, Some(o)) => limit_px < o,
    }
}

/// When a coin joins the capped list, its resting orders that would grow or flip a position are
/// canceled with `openInterestCapCanceled` (section 4.3 lists the status; when mainnet uses it is
/// not documented).
pub const CANCEL_RESTING_ON_OI_CAP: bool = true;

// ---------------------------------------------------------------------------------------------
// `modify` without `always_place` (`exchange.md` 11.5)
// ---------------------------------------------------------------------------------------------

/// Apply the documented rule for `always_place = false`: "the new order must be a non-trigger
/// order, and must have TIF = ALO or a non-executable order with TIF = GTC. In the latter case,
/// TIF of the new order is overridden to ALO." Shadowbook turns a GTC replacement into ALO, so an
/// executable one is refused with the post-only error, and refuses IOC and trigger replacements
/// with [`ERR_MODIFY_NEEDS_ALWAYS_PLACE`]. Not checked against a live modify.
pub const MODIFY_PASSIVE_WITHOUT_ALWAYS_PLACE: bool = true;
/// A modify without `always_place` whose replacement is a trigger or IOC order. Wording is
/// Shadowbook's own (no capture).
pub const ERR_MODIFY_NEEDS_ALWAYS_PLACE: &str =
    "Modify without always_place requires a non-trigger order with TIF Alo or Gtc.";

// ---------------------------------------------------------------------------------------------
// Fee tiers and discounts (section 7.1, 7.2)
// ---------------------------------------------------------------------------------------------

/// VIP tiers 1-6: `(14-day weighted volume cutoff, perp taker, perp maker)` (section 7.1). A tier
/// applies when the volume is strictly above its cutoff (the table's "> $5M").
pub const VIP_TIERS: [(Decimal, Decimal, Decimal); 6] = [
    (dec!(5000000), dec!(0.0004), dec!(0.00012)),
    (dec!(25000000), dec!(0.00035), dec!(0.00008)),
    (dec!(100000000), dec!(0.0003), dec!(0.00004)),
    (dec!(500000000), dec!(0.00028), dec!(0)),
    (dec!(2000000000), dec!(0.00026), dec!(0)),
    (dec!(7000000000), dec!(0.00024), dec!(0)),
];
/// Days of volume that set the tier (section 7.1: rolling 14 days).
pub const FEE_TIER_DAYS: u64 = 14;
/// Staking discount tiers: `(HYPE staked, discount)` (section 7.1). Strictly above the amount, as
/// the table's "> 10" reads.
pub const STAKING_TIERS: [(Decimal, Decimal); 6] = [
    (dec!(10), dec!(0.05)),
    (dec!(100), dec!(0.1)),
    (dec!(1000), dec!(0.15)),
    (dec!(10000), dec!(0.2)),
    (dec!(100000), dec!(0.3)),
    (dec!(500000), dec!(0.4)),
];
/// Referral discount and the volume it lasts for (section 7.1).
pub const REFERRAL_DISCOUNT: Decimal = dec!(0.04);
/// See [`REFERRAL_DISCOUNT`].
pub const REFERRAL_VLM_LIMIT: Decimal = dec!(25000000);

/// The 14 days that set the tier for a fill on UTC day `today`: volume is "assessed at the end of
/// each UTC day" (section 7.1), so the window is the 14 completed days before today.
pub fn fee_tier_window(today: u64) -> std::ops::Range<u64> {
    today.saturating_sub(FEE_TIER_DAYS)..today
}

/// Whether the referral discount still applies: while the account's cumulative volume before the
/// fill is under [`REFERRAL_VLM_LIMIT`] (section 7.1 "first $25M of volume"; whether a fill that
/// crosses the limit is discounted in part is not documented, the whole fill is).
pub fn referral_active(referred: bool, cum_vlm: Usd) -> bool {
    referred && cum_vlm < REFERRAL_VLM_LIMIT
}

/// Maker rebate tiers (section 7.1) are not modelled: they need the user's share of the
/// **exchange's** 14-day maker volume, which a paper account cannot reach in any useful way. HIP-3
/// fee scaling and spot rates (section 7.4) apply to markets Shadowbook does not trade.
pub const MAKER_REBATE_TIERS: bool = false;

/// Once the address limit is exhausted, one request goes through per this many ms (13.2).
pub const RATE_LIMIT_THROTTLED_INTERVAL_MS: u64 = 10_000;
/// Cancels may go this far past the request cap, capped at twice the cap (13.2).
pub const RATE_LIMIT_CANCEL_EXTRA: u64 = 100_000;

/// The request cap of an address: `10000 + floor(cumVlm)` (13.2).
pub fn request_cap(cum_vlm: Decimal) -> u64 {
    RATE_LIMIT_BASE_CAP.saturating_add(u64::try_from(cum_vlm.floor()).unwrap_or(u64::MAX))
}

/// The larger allowance cancels get: `min(cap + 100000, cap * 2)` (13.2).
pub fn cancel_cap(cap: u64) -> u64 {
    cap.saturating_add(RATE_LIMIT_CANCEL_EXTRA)
        .min(cap.saturating_mul(2))
}

/// The address-based rate limit rejection (13.2, a ccxt capture; whole-request `err`).
pub fn err_too_many_requests(used: u64, cap: u64, cum_vlm: Decimal) -> String {
    format!(
        "Too many cumulative requests sent ({used} > {cap}) for cumulative volume traded ${:.2}. \
         Place taker orders to free up 1 request per USDC traded.",
        cum_vlm
    )
}

/// Whole-request error for an address with no paper account (`exchange.md` 13.2, verbatim).
pub fn err_must_deposit(user: &str) -> String {
    format!("Must deposit before performing actions. User: {user}")
}

/// What to do with a reduce-only order larger than the position (section 2.4, open question 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OversizedReduceOnly {
    /// Reject with `Reduce only order would increase position.`
    Reject,
    /// Shrink the order to the position size, keeping the requested size as `origSz`. What
    /// testnet does for IOC and resting orders (tickwright probe P1, 2026-10-06); the default.
    Clip,
}

/// Price used for the $10 minimum (section 3: "limit price is the natural reading").
pub fn min_notional_px(limit_px: Px, _mark_px: Option<Px>) -> Px {
    limit_px
}

/// Whether a trigger order skips the $10 minimum. Reduce-only triggers (TP/SL) do: their size is
/// only checked against the position when they trigger. Limit orders follow the testnet probes
/// instead (exempt only when they close the whole position; see `Engine::check_dynamic`).
pub fn min_notional_exempt_trigger(reduce_only: bool) -> bool {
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

// Synthetic funding (trading-rules 8.1), for replays whose recording has no settlements.

/// Interest component of the 8-hour rate: "0.01% every 8 hours".
pub const FUNDING_INTEREST_8H: Decimal = dec!(0.0001);
/// `clamp(interest − P, −0.0005, 0.0005)`.
pub const FUNDING_CLAMP_8H: Decimal = dec!(0.0005);
/// "Funding on Hyperliquid is capped at 0.5%/hour".
pub const FUNDING_CAP_HOURLY: Decimal = dec!(0.005);
/// "The premium is sampled every 5 seconds and averaged over the hour."
pub const PREMIUM_SAMPLE_MS: u64 = 5_000;
/// A synthetic settlement waits this long after the hour for a mirrored one (live settlements
/// arrive tens of milliseconds after it) and is skipped when one came.
pub const SYNTHETIC_FUNDING_GRACE_MS: u64 = 60_000;

/// Impact notional for the premium: 20000 USDC for BTC and ETH, 6000 for every other asset
/// (contract specifications docs).
pub fn impact_notional(coin: &str) -> Decimal {
    if coin == "BTC" || coin == "ETH" {
        dec!(20000)
    } else {
        dec!(6000)
    }
}

/// One premium sample: `(max(impact_bid − oracle, 0) − max(oracle − impact_ask, 0)) / oracle`.
pub fn premium_sample(impact_bid: Px, impact_ask: Px, oracle: Px) -> Decimal {
    ((impact_bid - oracle).max(Decimal::ZERO) - (oracle - impact_ask).max(Decimal::ZERO)) / oracle
}

/// The hourly rate from the hour's average premium: `(P + clamp(0.0001 − P, ±0.0005)) / 8`,
/// capped at 0.5% and printed with at most 10 decimals (live `fundingHistory`).
pub fn hourly_funding_rate(avg_premium: Decimal) -> Decimal {
    let f8 = avg_premium
        + (FUNDING_INTEREST_8H - avg_premium).clamp(-FUNDING_CLAMP_8H, FUNDING_CLAMP_8H);
    (f8 / Decimal::from(8))
        .clamp(-FUNDING_CAP_HOURLY, FUNDING_CAP_HOURLY)
        .round_dp_with_strategy(10, RoundingStrategy::MidpointAwayFromZero)
        .normalize()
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

/// Limit price of the node's mid-price market order builders (release #115, `RE-014-mid-market-
/// order-builder-115` in github.com/lalalune/hyperliquid-source): the best bid/ask midpoint times
/// `1 + slippage` for a buy or `1 − slippage` for a sell, put on the price grid (5 significant
/// figures, at most `6 − szDecimals` decimals) by rounding down, and a sell then adds one whole
/// tick even when the price was already on the grid. Two builder pairs use 1.2 / 0.8 (the
/// `LiquidationMarket` orders, [`LIQ_SLIPPAGE`]) and one 1.03 / 0.97 (an IOC, read as the TWAP
/// slice, [`TWAP_SLIPPAGE`]).
///
/// [LIVE] the three liquidation orders of 2026-12-16 fit this and not the mark: BTC 53679 is
/// 1.2 × 44732.5, the mid of a 44732 / 44733 touch (1.2 × mark 44733 gives 53680); PUMP 0.002933
/// and kPEPE 0.004456 are what a one-tick touch at their marks gives (1.2 × mark gives 0.002932
/// and 0.004453). The touches themselves were not recorded.
pub fn mid_market_px(side: Side, bid: Px, ask: Px, slippage: Decimal, sz_decimals: u32) -> Px {
    let mid = (bid + ask) / Decimal::TWO;
    let raw = mid * (Decimal::ONE + side.sign() * slippage);
    if raw <= Decimal::ZERO {
        return raw.max(Decimal::ZERO);
    }
    let max_dp = 6u32.saturating_sub(sz_decimals);
    let dp_tick = Decimal::new(1, max_dp);
    // 5 significant figures: tick = 10^(digits before the point − 5).
    let mut sf_tick = Decimal::ONE;
    let mut v = raw;
    while v >= dec!(100000) {
        v /= Decimal::TEN;
        sf_tick *= Decimal::TEN;
    }
    while v < dec!(10000) {
        v *= Decimal::TEN;
        sf_tick /= Decimal::TEN;
    }
    let tick = sf_tick.max(dp_tick);
    let q = (raw / tick).floor();
    let px = q * tick + if side.is_buy() { Decimal::ZERO } else { tick };
    px.normalize()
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
/// Slippage bound of a book liquidation's market order around the mark. Not documented. [LIVE]
/// `LiquidationMarket` orders' `limitPx` over the fills' `markPx`: BTC 53679 / 44733 = 1.19999,
/// PUMP 0.002933 / 0.002443 = 1.2006, kPEPE 0.004456 / 0.003711 = 1.2008 (2026-12-16); the small
/// excess suggests the bound is taken from a price other than the mark. What the book cannot
/// fill inside it goes to the backstop.
pub const LIQ_SLIPPAGE: Decimal = dec!(0.2);
/// `method` of a backstop liquidation fill (section 11.3). nautilus_trader's Hyperliquid adapter
/// parses `liquidation.method` as `market` or `backstop` (`HyperliquidLiquidationMethod`).
pub const BACKSTOP_METHOD: &str = "backstop";
/// `orderType` and `tif` of a liquidation order. `LiquidationMarket` is a live `tif` value
/// (`info.md` 5.4); the `orderType` that goes with it is not captured.
pub const LIQUIDATION_ORDER_TYPE: &str = "Market";
/// See [`LIQUIDATION_ORDER_TYPE`].
pub const LIQUIDATION_TIF: &str = "LiquidationMarket";
/// The `liquidator` of the websocket `liquidation` event. The liquidator vault's address is not
/// in the spec; Shadowbook names no real address.
pub const LIQUIDATOR_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// The liquidated account's fill `dir` in a backstop liquidation, which the liquidator's fill
/// repeats. [LIVE] HLP liquidator children's fills with `method` `backstop` read
/// `"Liquidated Cross Short"`, `"Liquidated Isolated Long"` and so on, as do the liquidated
/// users' own. A book (`market`) liquidation fill reads like any other: `"Close Short"`.
pub fn liquidation_dir(isolated: bool, was_long: bool) -> String {
    format!(
        "Liquidated {} {}",
        if isolated { "Isolated" } else { "Cross" },
        if was_long { "Long" } else { "Short" }
    )
}

// Order of a multi-position cross liquidation (open question 7). [LIVE] mainnet account
// 0x4a82…6ee2 at 1797469329702: one liquidation order per position, all in the same block with
// consecutive oids in asset-index order (BTC 0, ETH 1, XRP 25, VVV 178, ZEC 214), each for the
// whole position, although ETH (9568 USDC) was the largest and closing it alone would have
// restored the account. Shadowbook does the same: every position of the scope, by asset id.

/// What one cross position keeps back from a transfer (`withdrawable`, withdrawals, class and dex
/// transfers; trading-rules 10.1): `max(initial margin, 10% of notional)` on the first dex, the
/// initial margin alone on a builder dex. Resting orders' reserve comes on top.
///
/// [LIVE] 2026-12-17: `withdrawable = crossAccountValue − Σ this − order reserve` to the cent on
/// all 6 standard-mode accounts read (the one with 802 resting orders, fetched apart from its
/// state, within 85 of 2.49M). The account-level `max(Σ initial, 10% of Σ notional)` Shadowbook
/// used before missed by 2,848.47 on an account with no orders, holding 3x and 40x positions.
/// The spot USDC `hold` of 14 of 16 unified accounts is the same sum over every dex plus the
/// isolated margins, and an `xyz` cross account's `withdrawable` there is `accountValue − Σ initial`
/// (a 20x position, no 10% floor).
pub fn transfer_margin(dex: &str, initial: Usd, notional: Usd) -> Usd {
    if dex.is_empty() {
        initial.max(notional / Decimal::TEN)
    } else {
        initial
    }
}

/// Unified accounts: one cross margin check over every USDC perp dex (trading-rules 11.2a).
/// [LIVE] 2026-12-17, 16 `unifiedAccount` accounts read with `spotClearinghouseState` and the
/// `clearinghouseState` of all 11 dexes fetched together: the `liquidationPx` of all 95 cross
/// positions (first dex and `xyz`) is where
/// `spot USDC total − Σ isolated margin (all dexes) + Δ uPnL = Σ cross maintenance (all dexes)`,
/// within 1e-6. The spot USDC total is the whole balance (cash plus every dex's uPnL), so the
/// cross equity is one pool, and so is the maintenance it must cover. Every dex in the sample
/// with positions (`xyz`, `mkts`, `io`) has `collateralToken` 0; dexes on USDH, USDE or USDT0
/// keep their own check.
pub const UNIFIED_CROSS_POOL: bool = true;

/// Which open orders a liquidation cancels (`liquidatedCanceled`, section 11.3): every open order
/// for a cross liquidation, the coin's orders for an isolated one.
pub const LIQ_CANCELS_ALL_ORDERS_ON_CROSS: bool = true;

/// Isolated margin: the opening fee is charged to the cross balance, not the isolated margin
/// (open question 6; the worked example of section 11.4 uses the full `295.595` as margin).
pub const ISOLATED_FEE_FROM_CROSS: bool = true;

/// Isolated margin: a reducing fill releases the closed share of the position's equity to the
/// cross balance (documented for strict isolated only, section 9.1).
pub const ISOLATED_RELEASE_PROPORTIONAL: bool = true;

/// Whether an asset is `strictIsolated` (margin cannot be removed; `topUpIsolatedOnlyMargin`
/// applies): isolated-only and not `noCross`. [LIVE] `meta` 2026-12-17: the 8 isolated-only
/// main-dex assets are all `strictIsolated`; every isolated-only `xyz` asset is `noCross`, which
/// the docs describe as "only isolated margin allowed", without the removal ban.
pub fn strict_isolated(only_isolated: bool, no_cross: bool) -> bool {
    only_isolated && !no_cross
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

/// Price at which the backstop takes a position: the mark moved against the trader by
/// `share = equity / notional` of the whole scope, the same relative move for every position, so
/// that the closes themselves use up the equity; a negative equity moves the prices in the
/// trader's favour and the vault absorbs the deficit. Truncated (toward zero) to the asset's
/// price decimals (`6 − szDecimals`, no significant-figure limit).
///
/// [LIVE] (backstop fills of HLP's child vaults, 462 liquidations, 2026-12-16): every one of the
/// nine multi-position cross backstops moved all its positions by one relative share, equal to
/// within the printed precision of `markPx` (e.g. SOL, BTC, ETH longs all at −1.1082%; BTC and ETH
/// at −0.9636%). One of them, account 0x2f4a…, was bankrupt: its HYPE, XPL and ETH longs were
/// taken 2.042% *above* the mark and its ZEC short 2.042% below, with no ADL fill.
///
/// Truncation, not rounding to nearest: one share fits all ten multi-position backstops on record
/// (the nine above and account 0x4af2… at 1796627421861, STRK short 450000 at 0.0685 and ARB long
/// 135000 at 0.10588, marks 0.06663 and 0.10896) only when each price is cut down to its
/// decimals. Rounding to nearest, half-even or up leaves no common share for five of them; the
/// STRK/ARB pair was 2e-4 apart under it (STRK's unrounded price 0.068504… prints 0.0685 only
/// when cut). Pricing each position in turn from the equity left, in any order, fits all ten only
/// with truncation too (account 0x2f4a… rules the other modes out), so the uniform share is kept.
pub fn backstop_px(long: bool, mark: Px, share: Decimal, sz_decimals: u32) -> Px {
    let sign = if long { -Decimal::ONE } else { Decimal::ONE };
    let px = (mark * (Decimal::ONE + sign * share))
        .round_dp_with_strategy(6u32.saturating_sub(sz_decimals), RoundingStrategy::ToZero);
    if px <= Decimal::ZERO { mark } else { px }
}

/// `method` of an ADL counterparty's fill. Not in the spec: Shadowbook's own spelling.
pub const ADL_METHOD: &str = "adl";
/// `dir` of an ADL counterparty's fill. No fixture has one; nautilus_trader's Hyperliquid adapter
/// parses the same spelling from mainnet fills (`HyperliquidFillDirection::AutoDeleveraging`).
pub const ADL_DIR: &str = "Auto-Deleveraging";

// ---------------------------------------------------------------------------------------------
// topUpIsolatedOnlyMargin (`exchange.md` 11.8: "targets a leverage instead of a USD amount")
// ---------------------------------------------------------------------------------------------

/// USDC `topUpIsolatedOnlyMargin` adds to an isolated position: what brings its equity at the mark
/// up to `notional / leverage`, rounded up to 6 decimals; zero when it is already there (a top-up
/// never removes margin). It applies to strict-isolated assets only ([`ERR_NOT_STRICT_ISOLATED`]);
/// the leverage may be fractional and below 1 (above 0, at most `maxLeverage`; the nktkas SDK's
/// testnet test sends the string "0.5", and a number is accepted too), and an amount above what
/// the cross account can transfer is refused whole with [`ERR_ISOLATED_MARGIN`].
pub fn top_up_amount(notional: Usd, equity: Usd, leverage: Decimal) -> Usd {
    let need =
        (notional / leverage - equity).round_dp_with_strategy(6, RoundingStrategy::AwayFromZero);
    need.max(Decimal::ZERO)
}

// ---------------------------------------------------------------------------------------------
// Websocket `nonUserCancel` (websocket.md 5.15)
// ---------------------------------------------------------------------------------------------

/// Whether an order update goes out as a `userEvents` `nonUserCancel` `{coin, oid}`: every
/// status that names a system cancel (`marginCanceled`, `selfTradeCanceled`, `scheduledCancel`,
/// `liquidatedCanceled`, `openInterestCapCanceled`, `delistedCanceled`,
/// `siblingFilledCanceled`, `vaultWithdrawalCanceled`), except `reduceOnlyCanceled`: a testnet capture saw the fill that
/// closed the position on `userEvents` and the cancel only on `orderUpdates` (tickwright probe
/// P2b, 2026-10-06). Plain `canceled` is excluded, so the
/// [`POSITION_TPSL_FLAT_STATUS`] cancel and a partial IOC's remainder are not reported. Which
/// statuses mainnet includes is UNVERIFIED (the one live frame does not say why MINA was
/// canceled); `scheduledCancel` is counted because the cancel happens without a request.
pub fn non_user_cancel(status: OrderStatus) -> bool {
    matches!(
        status,
        OrderStatus::MarginCanceled
            | OrderStatus::SelfTradeCanceled
            | OrderStatus::ScheduledCancel
            | OrderStatus::LiquidatedCanceled
            | OrderStatus::OpenInterestCapCanceled
            | OrderStatus::DelistedCanceled
            | OrderStatus::SiblingFilledCanceled
            | OrderStatus::VaultWithdrawalCanceled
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

/// `trailingStop` on a spot pair. Assumed text: the docs say only "Trailing stops are available
/// for perp markets".
pub const ERR_TRAILING_PERP_ONLY: &str = "Trailing stops are only available for perp markets.";
/// `trailingStop` with a retracement of zero or below, a percent of 100 or more, a distance at
/// or beyond the mark, or a non-positive activation price. [NODE] text; limits are undocumented.
pub const ERR_TRAILING_RETRACEMENT: &str = "Trailing stop retracement is invalid.";
/// `trailingStop` before the coin has a mark price.
pub const ERR_TRAILING_NO_MARK: &str =
    "Shadowbook: no mark price yet for this coin; the trailing stop was not placed.";

/// Most a TWAP slice may trade through the mark: "TWAP suborders have a maximum slippage of 3%"
/// (order-types docs).
pub const TWAP_SLIPPAGE: Decimal = dec!(0.03);
/// A catching-up slice is at most this many normal slices (order-types docs).
pub const TWAP_CATCH_UP: Decimal = dec!(3);
/// TWAP running time bounds: "5 minutes to 7 days" (order-types docs).
pub const TWAP_MIN_MINUTES: u64 = 5;
/// See [`TWAP_MIN_MINUTES`].
pub const TWAP_MAX_MINUTES: u64 = 7 * 24 * 60;
/// "$100 minimum total order size" (order-types docs), valued at the mark.
pub const TWAP_MIN_NTL: Decimal = dec!(100);
/// Hash of TWAP slice fills: "TWAP fills have a hash of 0" (info-endpoint docs).
pub const TWAP_FILL_HASH: &str =
    "0x0000000000000000000000000000000000000000000000000000000000000000";
/// `twapCancel` of a TWAP that is not running (exchange-endpoint docs).
pub const ERR_TWAP_CANCEL: &str = "TWAP was never placed, already canceled, or filled.";
/// `twapOrder` below the minimum value. [NODE] text (`TWAP order value too small. Min is ${}.`).
pub const ERR_TWAP_MIN_NTL: &str = "TWAP order value too small. Min is $100.";
/// A reduce-only `twapOrder` with no position to reduce, or on the position's own side. [NODE]
pub const ERR_TWAP_REDUCE_ONLY: &str = "Reduce-only TWAP order would increase position.";
/// `twapOrder` with a size of zero or too many decimals. Assumed text.
pub const ERR_TWAP_SIZE: &str = "Invalid TWAP size.";

/// `twapOrder` outside 5 minutes to 7 days (exchange-endpoint docs example:
/// `Invalid TWAP duration: 1 min(s)`).
pub fn err_twap_duration(minutes: u64) -> String {
    format!("Invalid TWAP duration: {minutes} min(s)")
}

/// The randomize factor of slice `k` of TWAP `id`, in [-0.2, 0.2] (order-types docs: "up to
/// ±20%"). A hash rather than a random draw, so a replay sends the same slices.
pub fn twap_jitter(id: u64, k: u64) -> Decimal {
    let mut h = id
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(k.wrapping_mul(0xC2B2_AE3D_27D4_EB4F));
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    let step = i64::try_from(h % 401).unwrap_or(0) - 200;
    Decimal::new(step, 3)
}

// ---------------------------------------------------------------------------------------------
// Referrals and rewards (docs: referrals; texts are [NODE])
// ---------------------------------------------------------------------------------------------

/// Volume an account must trade before `registerReferrer` ("referrerState" `needToTrade`
/// `required: "10000.0"` on every fresh account).
pub const REFERRAL_CODE_VOLUME: Decimal = dec!(10000);
/// Longest referral code Shadowbook accepts.
pub const REFERRAL_CODE_MAX_CHARS: usize = 20;
/// Longest display name Shadowbook accepts.
pub const DISPLAY_NAME_MAX_CHARS: usize = 20;
/// `registerReferrer` under [`REFERRAL_CODE_VOLUME`].
pub const ERR_REFERRAL_VOLUME: &str = "Cannot generate referral code until enough volume traded";
/// `registerReferrer` with a code over [`REFERRAL_CODE_MAX_CHARS`].
pub const ERR_REFERRAL_CODE_LONG: &str = "Referral code too long";
/// `registerReferrer` with a code another account owns.
pub const ERR_REFERRAL_CODE_TAKEN: &str = "Referral code already registered by another user";
/// `registerReferrer` by an account that already has a code.
pub const ERR_REFERRAL_CODE_OWNED: &str = "Referral code already registered for this user";
/// `setReferrer` with the account's own code.
pub const ERR_SELF_REFER: &str = "Cannot self-refer";
/// `setReferrer` once a referrer is set.
pub const ERR_REFERRER_SET: &str = "Referrer already set";
/// `claimRewards` with nothing to claim (paper accounts accrue no referral rewards).
pub const ERR_NO_REWARDS: &str = "No rewards to claim";
/// `setDisplayName` over [`DISPLAY_NAME_MAX_CHARS`].
pub const ERR_DISPLAY_NAME_LONG: &str = "User display name too long";

// ---------------------------------------------------------------------------------------------
// reserveRequestWeight (exchange-endpoint docs, "Reserve Additional Actions")
// ---------------------------------------------------------------------------------------------

/// "reserving additional actions for 0.0005 USDC per request. The cost is paid from the Perps
/// balance."
pub const RESERVE_REQUEST_COST: Decimal = dec!(0.0005);
/// The perp balance cannot pay (or `weight` is 0). [NODE]
pub const ERR_RESERVE_BALANCE: &str = "Insufficient balance to reserve request weight.";

/// A `destination` that is not an account ("The destination user must already exist"). The
/// node's text for it is not known; this is Shadowbook's.
pub fn err_reserve_destination(destination: &str) -> String {
    format!("Destination user {destination} does not exist.")
}
