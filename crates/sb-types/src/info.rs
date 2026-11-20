//! `POST /info`: the request enum and a typed response for every request type.
//!
//! Field order in every struct is the wire key order. Optional keys that the server omits are
//! `Option`/`bool` fields with `skip_serializing_if`; keys the server sends as `null` are plain
//! `Option` fields. Unknown keys from upstream are ignored on input.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{
    BasicOrder, Candle, CandleInterval, ClearinghouseState, Fill, FrontendOrder, HexAddress,
    L2Book, OidOrCloid, OrderWithStatus, PerpAssetCtx, SpotAssetCtx, SpotClearinghouseState,
    Unverified, is_false,
};
use crate::num::Num;

/// Body of a `candleSnapshot` request (the nested `req` object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandleSnapshotReq {
    /// Coin string.
    pub coin: String,
    /// Bucket width.
    pub interval: CandleInterval,
    /// Start of the range, ms.
    pub start_time: u64,
    /// End of the range, ms; defaults to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<u64>,
}

/// A `/info` request body, tagged by its `type` string.
///
/// Deserialization follows the live server: `type` is case-sensitive, unknown extra keys are
/// ignored, optional fields may be absent or `null`, addresses are accepted in any case and
/// lower-cased. Anything that fails to deserialize corresponds to the server's 422.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InfoRequest {
    /// Perp universe and margin tables of one dex.
    Meta {
        /// Builder dex name; absent or `""` for the first dex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// `meta` plus a live context per asset.
    MetaAndAssetCtxs {
        /// Builder dex name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Mid price of every coin.
    AllMids {
        /// Builder dex name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Order book snapshot.
    L2Book {
        /// Coin string.
        coin: String,
        /// Aggregate to 2-5 significant figures; absent or `null` for full precision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        n_sig_figs: Option<u8>,
        /// 2 or 5, only with `nSigFigs: 5`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mantissa: Option<u8>,
    },
    /// Candles for a coin and interval.
    CandleSnapshot {
        /// The nested request body.
        req: CandleSnapshotReq,
    },
    /// Hourly funding settlements of a perp.
    FundingHistory {
        /// Perp coin string.
        coin: String,
        /// Start of the range, ms.
        start_time: u64,
        /// End of the range, ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_time: Option<u64>,
    },
    /// Predicted funding per venue for every first-dex perp.
    PredictedFundings,
    /// Spot pairs and tokens.
    SpotMeta,
    /// `spotMeta` plus a live context per pair.
    SpotMetaAndAssetCtxs,
    /// List of perp dexes.
    PerpDexs,
    /// `meta` of every perp dex.
    AllPerpMetas,
    /// Server clock and special statuses.
    ExchangeStatus,
    /// Perp account state.
    ClearinghouseState {
        /// Account address.
        user: HexAddress,
        /// Builder dex name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Spot balances.
    SpotClearinghouseState {
        /// Account address.
        user: HexAddress,
    },
    /// Open orders, short rows.
    OpenOrders {
        /// Account address.
        user: HexAddress,
        /// Builder dex name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Open orders, long rows.
    FrontendOpenOrders {
        /// Account address.
        user: HexAddress,
        /// Builder dex name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Status of one order.
    OrderStatus {
        /// Account address.
        user: HexAddress,
        /// Order id (number) or client order id (string); the key is `oid` either way.
        oid: OidOrCloid,
    },
    /// Up to 2000 most recent order status changes.
    HistoricalOrders {
        /// Account address.
        user: HexAddress,
    },
    /// Up to 2000 most recent fills, newest first.
    UserFills {
        /// Account address.
        user: HexAddress,
        /// Merge partial fills of one crossing order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aggregate_by_time: Option<bool>,
    },
    /// Fills in a time range, oldest first.
    UserFillsByTime {
        /// Account address.
        user: HexAddress,
        /// Start of the range, ms.
        start_time: u64,
        /// End of the range, ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_time: Option<u64>,
        /// Merge partial fills of one crossing order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aggregate_by_time: Option<bool>,
    },
    /// Funding payments of an account.
    UserFunding {
        /// Account address.
        user: HexAddress,
        /// Start of the range, ms. Optional for this type only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_time: Option<u64>,
        /// End of the range, ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_time: Option<u64>,
    },
    /// Fee schedule and the account's rates.
    UserFees {
        /// Account address.
        user: HexAddress,
    },
    /// Address-based request budget.
    UserRateLimit {
        /// Account address.
        user: HexAddress,
    },
    /// Equity and PnL history.
    Portfolio {
        /// Account address.
        user: HexAddress,
    },
    /// Named API wallets of an account.
    ExtraAgents {
        /// Account address.
        user: HexAddress,
    },
    /// What kind of address this is.
    UserRole {
        /// Address to classify.
        user: HexAddress,
    },
    /// Builder fee the user approved for a builder.
    MaxBuilderFee {
        /// Account address.
        user: HexAddress,
        /// Builder address.
        builder: HexAddress,
    },
    /// Referral state.
    Referral {
        /// Account address.
        user: HexAddress,
    },
    /// Sub-accounts of a master account.
    SubAccounts {
        /// Master address.
        user: HexAddress,
    },
}

impl InfoRequest {
    /// The `type` string of this request, e.g. `"l2Book"`.
    pub fn type_name(&self) -> &'static str {
        match self {
            InfoRequest::Meta { .. } => "meta",
            InfoRequest::MetaAndAssetCtxs { .. } => "metaAndAssetCtxs",
            InfoRequest::AllMids { .. } => "allMids",
            InfoRequest::L2Book { .. } => "l2Book",
            InfoRequest::CandleSnapshot { .. } => "candleSnapshot",
            InfoRequest::FundingHistory { .. } => "fundingHistory",
            InfoRequest::PredictedFundings => "predictedFundings",
            InfoRequest::SpotMeta => "spotMeta",
            InfoRequest::SpotMetaAndAssetCtxs => "spotMetaAndAssetCtxs",
            InfoRequest::PerpDexs => "perpDexs",
            InfoRequest::AllPerpMetas => "allPerpMetas",
            InfoRequest::ExchangeStatus => "exchangeStatus",
            InfoRequest::ClearinghouseState { .. } => "clearinghouseState",
            InfoRequest::SpotClearinghouseState { .. } => "spotClearinghouseState",
            InfoRequest::OpenOrders { .. } => "openOrders",
            InfoRequest::FrontendOpenOrders { .. } => "frontendOpenOrders",
            InfoRequest::OrderStatus { .. } => "orderStatus",
            InfoRequest::HistoricalOrders { .. } => "historicalOrders",
            InfoRequest::UserFills { .. } => "userFills",
            InfoRequest::UserFillsByTime { .. } => "userFillsByTime",
            InfoRequest::UserFunding { .. } => "userFunding",
            InfoRequest::UserFees { .. } => "userFees",
            InfoRequest::UserRateLimit { .. } => "userRateLimit",
            InfoRequest::Portfolio { .. } => "portfolio",
            InfoRequest::ExtraAgents { .. } => "extraAgents",
            InfoRequest::UserRole { .. } => "userRole",
            InfoRequest::MaxBuilderFee { .. } => "maxBuilderFee",
            InfoRequest::Referral { .. } => "referral",
            InfoRequest::SubAccounts { .. } => "subAccounts",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Market data
// ---------------------------------------------------------------------------------------------

/// One perp in `meta.universe`. Optional keys are absent when not applicable, never `false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpAsset {
    /// Decimal places allowed in sizes.
    pub sz_decimals: u32,
    /// Coin name (`BTC`, `xyz:XYZ100`).
    pub name: String,
    /// Maximum leverage.
    pub max_leverage: u32,
    /// Below 50: single tier at that leverage. 50 and up: an entry of `marginTables`.
    pub margin_table_id: u32,
    /// Asset can only be traded with isolated margin.
    #[serde(default, skip_serializing_if = "is_false")]
    pub only_isolated: bool,
    /// Asset is delisted but keeps its index.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_delisted: bool,
    /// `strictIsolated` or `noCross`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_mode: Option<String>,
    /// `enabled` on some builder-dex assets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_mode: Option<String>,
    /// Naive ISO timestamp; builder dexes only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fee_scale_change_time: Option<String>,
    /// Builder dexes only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployer_fee_scale: Option<Num>,
}

/// One tier of a margin table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarginTier {
    /// Notional above which this tier applies.
    pub lower_bound: Num,
    /// Leverage cap of the tier.
    pub max_leverage: u32,
}

/// A tiered margin table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarginTable {
    /// Free-text description.
    pub description: String,
    /// Tiers, ascending by `lower_bound`.
    pub margin_tiers: Vec<MarginTier>,
}

/// Response of `meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    /// Assets; the array position is the asset index within the dex.
    pub universe: Vec<PerpAsset>,
    /// `[id, table]` pairs for margin table ids of 50 and above.
    pub margin_tables: Vec<(u32, MarginTable)>,
    /// Spot token index of the collateral (0 = USDC).
    pub collateral_token: u32,
}

/// Response of `metaAndAssetCtxs`: `[meta, ctxs]`, index-aligned with `universe`.
pub type MetaAndAssetCtxs = (Meta, Vec<PerpAssetCtx>);

/// Response of `allMids`: coin to mid, keys in byte-wise order. `None` is the JSON `null` the
/// server returns for an unknown dex.
pub type AllMids = Option<BTreeMap<String, Num>>;

/// One hourly funding settlement (`fundingHistory` row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingHistoryEntry {
    /// Coin.
    pub coin: String,
    /// Rate applied.
    pub funding_rate: Num,
    /// Premium at settlement.
    pub premium: Num,
    /// Settlement time, ms.
    pub time: u64,
}

/// Predicted funding on one venue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VenueFunding {
    /// Predicted rate.
    pub funding_rate: Num,
    /// Next settlement time, ms.
    pub next_funding_time: u64,
    /// Hours between settlements; absent on some entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_interval_hours: Option<u32>,
}

/// Response of `predictedFundings`: `[coin, [[venue, info|null]]]` per first-dex perp.
pub type PredictedFundings = Vec<(String, Vec<(String, Option<VenueFunding>)>)>;

/// One spot pair in `spotMeta.universe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotPair {
    /// `[base, quote]` token indexes.
    pub tokens: [u32; 2],
    /// `PURR/USDC` or `@{index}`.
    pub name: String,
    /// Pair index; asset id is `10000 + index`. Not the array position.
    pub index: u32,
    /// Canonical flag.
    pub is_canonical: bool,
}

/// EVM contract linked to a spot token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmContract {
    /// Contract address.
    pub address: String,
    /// Snake-case on the wire; can be negative.
    pub evm_extra_wei_decimals: i32,
}

/// One token in `spotMeta.tokens`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotToken {
    /// Token name.
    pub name: String,
    /// Decimal places allowed in sizes.
    pub sz_decimals: u32,
    /// On-chain decimals.
    pub wei_decimals: u32,
    /// Token index. Not the array position.
    pub index: u32,
    /// `0x` + 32 hex.
    pub token_id: String,
    /// Canonical flag.
    pub is_canonical: bool,
    /// Linked EVM contract, or `null`.
    pub evm_contract: Option<EvmContract>,
    /// Display name, or `null`.
    pub full_name: Option<String>,
    /// Share of trading fees going to the deployer.
    pub deployer_trading_fee_share: Num,
    /// Absent on most tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployer_label: Option<String>,
}

/// Response of `spotMeta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotMeta {
    /// Spot pairs.
    pub universe: Vec<SpotPair>,
    /// Spot tokens.
    pub tokens: Vec<SpotToken>,
}

/// Response of `spotMetaAndAssetCtxs`: `[spotMeta, ctxs]`. The ctx array is not aligned with
/// `universe`; join on `ctx.coin == pair.name`.
pub type SpotMetaAndAssetCtxs = (SpotMeta, Vec<SpotAssetCtx>);

/// One builder dex in `perpDexs`. All ten keys are always present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpDex {
    /// Short name used as the coin prefix.
    pub name: String,
    /// Display name.
    pub full_name: String,
    /// Deployer address.
    pub deployer: String,
    /// Oracle updater address, or `null`.
    pub oracle_updater: Option<String>,
    /// Fee recipient address, or `null`.
    pub fee_recipient: Option<String>,
    /// `[coin, cap]` pairs.
    pub asset_to_streaming_oi_cap: Vec<(String, Num)>,
    /// `[permission, [addresses]]` pairs.
    pub sub_deployers: Vec<(String, Vec<String>)>,
    /// `[coin, multiplier]` pairs.
    pub asset_to_funding_multiplier: Vec<(String, Num)>,
    /// `[coin, rate]` pairs.
    pub asset_to_funding_interest_rate: Vec<(String, Num)>,
    /// Always empty at capture; element shape unverified.
    pub asset_to_funding_clamp: Vec<Unverified>,
}

/// Response of `perpDexs`. Element 0 is `null` (the first dex); the position is the dex index.
pub type PerpDexs = Vec<Option<PerpDex>>;

/// Response of `allPerpMetas`: one `meta` per perp dex.
pub type AllPerpMetas = Vec<Meta>;

/// Response of `exchangeStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeStatus {
    /// Always `null` at capture; non-null shape unverified.
    pub special_statuses: Option<Unverified>,
    /// Server clock, ms.
    pub time: u64,
}

// ---------------------------------------------------------------------------------------------
// Account data
// ---------------------------------------------------------------------------------------------

/// Response of `orderStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum OrderStatusResponse {
    /// The order exists under this user.
    Order {
        /// The order and its state.
        order: Box<OrderWithStatus>,
    },
    /// No such order under this user.
    UnknownOid,
}

/// Body of a funding ledger row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FundingDelta {
    /// A funding payment.
    Funding {
        /// Coin.
        coin: String,
        /// Signed USDC from the user's side (negative = paid).
        usdc: Num,
        /// Signed position size at settlement.
        szi: Num,
        /// Rate applied.
        funding_rate: Num,
        /// `null` on current rows, an integer on old ones.
        n_samples: Option<u64>,
    },
}

/// One `userFunding` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserFundingEntry {
    /// Settlement time, ms.
    pub time: u64,
    /// Always `0x` + 64 zeros.
    pub hash: String,
    /// The payment.
    pub delta: FundingDelta,
}

/// One day of volume in `userFees.dailyUserVlm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyUserVlm {
    /// `YYYY-MM-DD`.
    pub date: String,
    /// User's taker volume.
    pub user_cross: Num,
    /// User's maker volume.
    pub user_add: Num,
    /// Whole-exchange volume.
    pub exchange: Num,
}

/// One VIP fee tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VipTier {
    /// 14-day volume needed.
    pub ntl_cutoff: Num,
    /// Perp taker rate.
    pub cross: Num,
    /// Perp maker rate.
    pub add: Num,
    /// Spot taker rate.
    pub spot_cross: Num,
    /// Spot maker rate.
    pub spot_add: Num,
}

/// One market-maker rebate tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MmTier {
    /// Share of maker volume needed.
    pub maker_fraction_cutoff: Num,
    /// Maker rate (negative = rebate).
    pub add: Num,
}

/// VIP and market-maker tiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeTiers {
    /// Volume tiers.
    pub vip: Vec<VipTier>,
    /// Maker rebate tiers.
    pub mm: Vec<MmTier>,
}

/// A staking discount level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StakingDiscount {
    /// Stake needed, in basis points of max supply.
    pub bps_of_max_supply: Num,
    /// Fee discount.
    pub discount: Num,
}

/// The exchange-wide fee schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeSchedule {
    /// Base perp taker rate.
    pub cross: Num,
    /// Base perp maker rate.
    pub add: Num,
    /// Base spot taker rate.
    pub spot_cross: Num,
    /// Base spot maker rate.
    pub spot_add: Num,
    /// Tier tables.
    pub tiers: FeeTiers,
    /// Discount for referred users.
    pub referral_discount: Num,
    /// Staking discount levels.
    pub staking_discount_tiers: Vec<StakingDiscount>,
}

/// Response of `userFees`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserFees {
    /// 15 days of volume.
    pub daily_user_vlm: Vec<DailyUserVlm>,
    /// Exchange fee schedule.
    pub fee_schedule: FeeSchedule,
    /// The user's perp taker rate.
    pub user_cross_rate: Num,
    /// The user's perp maker rate.
    pub user_add_rate: Num,
    /// The user's spot taker rate.
    pub user_spot_cross_rate: Num,
    /// The user's spot maker rate.
    pub user_spot_add_rate: Num,
    /// Referral discount in effect.
    pub active_referral_discount: Num,
    /// `null` at capture; non-null shape unverified.
    pub trial: Option<Unverified>,
    /// Fee trial escrow.
    pub fee_trial_escrow: Num,
    /// `null` at capture; non-null shape unverified.
    pub next_trial_available_timestamp: Option<Unverified>,
    /// `null` at capture; non-null shape unverified.
    pub staking_link: Option<Unverified>,
    /// Staking discount in effect.
    pub active_staking_discount: StakingDiscount,
}

/// Response of `userRateLimit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRateLimit {
    /// Cumulative traded volume.
    pub cum_vlm: Num,
    /// Requests used.
    pub n_requests_used: u64,
    /// `10000 + floor(cumVlm)`.
    pub n_requests_cap: u64,
    /// Purchased surplus.
    pub n_requests_surplus: u64,
}

/// History of one `portfolio` period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioData {
    /// `[ms, equity]` points.
    pub account_value_history: Vec<(u64, Num)>,
    /// `[ms, pnl]` points.
    pub pnl_history: Vec<(u64, Num)>,
    /// Volume over the period.
    pub vlm: Num,
}

/// Response of `portfolio`: 8 `[period, data]` pairs in the order `day`, `week`, `month`,
/// `allTime`, `perpDay`, `perpWeek`, `perpMonth`, `perpAllTime`.
pub type Portfolio = Vec<(String, PortfolioData)>;

/// The period names of a `portfolio` response, in wire order.
pub const PORTFOLIO_PERIODS: [&str; 8] = [
    "day",
    "week",
    "month",
    "allTime",
    "perpDay",
    "perpWeek",
    "perpMonth",
    "perpAllTime",
];

/// One named API wallet (`extraAgents` row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraAgent {
    /// Agent name.
    pub name: String,
    /// Agent address.
    pub address: String,
    /// Expiry, ms.
    pub valid_until: u64,
}

/// Response of `userRole`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", content = "data", rename_all = "camelCase")]
pub enum UserRole {
    /// Address never seen.
    Missing,
    /// Normal account.
    User,
    /// API wallet.
    Agent {
        /// The master account.
        user: String,
    },
    /// Vault address.
    Vault,
    /// Sub-account.
    SubAccount {
        /// The master account.
        master: String,
    },
}

/// Response of `maxBuilderFee`: a bare integer in tenths of a basis point, `0` when unapproved.
pub type MaxBuilderFee = u64;

/// Who referred a user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferredBy {
    /// Referrer address.
    pub referrer: String,
    /// Referral code used.
    pub code: String,
}

/// A user's own standing as a referrer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "stage",
    content = "data",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReferrerState {
    /// Has a code.
    Ready {
        /// The user's code.
        code: String,
        /// Number of referred users.
        n_referrals: u64,
        /// Per-referral rows; shape not captured.
        referral_states: Vec<Unverified>,
    },
    /// Eligible but has not created a code.
    NeedToCreateCode,
    /// Must trade more first.
    NeedToTrade {
        /// Volume required.
        required: Num,
    },
}

/// Referral totals, overall or for one token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferralTotals {
    /// Cumulative volume.
    pub cum_vlm: Num,
    /// Rewards not yet claimed.
    pub unclaimed_rewards: Num,
    /// Rewards claimed.
    pub claimed_rewards: Num,
    /// Builder rewards.
    pub builder_rewards: Num,
}

/// Response of `referral`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Referral {
    /// Referrer, or `null`.
    pub referred_by: Option<ReferredBy>,
    /// Cumulative volume.
    pub cum_vlm: Num,
    /// Rewards not yet claimed.
    pub unclaimed_rewards: Num,
    /// Rewards claimed.
    pub claimed_rewards: Num,
    /// Builder rewards.
    pub builder_rewards: Num,
    /// Standing as a referrer.
    pub referrer_state: ReferrerState,
    /// Row shape not captured.
    pub reward_history: Vec<Unverified>,
    /// `[token, totals]` pairs.
    pub token_to_state: Vec<(u32, ReferralTotals)>,
}

/// One sub-account (docs-only shape; every live probe returned `null`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubAccount {
    /// Sub-account name.
    pub name: String,
    /// Sub-account address.
    pub sub_account_user: String,
    /// Master address.
    pub master: String,
    /// Perp state of the sub-account.
    pub clearinghouse_state: ClearinghouseState,
    /// Spot state of the sub-account.
    pub spot_state: SpotClearinghouseState,
}

/// A typed `/info` response body. Serializes as the bare body (no wrapper).
///
/// Use [`InfoResponse::from_value`] or [`InfoResponse::from_json`] to parse a body, since the
/// body alone does not say which type it is; the request does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[allow(missing_docs)]
pub enum InfoResponse {
    Meta(Meta),
    MetaAndAssetCtxs(MetaAndAssetCtxs),
    AllMids(AllMids),
    L2Book(L2Book),
    CandleSnapshot(Vec<Candle>),
    FundingHistory(Vec<FundingHistoryEntry>),
    PredictedFundings(PredictedFundings),
    SpotMeta(SpotMeta),
    SpotMetaAndAssetCtxs(SpotMetaAndAssetCtxs),
    PerpDexs(PerpDexs),
    AllPerpMetas(AllPerpMetas),
    ExchangeStatus(ExchangeStatus),
    ClearinghouseState(ClearinghouseState),
    SpotClearinghouseState(SpotClearinghouseState),
    OpenOrders(Vec<BasicOrder>),
    FrontendOpenOrders(Vec<FrontendOrder>),
    OrderStatus(OrderStatusResponse),
    HistoricalOrders(Vec<OrderWithStatus>),
    UserFills(Vec<Fill>),
    UserFillsByTime(Vec<Fill>),
    UserFunding(Vec<UserFundingEntry>),
    UserFees(Box<UserFees>),
    UserRateLimit(UserRateLimit),
    Portfolio(Portfolio),
    ExtraAgents(Vec<ExtraAgent>),
    UserRole(UserRole),
    MaxBuilderFee(MaxBuilderFee),
    Referral(Box<Referral>),
    /// `None` is the JSON `null` returned when the user has no sub-accounts.
    SubAccounts(Option<Vec<SubAccount>>),
}

impl InfoResponse {
    /// Parses a response body as the type that answers `request`.
    pub fn from_value(request: &InfoRequest, body: Value) -> Result<Self, serde_json::Error> {
        use serde_json::from_value as fv;
        Ok(match request {
            InfoRequest::Meta { .. } => Self::Meta(fv(body)?),
            InfoRequest::MetaAndAssetCtxs { .. } => Self::MetaAndAssetCtxs(fv(body)?),
            InfoRequest::AllMids { .. } => Self::AllMids(fv(body)?),
            InfoRequest::L2Book { .. } => Self::L2Book(fv(body)?),
            InfoRequest::CandleSnapshot { .. } => Self::CandleSnapshot(fv(body)?),
            InfoRequest::FundingHistory { .. } => Self::FundingHistory(fv(body)?),
            InfoRequest::PredictedFundings => Self::PredictedFundings(fv(body)?),
            InfoRequest::SpotMeta => Self::SpotMeta(fv(body)?),
            InfoRequest::SpotMetaAndAssetCtxs => Self::SpotMetaAndAssetCtxs(fv(body)?),
            InfoRequest::PerpDexs => Self::PerpDexs(fv(body)?),
            InfoRequest::AllPerpMetas => Self::AllPerpMetas(fv(body)?),
            InfoRequest::ExchangeStatus => Self::ExchangeStatus(fv(body)?),
            InfoRequest::ClearinghouseState { .. } => Self::ClearinghouseState(fv(body)?),
            InfoRequest::SpotClearinghouseState { .. } => Self::SpotClearinghouseState(fv(body)?),
            InfoRequest::OpenOrders { .. } => Self::OpenOrders(fv(body)?),
            InfoRequest::FrontendOpenOrders { .. } => Self::FrontendOpenOrders(fv(body)?),
            InfoRequest::OrderStatus { .. } => Self::OrderStatus(fv(body)?),
            InfoRequest::HistoricalOrders { .. } => Self::HistoricalOrders(fv(body)?),
            InfoRequest::UserFills { .. } => Self::UserFills(fv(body)?),
            InfoRequest::UserFillsByTime { .. } => Self::UserFillsByTime(fv(body)?),
            InfoRequest::UserFunding { .. } => Self::UserFunding(fv(body)?),
            InfoRequest::UserFees { .. } => Self::UserFees(fv(body)?),
            InfoRequest::UserRateLimit { .. } => Self::UserRateLimit(fv(body)?),
            InfoRequest::Portfolio { .. } => Self::Portfolio(fv(body)?),
            InfoRequest::ExtraAgents { .. } => Self::ExtraAgents(fv(body)?),
            InfoRequest::UserRole { .. } => Self::UserRole(fv(body)?),
            InfoRequest::MaxBuilderFee { .. } => Self::MaxBuilderFee(fv(body)?),
            InfoRequest::Referral { .. } => Self::Referral(fv(body)?),
            InfoRequest::SubAccounts { .. } => Self::SubAccounts(fv(body)?),
        })
    }

    /// Parses response text as the type that answers `request`.
    pub fn from_json(request: &InfoRequest, body: &str) -> Result<Self, serde_json::Error> {
        Self::from_value(request, serde_json::from_str(body)?)
    }
}
