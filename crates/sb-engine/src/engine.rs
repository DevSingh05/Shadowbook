//! The deterministic state machine: `(state, event) -> (state, effects)`.
//!
//! [`Engine`] owns everything: mirrored markets, paper accounts, orders and the queue of commands
//! waiting for their arrival time. It reads no clock and does no I/O; time only moves when a
//! [`MarketEvent`] or a command says so. All collections iterate in key order, so the same inputs
//! in the same order give bit-identical state and effects.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use sb_core::{
    Address, AssetMeta, Coin, L4Book, Level, MarketEvent, OrderDiff, Px, Side, Sz, TimeMs, Usd,
};
use serde::{Deserialize, Serialize};

use crate::challenge::Challenge;
use crate::market::{Market, better};
use crate::policy::{self, OversizedReduceOnly};
use crate::queue::{QueueParams, QueueState};
use crate::rules;
use crate::types::*;

pub(crate) const MS_PER_DAY: u64 = 86_400_000;
const MS_PER_HOUR: u64 = 3_600_000;
/// The cancel error of `exchange.md` 13.1.
const ERR_MISSING_ORDER: &str = "Order was never placed, already canceled, or filled.";

fn default_true() -> bool {
    true
}

fn default_liq_threshold() -> Usd {
    policy::LIQ_PARTIAL_THRESHOLD
}

/// Settings of an [`Engine`]. Part of the serialized state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Balance of an account created without an explicit one.
    pub starting_balance: Usd,
    /// Create an account the first time a command names an unknown address. When `false` such a
    /// command gets `Must deposit before performing actions. User: 0x…`.
    pub auto_create_accounts: bool,
    /// Mode a new account starts in (`Default`, or `Unified` for bots that expect a unified
    /// account, as nofx does by default).
    #[serde(default, skip_serializing_if = "Abstraction::is_default_mode")]
    pub new_account_mode: Abstraction,
    /// Share of unexplained level shrinkage assumed to be ahead of a resting order
    /// (`market-data-measurements.md` 8.3 rule 3), for coins without an entry in `queue`.
    pub cancel_share: Decimal,
    /// Per-coin estimator settings; a coin listed here ignores `cancel_share`. The default holds
    /// the values calibrated in `docs/accuracy.md`. Snapshots written before this field load with
    /// an empty map, so they keep the behaviour they were written with.
    #[serde(default)]
    pub queue: BTreeMap<Coin, QueueParams>,
    /// Perp taker fee rate (base tier).
    pub taker_fee_rate: Decimal,
    /// Perp maker fee rate (base tier).
    pub maker_fee_rate: Decimal,
    /// An order larger than this share of visible depth raises [`Warning::LargeOrder`].
    pub depth_warning_share: Decimal,
    /// Carry consumption between samples. Old recordings replay with the old rule.
    #[serde(default, skip_serializing_if = "is_false")]
    pub carry_consumption: bool,
    /// Fraction unavailable during a large taker walk (stress scenario).
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub impact_share: Decimal,
    /// Levels per side the feed delivers; a side with fewer levels is fully visible.
    pub visible_levels: usize,
    /// First order id handed out.
    pub first_oid: Oid,
    /// What to do with a reduce-only order larger than the position.
    pub oversized_reduce_only: OversizedReduceOnly,
    /// Run the liquidation process on mark updates (trading-rules 11).
    #[serde(default = "default_true")]
    pub liquidations: bool,
    /// Notional above which a liquidation sends only 20% of the position (trading-rules 11.3:
    /// 100000 on mainnet, 10000 on testnet).
    #[serde(default = "default_liq_threshold")]
    pub liquidation_partial_threshold: Usd,
    /// How much closed history each account keeps (issue #32).
    #[serde(default)]
    pub retention: Retention,
    /// Enforce mainnet's address-based action limit (trading-rules 13.2): `10000 + floor(cumVlm)`
    /// requests, a larger allowance for cancels, and one request every 10 s once exhausted. On
    /// by default; states written before it existed load with it off and serialize without it,
    /// so their recordings replay byte for byte.
    #[serde(default, skip_serializing_if = "is_false")]
    pub address_rate_limit: bool,
    /// Traded volume (`cumVlm`) a master needs before `createSubAccount` succeeds. Mainnet asks
    /// for 100000 USDC; zero (the default, and what older states load with) lifts the
    /// requirement so a fresh paper account can open sub-accounts.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub sub_account_min_volume: Usd,
    /// USDC `createVault` charges on top of the initial deposit. Mainnet charges 10000 ("a 10k
    /// USDC gas fee", vault leader docs); zero (the default, and what older states load with)
    /// lets a fresh paper account open a vault.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub vault_create_fee: Usd,
    /// Compute hourly funding from the engine's own book and oracle (trading-rules 8.1) for
    /// main-dex perps, for an hour that got no mirrored settlement within a minute. For replays
    /// of recordings without settlements; off (the default) everywhere else.
    #[serde(default, skip_serializing_if = "is_false")]
    pub synthetic_funding: bool,
    /// Close a backstopped scope with negative equity against opposite-side paper accounts
    /// (trading-rules 11.3 step 4) instead of handing it all to the liquidator vault. Off by
    /// default: mainnet's vault took a bankrupt cross account at prices in the trader's favour
    /// with no ADL fill anywhere (`policy::backstop_px`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_deleverage: bool,
    /// Traded volume (`cumVlm`) an account needs before `scheduleCancel` succeeds. Mainnet asks
    /// for 1000000 USDC ([`policy::SCHEDULE_CANCEL_VOLUME`]); zero (the default, and what older
    /// states load with) lets a fresh paper account use the dead man's switch.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub schedule_cancel_min_volume: Usd,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Per-account caps on the rows that only ever grow. Open orders, positions and balances are
/// always kept. Pruning drops the oldest rows first and depends only on the engine's own state,
/// so a replay prunes exactly the same rows.
///
/// A list is trimmed back to its cap once it exceeds the cap by an eighth, so a long list is not
/// shifted on every new row; reads only ever see the newest `cap` rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Retention {
    /// Rows of `historicalOrders` (one per status change). Hyperliquid returns at most 2000.
    /// A closed order whose last row is pruned is forgotten too (`orderStatus` answers
    /// `unknownOid` for it), along with its cloid.
    pub history_rows: usize,
    /// Fills. Hyperliquid keeps the 10000 most recent reachable through `userFillsByTime`.
    pub fills: usize,
    /// Funding payments (`userFunding`).
    pub funding: usize,
    /// UTC days of `(taker, maker)` volume; `userFees` shows 15.
    pub volume_days: u64,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            history_rows: 2000,
            fills: 10000,
            funding: 10000,
            volume_days: 30,
        }
    }
}

/// Applies the address-based limit (trading-rules 13.2) to a request already counted in
/// `n_requests`; the counter keeps counting while throttled, as mainnet's does. Past the cap
/// (cancels: the larger cancel cap) a request goes through only if none did on the throttled
/// allowance in the last 10 s; otherwise it gets mainnet's rejection.
fn address_limit(a: &mut Account, cancels: bool, now: TimeMs) -> Option<String> {
    let cap = policy::request_cap(a.cum_vlm);
    let limit = if cancels {
        policy::cancel_cap(cap)
    } else {
        cap
    };
    let used = a.n_requests.saturating_sub(a.reserved_requests);
    if used <= limit {
        return None;
    }
    if a.throttled_at
        .is_some_and(|t| now < t.saturating_add(policy::RATE_LIMIT_THROTTLED_INTERVAL_MS))
    {
        return Some(policy::err_too_many_requests(used, limit, a.cum_vlm));
    }
    a.throttled_at = Some(now);
    None
}

/// The newest `cap` rows of a list kept oldest first.
fn newest<T>(rows: &[T], cap: usize) -> &[T] {
    &rows[rows.len().saturating_sub(cap)..]
}

/// Rows to drop from the front of a list of `len` rows with this cap: none until the list is an
/// eighth over the cap, then back down to the cap.
fn excess(len: usize, cap: usize) -> usize {
    if len > cap.saturating_add(cap / 8) {
        len - cap
    } else {
        0
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            starting_balance: dec!(10000),
            auto_create_accounts: true,
            new_account_mode: Abstraction::Default,
            cancel_share: dec!(0.5),
            queue: calibrated_queue_params(),
            taker_fee_rate: dec!(0.00045),
            maker_fee_rate: dec!(0.00015),
            depth_warning_share: dec!(0.25),
            carry_consumption: true,
            impact_share: Decimal::ZERO,
            visible_levels: 20,
            first_oid: 1,
            oversized_reduce_only: OversizedReduceOnly::Clip,
            liquidations: true,
            liquidation_partial_threshold: policy::LIQ_PARTIAL_THRESHOLD,
            retention: Retention::default(),
            address_rate_limit: true,
            sub_account_min_volume: Decimal::ZERO,
            vault_create_fee: Decimal::ZERO,
            schedule_cancel_min_volume: Decimal::ZERO,
            synthetic_funding: false,
            auto_deleverage: false,
        }
    }
}

/// The per-coin estimator settings measured in `docs/accuracy.md`.
pub fn calibrated_queue_params() -> BTreeMap<Coin, QueueParams> {
    BTreeMap::from([
        (
            "BTC".to_string(),
            QueueParams {
                cancel_share: dec!(0.8),
                churn_share: dec!(0),
            },
        ),
        (
            "ETH".to_string(),
            QueueParams {
                cancel_share: dec!(0.0),
                churn_share: dec!(0),
            },
        ),
    ])
}

impl EngineConfig {
    /// The estimator settings of one coin.
    pub fn queue_params(&self, coin: &str) -> QueueParams {
        self.queue.get(coin).copied().unwrap_or(QueueParams {
            cancel_share: self.cancel_share,
            ..QueueParams::default()
        })
    }
}

/// Stored state of one coin in one account. Margin figures are never stored (trading-rules 14).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// Signed size; zero when flat.
    pub szi: Sz,
    /// Cost basis, `|szi| × entry price`.
    pub entry_ntl: Usd,
    /// Leverage setting; `None` until `updateLeverage` is used (then the default applies).
    pub leverage: Option<u32>,
    /// Funding paid since the account first held the coin.
    pub funding_all_time: Usd,
    /// Funding paid since the position was opened.
    pub funding_since_open: Usd,
    /// Funding paid since the size last changed.
    pub funding_since_change: Usd,
    /// Margin mode: `Some(true)` isolated, `Some(false)` cross, `None` the asset's default
    /// (isolated for `onlyIsolated` assets, else cross).
    #[serde(default)]
    pub isolated: Option<bool>,
    /// Isolated positions only: the position's cash leg (`leverage.rawUsd`, trading-rules 12):
    /// margin + entry notional for shorts, margin − entry notional for longs. Zero when cross or
    /// flat.
    #[serde(default)]
    pub iso_raw_usd: Usd,
}

impl Position {
    /// Size-weighted average entry price; zero when flat.
    pub fn entry_px(&self) -> Px {
        if self.szi.is_zero() {
            Decimal::ZERO
        } else {
            self.entry_ntl / self.szi.abs()
        }
    }
}

/// One paper account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Net USDC cash in the `totalRawUsd` convention: deposits + realised PnL − fees ± funding −
    /// cost of open positions. Account value is `cash + Σ szi × mark`.
    pub cash: Usd,
    /// Per-coin state, including flat coins whose leverage was set.
    pub positions: BTreeMap<Coin, Position>,
    /// Open order ids.
    pub open_orders: BTreeSet<Oid>,
    /// Latest order for each client order id.
    pub cloids: BTreeMap<Cloid, Oid>,
    /// One snapshot per order status change, oldest first.
    pub history: Vec<Order>,
    /// Fills, oldest first.
    pub fills: Vec<Fill>,
    /// Funding payments, oldest first.
    pub funding: Vec<FundingPayment>,
    /// Cumulative traded notional.
    pub cum_vlm: Usd,
    /// `(taker, maker)` volume per UTC day (days since the epoch).
    pub daily_vlm: BTreeMap<u64, (Usd, Usd)>,
    /// Requests counted for `userRateLimit`.
    pub n_requests: u64,
    /// Requests bought with `reserveRequestWeight`: they offset `n_requests`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub reserved_requests: u64,
    /// When a request last went through on the one-per-10-seconds allowance of an exhausted
    /// address rate limit (trading-rules 13.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throttled_at: Option<TimeMs>,
    /// Pending `scheduleCancel` time.
    pub schedule_cancel: Option<TimeMs>,
    /// UTC day of the last scheduled-cancel trigger and how many fired that day.
    pub schedule_triggers: (u64, u32),
    /// End of the cooldown after a partial liquidation (trading-rules 11.3).
    #[serde(default)]
    pub liq_cooldown_until: Option<TimeMs>,
    /// HYPE staked, for the staking fee discount (trading-rules 7.1). Set by the admin API.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub hype_staked: Decimal,
    /// A referral code is set: 4% off fees for the first $25M of volume (trading-rules 7.1).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub referred: bool,
    /// Cross balance of each builder (HIP-3) perp dex the account sent collateral to, in that
    /// dex's collateral token, same convention as `cash`. Each dex is its own clearinghouse
    /// (`info.md` 5.1): its positions are margined by this balance alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dex_cash: BTreeMap<String, Usd>,
    /// Spot token balances by token name. A token stays listed once held.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spot: BTreeMap<String, SpotBalance>,
    /// TWAP orders by id, running and done.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub twaps: BTreeMap<u64, Twap>,
    /// Account mode; recordings made before it existed read as `Default`.
    #[serde(default, skip_serializing_if = "Abstraction::is_default_mode")]
    pub abstraction: Abstraction,
    /// Prop-firm challenge rules and their state, set by the admin API ([`crate::challenge`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenge: Option<Challenge>,
}

/// One spot token balance (`spotClearinghouseState.balances[]` without `hold`, which is
/// recomputed from open orders).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotBalance {
    /// `spotMeta.tokens[].index`.
    pub token: u32,
    /// Total amount, held part included.
    pub total: Decimal,
    /// Cost of the amount bought, in the quote token it was bought with (`entryNtl`).
    pub entry_ntl: Decimal,
}

impl Account {
    /// All USDC cash of the first dex: the cross balance plus every isolated position's `rawUsd`
    /// (`marginSummary.totalRawUsd`).
    pub fn total_cash(&self) -> Usd {
        self.total_cash_in("")
    }

    /// `totalRawUsd` of one perp dex (`""` = the first dex).
    pub fn total_cash_in(&self, dex: &str) -> Usd {
        self.cash_of(dex)
            + self
                .positions
                .iter()
                .filter(|(c, _)| coin_dex(c) == dex)
                .map(|(_, p)| p.iso_raw_usd)
                .sum::<Usd>()
    }

    /// Cross balance of a perp dex (`""` = the first dex).
    pub fn cash_of(&self, dex: &str) -> Usd {
        if dex.is_empty() {
            self.cash
        } else {
            self.dex_cash.get(dex).copied().unwrap_or_default()
        }
    }

    /// Mutable cross balance of a perp dex (`""` = the first dex).
    pub fn cash_mut(&mut self, dex: &str) -> &mut Usd {
        if dex.is_empty() {
            &mut self.cash
        } else {
            self.dex_cash.entry(dex.to_string()).or_default()
        }
    }

    /// Spot balance of a token (zero when never held).
    pub fn spot_total(&self, token: &str) -> Decimal {
        self.spot.get(token).map_or(Decimal::ZERO, |b| b.total)
    }
}

/// The first dex's collateral and the spot quote token unified accounts share (token index 0).
pub(crate) const USDC: &str = "USDC";

/// The perp dex a coin trades on: `""` for the first dex (and spot), else the builder dex name.
pub fn coin_dex(coin: &str) -> &str {
    sb_core::dex_of(coin).unwrap_or("")
}

/// Account totals recomputed from the latest reference prices.
pub(crate) struct Totals {
    /// Cross balance plus unrealised PnL of cross positions.
    pub cross_value: Usd,
    /// `Σ |szi| × mark` over cross positions.
    pub cross_ntl: Usd,
    /// Initial margin of cross positions.
    pub cross_margin_used: Usd,
    /// Maintenance margin of cross positions.
    pub cross_maintenance: Usd,
    /// Margin reserved by resting orders (drawn from the cross balance).
    pub reserved: Usd,
    /// What cross positions keep back from a transfer: per position `max(initial margin, 10% of
    /// notional)` on the first dex, the initial margin alone on a builder dex
    /// (`policy::transfer_margin`).
    pub transfer_margin: Usd,
    /// `Σ (rawUsd + szi × mark)` over isolated positions.
    pub iso_equity: Usd,
    /// `Σ |szi| × mark` over isolated positions.
    pub iso_ntl: Usd,
}

impl Totals {
    pub(crate) fn account_value(&self) -> Usd {
        self.cross_value + self.iso_equity
    }

    /// Cross margin free for new orders.
    pub(crate) fn cross_free(&self) -> Usd {
        self.cross_value - self.cross_margin_used - self.reserved
    }

    /// What may leave the cross account: the transfer requirement of trading-rules 10.1.
    pub(crate) fn cross_transferable(&self) -> Usd {
        self.cross_value - self.transfer_margin - self.reserved
    }
}

/// How a new order hangs together with others (TP/SL groupings, modify carry-over).
#[derive(Clone, Debug, Default)]
pub(crate) struct Link {
    pub parent: Option<Oid>,
    pub children: Vec<Oid>,
    pub position_tpsl: bool,
    pub waiting: bool,
    /// Priority fee rate (`p / 1e8`) of the batch; 0 for none.
    pub priority: u64,
}

/// The paper exchange. See the crate documentation for the shape of the API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Engine {
    pub(crate) config: EngineConfig,
    pub(crate) now: TimeMs,
    pub(crate) assets: BTreeMap<Coin, AssetMeta>,
    pub(crate) markets: BTreeMap<Coin, Market>,
    pub(crate) accounts: BTreeMap<Address, Account>,
    /// Agent wallet -> master account.
    pub(crate) agents: BTreeMap<Address, Address>,
    /// Every order ever seen, including rejected ones.
    pub(crate) orders: BTreeMap<Oid, Order>,
    /// Ids of orders on the book per coin (untriggered and waiting orders are not on the book).
    pub(crate) resting: BTreeMap<Coin, BTreeSet<Oid>>,
    /// Ids of untriggered trigger orders per coin.
    #[serde(default)]
    pub(crate) triggers: BTreeMap<Coin, BTreeSet<Oid>>,
    /// Commands waiting for their arrival time, sorted by `(apply_at, sequence)`.
    pub(crate) pending: Vec<(u64, Submission)>,
    pub(crate) next_oid: Oid,
    pub(crate) next_tid: u64,
    pub(crate) next_seq: u64,
    /// Next liquidation id.
    #[serde(default)]
    pub(crate) next_lid: u64,
    /// Coins at their open-interest cap (trading-rules 4.3), mirrored from mainnet.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) oi_capped: BTreeSet<Coin>,
    /// End of a post-only window ([`Command::SetPostOnlyWindow`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) post_only_until: Option<TimeMs>,
    /// Order-level books of coins fed by an order-level source (issue #48). Paper orders placed
    /// while one is present count their queue from it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) l4: BTreeMap<Coin, L4Book>,
    /// The TWAP whose slice is being placed: slices are exempt from the minimum order value,
    /// and their fills carry its id.
    #[serde(skip)]
    pub(crate) twap_slice: Option<u64>,
    /// Sub-accounts by address ([`crate::subaccount`]). States written before sub-accounts
    /// existed have none and serialize without the key, so their recordings replay byte for byte.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) sub_accounts: BTreeMap<Address, crate::subaccount::SubAccountLink>,
    /// Vaults by address ([`crate::vault`]); absent from states written before vaults existed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) vaults: BTreeMap<Address, crate::vault::Vault>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(EngineConfig::default())
    }
}

impl Engine {
    /// An empty exchange.
    pub fn new(config: EngineConfig) -> Self {
        Self {
            now: 0,
            assets: BTreeMap::new(),
            markets: BTreeMap::new(),
            accounts: BTreeMap::new(),
            agents: BTreeMap::new(),
            orders: BTreeMap::new(),
            resting: BTreeMap::new(),
            triggers: BTreeMap::new(),
            pending: Vec::new(),
            next_oid: config.first_oid,
            next_tid: 1,
            next_seq: 1,
            next_lid: 1,
            twap_slice: None,
            oi_capped: BTreeSet::new(),
            post_only_until: None,
            l4: BTreeMap::new(),
            sub_accounts: BTreeMap::new(),
            vaults: BTreeMap::new(),
            config,
        }
    }

    // ---------------------------------------------------------------------------------------
    // Inputs
    // ---------------------------------------------------------------------------------------

    /// Apply one market event and return everything it caused, including the results of queued
    /// commands that became due.
    ///
    /// A queued command is applied before the first market-data event whose time is later than
    /// its `apply_at`, so it sees the last book state at or before its arrival time. A
    /// [`MarketEvent::Clock`] also releases commands due exactly at its time.
    pub fn apply_event(&mut self, event: &MarketEvent) -> Vec<Effect> {
        let mut fx = Vec::new();
        let t = event.time_ms();
        let inclusive = matches!(event, MarketEvent::Clock { .. });
        while self
            .pending
            .first()
            .is_some_and(|(_, s)| s.apply_at < t || (inclusive && s.apply_at == t))
        {
            let (seq, s) = self.pending.remove(0);
            self.advance(s.apply_at, &mut fx);
            self.run(seq, s, &mut fx);
        }
        self.advance(t, &mut fx);
        match event {
            MarketEvent::Meta { assets, .. } => {
                self.assets = assets.iter().map(|a| (a.coin.clone(), a.clone())).collect();
            }
            MarketEvent::Book {
                coin,
                time_ms,
                bids,
                asks,
            } => {
                let market = self.markets.entry(coin.clone()).or_default();
                if !self.config.carry_consumption {
                    market.forget_consumption();
                }
                market.apply_book(*time_ms, bids, asks);
                self.sample_book(coin);
                self.on_fallback_mark(coin, &mut fx);
            }
            MarketEvent::Bbo {
                coin,
                time_ms,
                bid,
                ask,
            } => {
                let market = self.markets.entry(coin.clone()).or_default();
                market.overlay(bid.as_ref(), ask.as_ref(), self.config.carry_consumption);
                market.note_touch(*time_ms);
                self.sample_bbo(coin, bid.as_ref(), ask.as_ref());
                self.on_fallback_mark(coin, &mut fx);
            }
            MarketEvent::Trade {
                coin,
                time_ms,
                px,
                sz,
                aggressor,
                hash,
                ..
            } => {
                self.on_trade(coin, *time_ms, *px, *sz, *aggressor, hash, &mut fx);
            }
            MarketEvent::AssetCtx {
                coin,
                mark_px,
                oracle_px,
                ..
            } => {
                let m = self.markets.entry(coin.clone()).or_default();
                m.mark_px = Some(*mark_px);
                m.oracle_px = Some(*oracle_px);
                self.on_mark(coin, &mut fx);
            }
            MarketEvent::FundingSettlement {
                coin,
                time_ms,
                rate,
                oracle_px,
            } => {
                let m = self.markets.entry(coin.clone()).or_default();
                m.oracle_px = Some(*oracle_px);
                // Funding settles once per hour (trading-rules 8.2). A settlement delivered again
                // (a feed reconnect, a replayed recording) must not be paid twice.
                let hour = time_ms.saturating_add(MS_PER_HOUR / 2) / MS_PER_HOUR;
                if m.last_funding_hour.is_none_or(|h| hour > h) {
                    m.last_funding_hour = Some(hour);
                    self.settle_funding(coin, *time_ms, *rate, *oracle_px, &mut fx);
                }
            }
            MarketEvent::OrderBook {
                coin, bids, asks, ..
            } => {
                self.l4
                    .insert(coin.clone(), L4Book::from_orders(bids, asks));
            }
            MarketEvent::OrderDiffs { coin, diffs, .. } => self.on_order_diffs(coin, diffs),
            MarketEvent::Gap { coin, reason, .. } => {
                // Order-level state across a gap is unknown: back to the estimate until the
                // source sends a new snapshot.
                self.l4.retain(|c, _| coin.as_ref().is_some_and(|g| g != c));
                if self.config.carry_consumption {
                    for (name, m) in &mut self.markets {
                        if coin.as_ref().is_none_or(|c| c == name) {
                            m.forget_consumption();
                        }
                    }
                }
                for o in self.orders.values_mut().filter(|o| o.status.is_open()) {
                    if coin.as_ref().is_none_or(|c| *c == o.coin)
                        && let Some(q) = o.queue.as_mut()
                    {
                        q.in_gap = true;
                        q.exact = None;
                    }
                }
                fx.push(Effect::Warning {
                    account: None,
                    warning: Warning::FeedGap {
                        coin: coin.clone(),
                        reason: reason.clone(),
                    },
                });
            }
            MarketEvent::Clock { .. } => {}
            MarketEvent::OutcomeSettled {
                outcome,
                settle_fraction,
                ..
            } => self.settle_outcome(*outcome, *settle_fraction, &mut fx),
        }
        // Spot fills of resting orders credit spot USDC: back into the unified pool.
        let unified: Vec<Address> = self
            .accounts
            .iter()
            .filter(|(_, a)| a.abstraction == Abstraction::Unified)
            .map(|(k, _)| k.clone())
            .collect();
        for a in unified {
            self.unified_sweep(&a);
        }
        self.check_challenges(&mut fx);
        self.enforce_retention();
        fx
    }

    /// Whether a command may spend spot USDC: a spot bid quoted in USDC.
    fn spends_spot_usdc(&self, command: &Command) -> bool {
        let spot_bid = |o: &OrderRequest| {
            o.side == Side::Bid
                && self
                    .assets
                    .get(&o.coin)
                    .and_then(|m| m.spot.as_ref())
                    .is_some_and(|p| p.quote.name == USDC)
        };
        match command {
            Command::Order { orders, .. } => orders.iter().any(spot_bid),
            Command::BatchModify { modifies } => modifies.iter().any(|m| spot_bid(&m.order)),
            Command::UserOutcome {
                op: crate::outcome::OutcomeOp::Split { .. },
            } => true,
            _ => false,
        }
    }

    /// Unified account: move everything the first dex's cross balance can spare to spot USDC,
    /// so a spot order sees the one balance. [`Engine::unified_sweep`] moves back what is left.
    pub(crate) fn unified_fund_spot(&mut self, account: &Address) {
        let Some(acct) = self.accounts.get(account) else {
            return;
        };
        if acct.abstraction != Abstraction::Unified {
            return;
        }
        let amount = self.totals_in(acct, "").cross_transferable();
        if amount <= Decimal::ZERO {
            return;
        }
        if let Some(acct) = self.accounts.get_mut(account) {
            *acct.cash_mut("") -= amount;
            let b = acct.spot.entry(USDC.to_string()).or_default();
            b.total += amount;
        }
    }

    /// Unified account: spot USDC that no open order holds goes into the cross balance.
    pub(crate) fn unified_sweep(&mut self, account: &Address) {
        let Some(acct) = self.accounts.get(account) else {
            return;
        };
        if acct.abstraction != Abstraction::Unified {
            return;
        }
        // Perp balances hold 6 decimals (issue #46); dust below that stays on the spot side.
        let free = (acct.spot_total(USDC) - self.spot_hold(acct, USDC, None))
            .round_dp_with_strategy(6, RoundingStrategy::ToZero);
        if free <= Decimal::ZERO {
            return;
        }
        if let Some(acct) = self.accounts.get_mut(account) {
            if let Some(b) = acct.spot.get_mut(USDC) {
                b.total -= free;
            }
            *acct.cash_mut("") += free;
        }
    }

    /// Queue a command. It is applied when market time passes `apply_at` (see
    /// [`Engine::apply_event`]) and answered with an [`Effect::CommandResult`] carrying its
    /// `request_id`. Commands with the same `apply_at` are applied in submission order.
    pub fn submit(&mut self, submission: Submission) {
        let seq = self.take_seq();
        let key = (submission.apply_at, seq);
        let at = self
            .pending
            .partition_point(|(s, sub)| (sub.apply_at, *s) < key);
        self.pending.insert(at, (seq, submission));
    }

    /// Apply a command immediately against the current book, at `max(now, apply_at)`. Meant for
    /// tests and for callers that model no latency.
    pub fn execute(&mut self, submission: Submission) -> Vec<Effect> {
        let mut fx = Vec::new();
        let seq = self.take_seq();
        self.advance(submission.apply_at, &mut fx);
        self.run(seq, submission, &mut fx);
        self.enforce_retention();
        fx
    }

    /// Apply [`Retention`] to every account: drop the oldest closed-history rows, fills and
    /// funding rows beyond the caps, and forget closed orders whose last history row was dropped.
    fn enforce_retention(&mut self) {
        let r = &self.config.retention;
        let today = self.now / MS_PER_DAY;
        let mut forgotten: Vec<(Address, Order)> = Vec::new();
        for (addr, acct) in &mut self.accounts {
            let n = excess(acct.history.len(), r.history_rows);
            if n > 0 {
                forgotten.extend(acct.history.drain(..n).map(|o| (addr.clone(), o)));
            }
            let n = excess(acct.fills.len(), r.fills);
            acct.fills.drain(..n);
            let n = excess(acct.funding.len(), r.funding);
            acct.funding.drain(..n);
            let first_day = today.saturating_sub(r.volume_days.saturating_sub(1));
            if acct
                .daily_vlm
                .first_key_value()
                .is_some_and(|(d, _)| *d < first_day)
            {
                acct.daily_vlm = acct.daily_vlm.split_off(&first_day);
            }
        }
        for (addr, row) in forgotten {
            // A dropped row is the last trace of a closed order when it is the order's final
            // status change; the order's earlier rows are older and already gone.
            let last = self.orders.get(&row.oid).is_some_and(|o| {
                !o.status.is_open()
                    && o.status == row.status
                    && o.status_timestamp == row.status_timestamp
                    && o.account == addr
            });
            if !last {
                continue;
            }
            self.orders.remove(&row.oid);
            if let Some(acct) = self.accounts.get_mut(&addr)
                && let Some(c) = &row.cloid
                && acct.cloids.get(c) == Some(&row.oid)
            {
                acct.cloids.remove(c);
            }
        }
    }

    /// Number of commands still waiting for their arrival time.
    pub fn pending_commands(&self) -> usize {
        self.pending.len()
    }

    /// The highest request id among the commands still waiting, so a caller that numbers
    /// commands can carry on above it (after a restart from a snapshot, say).
    pub fn max_pending_request_id(&self) -> Option<u64> {
        self.pending.iter().map(|(_, s)| s.request_id).max()
    }

    // ---------------------------------------------------------------------------------------
    // Time
    // ---------------------------------------------------------------------------------------

    pub(crate) fn take_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    /// Move the clock forward (never back) and fire scheduled cancels that became due.
    fn advance(&mut self, t: TimeMs, fx: &mut Vec<Effect>) {
        if self.config.synthetic_funding && t >= self.now {
            self.synthetic_funding(t, fx);
        }
        self.now = self.now.max(t);
        let now = self.now;
        let due: Vec<(TimeMs, Address)> = self
            .accounts
            .iter()
            .filter_map(|(a, acct)| {
                acct.schedule_cancel
                    .filter(|s| *s <= now)
                    .map(|s| (s, a.clone()))
            })
            .collect();
        for (when, addr) in due {
            let Some(acct) = self.accounts.get_mut(&addr) else {
                continue;
            };
            acct.schedule_cancel = None;
            let day = when / MS_PER_DAY;
            if acct.schedule_triggers.0 != day {
                acct.schedule_triggers = (day, 0);
            }
            if acct.schedule_triggers.1 >= policy::SCHEDULE_CANCEL_MAX_PER_DAY {
                continue;
            }
            acct.schedule_triggers.1 += 1;
            let oids: Vec<Oid> = acct.open_orders.iter().copied().collect();
            for oid in oids {
                self.finish(oid, OrderStatus::ScheduledCancel, fx);
            }
        }
        self.run_twaps(fx);
    }

    /// A HIP-4 outcome settled: open orders on both sides are canceled, every share of side 0
    /// becomes `fraction` USDC and every share of side 1 `1 - fraction`, and both sides stop
    /// trading.
    fn settle_outcome(&mut self, outcome: u64, fraction: Decimal, fx: &mut Vec<Effect>) {
        let fraction = fraction.clamp(Decimal::ZERO, Decimal::ONE);
        for side in 0..2u64 {
            let enc = outcome * 10 + side;
            let coin = format!("#{enc}");
            // Named directly: the meta that announces the settlement no longer lists the outcome.
            let token = format!("+{enc}");
            if let Some(meta) = self.assets.get_mut(&coin) {
                meta.is_delisted = true;
            }
            let pays = if side == 0 {
                fraction
            } else {
                Decimal::ONE - fraction
            };
            let open: Vec<Oid> = self
                .orders
                .values()
                .filter(|o| o.coin == coin && o.status.is_open())
                .map(|o| o.oid)
                .collect();
            for oid in open {
                self.finish(oid, OrderStatus::DelistedCanceled, fx);
            }
            let holders: Vec<Address> = self
                .accounts
                .iter()
                .filter(|(_, a)| a.spot.contains_key(&token))
                .map(|(addr, _)| addr.clone())
                .collect();
            for addr in holders {
                let Some(b) = self
                    .accounts
                    .get_mut(&addr)
                    .and_then(|a| a.spot.get_mut(&token))
                else {
                    continue;
                };
                let (shares, cost) = (b.total, b.entry_ntl);
                b.total = Decimal::ZERO;
                b.entry_ntl = Decimal::ZERO;
                if shares > Decimal::ZERO {
                    // Paid as a taker "Settlement" fill at the payout per share (mainnet
                    // userFills); outcomes are loaded only when quoted in USDC (token 0).
                    let close = crate::outcome::Close {
                        coin: &coin,
                        px: pays,
                        sz: shares,
                        cost,
                        start_position: shares,
                        dir: "Settlement",
                    };
                    let fee = self.outcome_close_fill(&addr, &close, fx);
                    if let Some(a) = self.accounts.get_mut(&addr) {
                        a.spot.entry(USDC.to_string()).or_default().total += shares * pays - fee;
                    }
                }
            }
        }
    }

    /// Sends every TWAP slice that is due by now, oldest first.
    fn run_twaps(&mut self, fx: &mut Vec<Effect>) {
        let now = self.now;
        let due: Vec<(Address, u64)> = self
            .accounts
            .iter()
            .flat_map(|(a, acct)| {
                acct.twaps
                    .values()
                    .filter(move |t| {
                        t.status == TwapStatus::Running && t.slice_time(t.slices_done + 1) <= now
                    })
                    .map(move |t| (a.clone(), t.id))
            })
            .collect();
        for (addr, id) in due {
            while let Some(t) = self
                .accounts
                .get(&addr)
                .and_then(|a| a.twaps.get(&id))
                .filter(|t| {
                    t.status == TwapStatus::Running && t.slice_time(t.slices_done + 1) <= now
                })
                .cloned()
            {
                self.twap_slice(&addr, t, fx);
            }
        }
    }

    /// One TWAP slice: aims at `elapsed / total × size`, at most 3 times the normal slice when
    /// catching up, as an IOC at most 3% through the mark (order-types docs).
    fn twap_slice(&mut self, addr: &Address, t: Twap, fx: &mut Vec<Effect>) {
        let k = t.slices_done + 1;
        let n = t.slices();
        let sz_decimals = self.assets.get(&t.coin).map_or(0, |m| m.sz_decimals);
        let normal = t.sz / Decimal::from(n);
        let target = t.sz * Decimal::from(k) / Decimal::from(n);
        let mut want = (target - t.executed_sz).min(normal * policy::TWAP_CATCH_UP);
        if t.randomize && k < n {
            want *= Decimal::ONE + policy::twap_jitter(t.id, k);
        }
        let want = want
            .min(t.sz - t.executed_sz)
            .max(Decimal::ZERO)
            .round_dp_with_strategy(sz_decimals, RoundingStrategy::ToZero);
        let mut filled = None;
        if !want.is_zero()
            && let Some(mark) = self.reference_px(&t.coin)
        {
            let touch = self
                .markets
                .get(&t.coin)
                .map(|m| (m.best(Side::Bid), m.best(Side::Ask)));
            // From the book's midpoint as the node's 1.03 / 0.97 builder does, else the mark.
            let limit_px = match touch {
                Some((Some(b), Some(a))) => {
                    policy::mid_market_px(t.side, b, a, policy::TWAP_SLIPPAGE, sz_decimals)
                }
                _ => policy::bounded_market_px(t.side, mark, policy::TWAP_SLIPPAGE, sz_decimals),
            };
            let req = OrderRequest {
                coin: t.coin.clone(),
                side: t.side,
                limit_px,
                sz: want,
                reduce_only: t.reduce_only,
                kind: OrderKind::Limit { tif: Tif::Ioc },
                cloid: None,
            };
            self.twap_slice = Some(t.id);
            let status = self.place(addr, req, None, policy::TWAP_FILL_HASH, Link::default(), fx);
            self.twap_slice = None;
            if let PlaceStatus::Filled {
                oid,
                total_sz,
                avg_px,
                ..
            } = status
            {
                filled = Some((oid, total_sz, avg_px));
            }
        }
        let now = self.now;
        let Some(tw) = self
            .accounts
            .get_mut(addr)
            .and_then(|a| a.twaps.get_mut(&t.id))
        else {
            return;
        };
        tw.slices_done = k;
        if let Some((oid, sz, px)) = filled {
            tw.executed_sz += sz;
            tw.executed_ntl += sz * px;
            tw.slice_oids.push(oid);
        }
        if k >= n || tw.executed_sz >= tw.sz {
            tw.status = TwapStatus::Finished;
            tw.ended = Some(now);
            let twap = tw.clone();
            fx.push(Effect::TwapUpdate {
                account: addr.clone(),
                twap,
            });
        }
    }

    /// `twapOrder`: checks the request and starts the TWAP; the first slice goes 30 s later.
    #[allow(clippy::too_many_arguments)]
    fn start_twap(
        &mut self,
        account: &Address,
        coin: Coin,
        side: Side,
        sz: Sz,
        reduce_only: bool,
        minutes: u64,
        randomize: bool,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        let Some(sz_decimals) = self
            .assets
            .get(&coin)
            .filter(|m| !m.is_delisted)
            .map(|m| m.sz_decimals)
        else {
            return CommandOutcome::Error(policy::ERR_UNKNOWN_ASSET.into());
        };
        if !(policy::TWAP_MIN_MINUTES..=policy::TWAP_MAX_MINUTES).contains(&minutes) {
            return CommandOutcome::Twap(Err(policy::err_twap_duration(minutes)));
        }
        if sz <= Decimal::ZERO || !rules::is_valid_size(sz, sz_decimals) {
            return CommandOutcome::Twap(Err(policy::ERR_TWAP_SIZE.into()));
        }
        let Some(mark) = self.reference_px(&coin) else {
            return CommandOutcome::Error(policy::ERR_TRAILING_NO_MARK.into());
        };
        if sz * mark < policy::TWAP_MIN_NTL {
            return CommandOutcome::Twap(Err(policy::ERR_TWAP_MIN_NTL.into()));
        }
        if reduce_only {
            let szi = self
                .accounts
                .get(account)
                .and_then(|a| a.positions.get(&coin))
                .map_or(Decimal::ZERO, |p| p.szi);
            if szi.is_zero() || (szi > Decimal::ZERO) == side.is_buy() {
                return CommandOutcome::Twap(Err(policy::ERR_TWAP_REDUCE_ONLY.into()));
            }
        }
        let id = self.next_oid;
        self.next_oid += 1;
        let twap = Twap {
            id,
            coin,
            side,
            sz,
            reduce_only,
            minutes,
            randomize,
            start: self.now,
            slice_count: Twap::slice_count_for(minutes, sz * mark),
            slices_done: 0,
            executed_sz: Decimal::ZERO,
            executed_ntl: Decimal::ZERO,
            slice_oids: Vec::new(),
            status: TwapStatus::Running,
            ended: None,
        };
        if let Some(acct) = self.accounts.get_mut(account) {
            acct.twaps.insert(id, twap.clone());
            fx.push(Effect::TwapUpdate {
                account: account.clone(),
                twap,
            });
        }
        CommandOutcome::Twap(Ok(Some(id)))
    }

    // ---------------------------------------------------------------------------------------
    // Commands
    // ---------------------------------------------------------------------------------------

    fn run(&mut self, seq: u64, s: Submission, fx: &mut Vec<Effect>) {
        let hash = s.tx_hash.clone().unwrap_or_else(|| format!("0x{seq:064x}"));
        if self.spends_spot_usdc(&s.command) {
            self.unified_fund_spot(&s.account);
        }
        let outcome = self.dispatch(&s.account, s.command, &hash, fx);
        self.unified_sweep(&s.account);
        fx.push(Effect::CommandResult {
            request_id: s.request_id,
            account: s.account,
            time_ms: self.now,
            outcome,
        });
        self.check_challenges(fx);
    }

    fn dispatch(
        &mut self,
        account: &Address,
        command: Command,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        let valid_amount =
            |a: Usd| a >= Decimal::ZERO && a <= policy::MAX_MAGNITUDE * policy::MAX_MAGNITUDE;
        match command {
            Command::CreateAccount { balance } => {
                let balance = balance.unwrap_or(self.config.starting_balance);
                if !valid_amount(balance) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                self.accounts
                    .entry(account.clone())
                    .or_insert_with(|| Account {
                        cash: balance,
                        abstraction: self.config.new_account_mode,
                        ..Account::default()
                    });
                return CommandOutcome::Default;
            }
            Command::Fund { amount } => {
                if !valid_amount(amount) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                // An account this creates opens empty (the amount is its balance) but in the
                // mode every new account starts in.
                let mode = self.config.new_account_mode;
                let acct = self
                    .accounts
                    .entry(account.clone())
                    .or_insert_with(|| Account {
                        abstraction: mode,
                        ..Account::default()
                    });
                if !valid_amount(acct.cash.abs() + amount) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                acct.cash += amount;
                self.challenge_deposit(account, amount);
                return CommandOutcome::Default;
            }
            Command::SetOpenInterestCapped { coins } => {
                self.set_open_interest_capped(coins, fx);
                return CommandOutcome::Default;
            }
            Command::SetPostOnlyWindow { ms } => {
                self.post_only_until = (ms > 0).then(|| self.now.saturating_add(ms));
                return CommandOutcome::Default;
            }
            _ => {}
        }
        if !self.accounts.contains_key(account) {
            if !self.config.auto_create_accounts {
                return CommandOutcome::Error(policy::err_must_deposit(account));
            }
            let cash = self.config.starting_balance;
            self.accounts.insert(
                account.clone(),
                Account {
                    cash,
                    abstraction: self.config.new_account_mode,
                    ..Account::default()
                },
            );
        }
        let weight = match &command {
            Command::Order { orders, .. } => orders.len(),
            Command::Cancel { cancels } => cancels.len(),
            Command::CancelByCloid { cancels } => cancels.len(),
            Command::BatchModify { modifies } => modifies.len(),
            _ => 1,
        };
        if weight > policy::MAX_ACTION_WEIGHT {
            return CommandOutcome::Error(policy::ERR_OVER_WEIGHT.into());
        }
        if let Some(a) = self.accounts.get_mut(account) {
            a.n_requests += weight.max(1) as u64;
            if self.config.address_rate_limit
                && !matches!(
                    command,
                    Command::SetFeeDiscounts { .. }
                        | Command::SetChallengeRules { .. }
                        // Buying requests is how a throttled address gets out (docs: "Instead
                        // of trading to increase the address based rate limits").
                        | Command::ReserveRequestWeight { .. }
                )
            {
                let cancels = matches!(
                    command,
                    Command::Cancel { .. } | Command::CancelByCloid { .. }
                );
                if let Some(e) = address_limit(a, cancels, self.now) {
                    return CommandOutcome::Error(e);
                }
            }
        }
        if let Some(e) = self.challenge_lock(account, &command) {
            return CommandOutcome::Error(e);
        }
        match command {
            Command::Order {
                orders,
                grouping,
                builder,
            } => {
                if orders.is_empty() {
                    return CommandOutcome::Error(policy::ERR_ORDERS_EMPTY.into());
                }
                if let Some(e) = self.price_band_error(account, orders.iter()) {
                    return e;
                }
                self.place_batch(account, orders, grouping, builder, hash, fx)
            }
            Command::TrailingStop {
                order,
                retracement,
                activation_px,
            } => self.place_trailing_stop(account, order, retracement, activation_px, hash, fx),
            Command::TwapOrder {
                coin,
                side,
                sz,
                reduce_only,
                minutes,
                randomize,
            } => self.start_twap(account, coin, side, sz, reduce_only, minutes, randomize, fx),
            Command::TwapCancel { coin, twap_id } => {
                let now = self.now;
                let running = self
                    .accounts
                    .get_mut(account)
                    .and_then(|a| a.twaps.get_mut(&twap_id))
                    .filter(|t| t.coin == coin && t.status == TwapStatus::Running);
                match running {
                    Some(t) => {
                        t.status = TwapStatus::Canceled;
                        t.ended = Some(now);
                        let twap = t.clone();
                        fx.push(Effect::TwapUpdate {
                            account: account.clone(),
                            twap,
                        });
                        CommandOutcome::Twap(Ok(None))
                    }
                    None => CommandOutcome::Twap(Err(policy::ERR_TWAP_CANCEL.into())),
                }
            }
            Command::Cancel { cancels } => {
                if cancels.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                CommandOutcome::Cancel(
                    cancels
                        .into_iter()
                        .map(|(coin, oid)| self.cancel(account, &coin, Some(oid), fx))
                        .collect(),
                )
            }
            Command::CancelByCloid { cancels } => {
                if cancels.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                let out = cancels
                    .into_iter()
                    .map(|(coin, cloid)| {
                        let oid = self
                            .accounts
                            .get(account)
                            .and_then(|a| a.cloids.get(&cloid).copied());
                        self.cancel(account, &coin, oid, fx)
                    })
                    .collect();
                CommandOutcome::Cancel(out)
            }
            Command::Modify(m) => {
                if let Some(e) = self.price_band_error(account, std::iter::once(&m.order)) {
                    return e;
                }
                CommandOutcome::Modify(vec![self.modify(account, m, hash, fx)])
            }
            Command::BatchModify { modifies } => {
                if modifies.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                if let Some(e) = self.price_band_error(account, modifies.iter().map(|m| &m.order)) {
                    return e;
                }
                CommandOutcome::Modify(
                    modifies
                        .into_iter()
                        .map(|m| self.modify(account, m, hash, fx))
                        .collect(),
                )
            }
            Command::UpdateLeverage {
                coin,
                is_cross,
                leverage,
            } => match self.update_leverage(account, &coin, is_cross, leverage) {
                Ok(()) => CommandOutcome::Default,
                Err(e) => CommandOutcome::Error(e),
            },
            Command::UpdateIsolatedMargin { coin, amount } => {
                match self.update_isolated_margin(account, &coin, amount) {
                    Ok(()) => CommandOutcome::Default,
                    Err(e) => CommandOutcome::Error(e.into()),
                }
            }
            Command::TopUpIsolatedOnlyMargin { coin, leverage } => {
                match self.top_up_isolated_margin(account, &coin, leverage) {
                    Ok(()) => CommandOutcome::Default,
                    Err(e) => CommandOutcome::Error(e.into()),
                }
            }
            Command::ReserveRequestWeight {
                weight,
                destination,
            } => self.reserve_request_weight(account, weight, destination),
            Command::ScheduleCancel { time } => {
                let min = self.config.schedule_cancel_min_volume;
                if let Some(a) = self.accounts.get(account)
                    && a.cum_vlm < min
                {
                    return CommandOutcome::Error(policy::err_schedule_cancel_volume(
                        min, a.cum_vlm,
                    ));
                }
                let day = self.now / MS_PER_DAY;
                if time.is_some()
                    && self.accounts.get(account).is_some_and(|a| {
                        a.schedule_triggers.0 == day
                            && a.schedule_triggers.1 >= policy::SCHEDULE_CANCEL_MAX_PER_DAY
                    })
                {
                    return CommandOutcome::Error(policy::err_schedule_cancel_daily_limit());
                }
                if time.is_some_and(|t| {
                    t < self
                        .now
                        .saturating_add(policy::SCHEDULE_CANCEL_MIN_DELAY_MS)
                }) {
                    return CommandOutcome::Error(policy::ERR_SCHEDULE_TOO_SOON.into());
                }
                if let Some(a) = self.accounts.get_mut(account) {
                    a.schedule_cancel = time;
                }
                CommandOutcome::Default
            }
            Command::RegisterAgent { agent } => {
                self.agents.insert(agent, account.clone());
                CommandOutcome::Default
            }
            Command::SetAbstraction { mode } => match self.accounts.get_mut(account) {
                Some(a) => {
                    a.abstraction = mode;
                    CommandOutcome::Default
                }
                None => CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into()),
            },
            Command::Transfer {
                from,
                to,
                token,
                amount,
            } => {
                let before = self.challenge_equity(account);
                match self.transfer(account, &from, &to, &token, amount) {
                    Ok(()) => {
                        if let (Some(b), Some(a)) = (before, self.challenge_equity(account)) {
                            self.challenge_deposit(account, a - b);
                        }
                        CommandOutcome::Default
                    }
                    Err(e) => CommandOutcome::Error(e.into()),
                }
            }
            Command::SetChallengeRules { rules } => self.set_challenge(account, rules),
            Command::UserOutcome { op } => self.outcome_op(account, &op, fx),
            Command::CreateSubAccount { sub, name } => self.create_sub_account(account, sub, name),
            Command::RenameSubAccount { sub, name } => self.rename_sub_account(account, &sub, name),
            Command::SubAccountTransfer {
                sub,
                is_deposit,
                pool,
                token,
                amount,
            } => self.sub_account_transfer(account, &sub, is_deposit, &pool, &token, amount),
            Command::CreateVault {
                vault,
                name,
                description,
                initial,
            } => self.create_vault(account, vault, name, description, initial),
            Command::VaultTransfer {
                vault,
                is_deposit,
                amount,
            } => self.vault_transfer(account, &vault, is_deposit, amount, fx),
            Command::VaultModify {
                vault,
                allow_deposits,
                always_close_on_withdraw,
            } => self.vault_modify(account, &vault, allow_deposits, always_close_on_withdraw),
            Command::VaultDistribute { vault, amount } => {
                self.vault_distribute(account, &vault, amount)
            }
            Command::SetFeeDiscounts {
                hype_staked,
                referred,
            } => {
                if hype_staked.is_some_and(|h| !valid_amount(h)) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                if let Some(a) = self.accounts.get_mut(account) {
                    if let Some(h) = hype_staked {
                        a.hype_staked = h;
                    }
                    if let Some(r) = referred {
                        a.referred = r;
                    }
                }
                CommandOutcome::Default
            }
            Command::CreateAccount { .. }
            | Command::Fund { .. }
            | Command::SetOpenInterestCapped { .. }
            | Command::SetPostOnlyWindow { .. } => CommandOutcome::Default,
        }
    }

    /// An order batch with its grouping (trading-rules 2.5).
    fn place_batch(
        &mut self,
        account: &Address,
        orders: Vec<OrderRequest>,
        grouping: Grouping,
        builder: Option<BuilderFee>,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        // A TP/SL grouping's legs: one or two reduce-only triggers in one asset, closing the main
        // order's side when there is one.
        let tpsl_legs = |legs: &[OrderRequest], main: Option<&OrderRequest>| {
            if legs.is_empty() || legs.len() > 2 {
                return Some(policy::ERR_TPSL_COUNT);
            }
            let coin = main.map_or(&legs[0].coin, |m| &m.coin);
            for o in legs {
                if !matches!(o.kind, OrderKind::Trigger { .. }) {
                    return Some(policy::ERR_TPSL_LEG_TYPE);
                }
                if &o.coin != coin {
                    return Some(policy::ERR_TPSL_LEG_ASSET);
                }
                if main.is_some_and(|m| m.side == o.side) {
                    return Some(policy::ERR_TPSL_LEG_SIDE);
                }
                if !o.reduce_only {
                    return Some(policy::ERR_TPSL_GROUPING);
                }
            }
            None
        };
        match grouping {
            Grouping::Na => CommandOutcome::Order(
                orders
                    .into_iter()
                    .map(|o| self.place(account, o, builder.clone(), hash, Link::default(), fx))
                    .collect(),
            ),
            Grouping::Priority(p) => {
                let tif = |o: &OrderRequest| match o.kind {
                    OrderKind::Limit { tif } => Some(tif),
                    OrderKind::Trigger { .. } => None,
                };
                if p > 100_000_000 {
                    return CommandOutcome::Error(policy::ERR_PRIORITY_RATE.into());
                }
                if orders.iter().any(|o| o.coin.starts_with('#')) {
                    return CommandOutcome::Error(policy::ERR_PRIORITY_ASSET.into());
                }
                let eligible = |o: &OrderRequest| match tif(o) {
                    Some(Tif::Ioc) => true,
                    Some(Tif::Alo) => !o.reduce_only,
                    _ => false,
                };
                if !orders.iter().all(eligible) {
                    return CommandOutcome::Error(policy::ERR_PRIORITY_TIF.into());
                }
                let all_ioc = orders.iter().all(|o| tif(o) == Some(Tif::Ioc));
                let all_alo = orders.iter().all(|o| tif(o) == Some(Tif::Alo));
                if !(all_ioc || all_alo) {
                    return CommandOutcome::Error(policy::ERR_PRIORITY_GROUPING.into());
                }
                let link = Link {
                    priority: p,
                    ..Link::default()
                };
                CommandOutcome::Order(
                    orders
                        .into_iter()
                        .map(|o| self.place(account, o, builder.clone(), hash, link.clone(), fx))
                        .collect(),
                )
            }
            Grouping::PositionTpsl => {
                if let Some(e) = tpsl_legs(&orders, None) {
                    return CommandOutcome::Error(e.into());
                }
                let link = Link {
                    position_tpsl: true,
                    ..Link::default()
                };
                CommandOutcome::Order(
                    orders
                        .into_iter()
                        .map(|o| self.place(account, o, builder.clone(), hash, link.clone(), fx))
                        .collect(),
                )
            }
            Grouping::NormalTpsl => {
                if matches!(orders[0].kind, OrderKind::Trigger { .. }) {
                    return CommandOutcome::Error(policy::ERR_TPSL_MAIN_TRIGGER.into());
                }
                if let Some(e) = tpsl_legs(&orders[1..], Some(&orders[0])) {
                    return CommandOutcome::Error(e.into());
                }
                let mut legs = orders.into_iter();
                let mut out = Vec::new();
                let Some(first) = legs.next() else {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                };
                let parent = self.place(account, first, builder.clone(), hash, Link::default(), fx);
                let parent_oid = match &parent {
                    PlaceStatus::Resting { oid, .. } | PlaceStatus::Filled { oid, .. } => {
                        Some(*oid)
                    }
                    PlaceStatus::Error { oid, .. } => *oid,
                };
                out.push(parent);
                for child in legs {
                    out.push(self.place_child(
                        account,
                        child,
                        builder.clone(),
                        parent_oid,
                        hash,
                        fx,
                    ));
                }
                CommandOutcome::Order(out)
            }
        }
    }

    /// A `normalTpsl` child: placed at once when the parent already filled, kept waiting while the
    /// parent rests, rejected when the parent ended unfilled (trading-rules 2.5).
    fn place_child(
        &mut self,
        account: &Address,
        req: OrderRequest,
        builder: Option<BuilderFee>,
        parent: Option<Oid>,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        let waiting = parent
            .and_then(|p| self.orders.get(&p))
            .and_then(|p| match p.status {
                OrderStatus::Open => Some(true),
                s if Self::children_activate(p, s) => Some(false),
                _ => None,
            });
        let Some(waiting) = waiting else {
            let tif = Tif::Gtc;
            let order = self.new_order(account, &req, tif, builder, Link::default());
            return self.reject(order, RejectReason::ParentNotPlaced, fx);
        };
        let link = Link {
            parent,
            waiting,
            ..Link::default()
        };
        let status = self.place(account, req, builder, hash, link, fx);
        if let (PlaceStatus::Resting { oid, .. }, Some(p)) = (&status, parent)
            && let Some(p) = self.orders.get_mut(&p)
        {
            p.children.push(*oid);
        }
        status
    }

    /// True when a parent that reached `status` puts its waiting children on: it filled, or it
    /// filled partly and was then canceled for margin or was an IOC (trading-rules 2.5 rule 4).
    fn children_activate(parent: &Order, status: OrderStatus) -> bool {
        let filled_some = parent.sz < parent.orig_sz;
        match status {
            OrderStatus::Filled => true,
            OrderStatus::MarginCanceled => filled_some,
            s => {
                policy::PARTIAL_IOC_PARENT_ACTIVATES
                    && filled_some
                    && parent.tif == Tif::Ioc
                    && s == policy::PARTIAL_IOC_STATUS
            }
        }
    }

    /// Checks that depend only on the order and the asset (trading-rules section 3).
    fn check_static(
        &self,
        req: &OrderRequest,
        builder: Option<&BuilderFee>,
        position_tpsl: bool,
    ) -> Result<(), RejectReason> {
        let zero = Decimal::ZERO;
        let meta = self
            .assets
            .get(&req.coin)
            .filter(|m| !m.is_delisted)
            .ok_or(RejectReason::UnknownAsset)?;
        let trigger_px = match req.kind {
            OrderKind::Trigger { trigger_px, .. } => Some(trigger_px),
            OrderKind::Limit { .. } => None,
        };
        // Size "0" is a position TP/SL for the whole position (trading-rules 2.5), and on a
        // reduce-only IOC it closes the whole position too: a production report has a dust size
        // rounded to "0" accepted and the position closed in full (ccxt#30036).
        let whole_position = req.sz.is_zero()
            && ((position_tpsl && trigger_px.is_some())
                || (req.reduce_only
                    && policy::ZERO_SIZE_REDUCE_ONLY_IOC_CLOSES_ALL
                    && matches!(req.kind, OrderKind::Limit { tif: Tif::Ioc })));
        if req.sz.is_zero() && !whole_position {
            return Err(RejectReason::ZeroSize);
        }
        if req.sz < zero
            || req.sz > policy::MAX_MAGNITUDE
            || !rules::is_valid_size(req.sz, meta.sz_decimals)
        {
            return Err(RejectReason::InvalidSize);
        }
        for px in std::iter::once(req.limit_px).chain(trigger_px) {
            if px <= zero || px > policy::MAX_MAGNITUDE {
                return Err(RejectReason::InvalidPrice);
            }
            // A HIP-4 outcome share pays at most 1 USDC: prices lie strictly inside (0, 1).
            // Mainnet books rest orders from 0.0002 to 0.9998 (2026-12-16).
            if meta.coin.starts_with('#') && px >= Decimal::ONE {
                return Err(RejectReason::InvalidPrice);
            }
            let max_decimals = if meta.is_spot() {
                rules::MAX_DECIMALS_SPOT
            } else {
                rules::MAX_DECIMALS_PERP
            };
            if !rules::is_valid_price_in(px, meta.sz_decimals, max_decimals) {
                return Err(RejectReason::Tick);
            }
        }
        let mark = self.reference_px(&req.coin);
        if let Some(pair) = &meta.spot {
            // Spot: at least 10 of the quote token at the limit price (section 3).
            if req.sz * req.limit_px < policy::MIN_SPOT_ORDER_NTL && self.twap_slice.is_none() {
                return Err(RejectReason::MinTradeSpotNtl(pair.quote.name.clone()));
            }
            if builder.is_some_and(|b| b.fee > policy::MAX_BUILDER_FEE_SPOT) {
                return Err(RejectReason::BuilderFeeTooHigh);
            }
            return Ok(());
        }
        // Limit orders are checked against the position in `check_dynamic`, since closing the
        // whole position is exempt.
        let is_trigger = matches!(req.kind, OrderKind::Trigger { .. });
        if is_trigger
            && self.twap_slice.is_none()
            && !policy::min_notional_exempt_trigger(req.reduce_only)
            && req.sz * policy::min_notional_px(req.limit_px, mark) < policy::MIN_ORDER_NTL
        {
            return Err(RejectReason::MinTradeNtl);
        }
        // Maximum order value (trading-rules 4.2).
        let market_cap = match req.kind {
            OrderKind::Limit { tif } => policy::is_market_for_cap(tif == Tif::Ioc, false),
            OrderKind::Trigger { is_market, .. } => policy::is_market_for_cap(false, is_market),
        };
        let cap = policy::max_order_value(meta.max_leverage, market_cap);
        if req.sz * policy::order_value_px(req.limit_px) > cap {
            return Err(RejectReason::MaxOrderValue { cap });
        }
        if builder.is_some_and(|b| b.fee > policy::MAX_BUILDER_FEE_PERP) {
            return Err(RejectReason::BuilderFeeTooHigh);
        }
        Ok(())
    }

    /// Checks that depend on the account and the book. May shrink `req.sz` (reduce-only clip).
    /// A waiting `normalTpsl` child skips the position checks: they run when it is activated.
    fn check_dynamic(
        &self,
        account: &Address,
        req: &mut OrderRequest,
        tif: Tif,
        waiting: bool,
    ) -> Result<(), RejectReason> {
        let zero = Decimal::ZERO;
        let Some(acct) = self.accounts.get(account) else {
            return Err(RejectReason::PerpMargin);
        };
        if let Some(c) = &req.cloid
            && acct
                .cloids
                .get(c)
                .and_then(|o| self.orders.get(o))
                .is_some_and(|o| o.status.is_open())
        {
            return Err(RejectReason::DuplicateCloid);
        }
        if tif != Tif::Ioc {
            let open = acct.open_orders.len() as u64;
            let credit = (acct.cum_vlm / policy::OPEN_ORDER_VLM_PER_SLOT).floor();
            let extra = u64::try_from(credit).unwrap_or(policy::OPEN_ORDER_HARD_CAP);
            let cap = policy::OPEN_ORDER_BASE_CAP
                .saturating_add(extra)
                .min(policy::OPEN_ORDER_HARD_CAP);
            // "When an order is placed with at least 1000 other open orders by the same user, it
            // will be rejected if it is reduce-only or a trigger order" (rate-limits docs).
            let is_trigger = matches!(req.kind, OrderKind::Trigger { .. });
            if open >= cap
                || (open >= policy::OPEN_ORDER_BASE_CAP && (req.reduce_only || is_trigger))
            {
                return Err(RejectReason::TooManyOpenOrders);
            }
        }
        if let Some(pair) = self.assets.get(&req.coin).and_then(|m| m.spot.as_ref()) {
            return self.check_spot(acct, req, tif, waiting, pair);
        }
        let szi = acct.positions.get(&req.coin).map_or(zero, |p| p.szi);
        // A reduce-only IOC of size "0" takes the whole position (see `check_static`).
        if req.sz.is_zero() && req.reduce_only && !waiting && tif == Tif::Ioc {
            if szi.is_zero() || (szi > zero) == req.side.is_buy() {
                return Err(RejectReason::ReduceOnly);
            }
            req.sz = szi.abs();
        }
        // The $10 minimum, unless the order closes the whole position (testnet probes P7, P9:
        // reduce-only alone does not exempt a partial close; a reduce-only order larger than the
        // position does).
        let closes_all = !szi.is_zero() && (szi > zero) != req.side.is_buy() && req.sz >= szi.abs();
        if !matches!(req.kind, OrderKind::Trigger { .. })
            && self.twap_slice.is_none()
            && !closes_all
            && !(req.reduce_only && (szi.is_zero() || (szi > zero) == req.side.is_buy()))
            && req.sz * policy::min_notional_px(req.limit_px, self.reference_px(&req.coin))
                < policy::MIN_ORDER_NTL
        {
            return Err(RejectReason::MinTradeNtl);
        }
        if req.reduce_only && !waiting {
            if szi.is_zero() || (szi > zero) == req.side.is_buy() {
                return Err(RejectReason::ReduceOnly);
            }
            if req.sz > szi.abs() {
                match self.config.oversized_reduce_only {
                    OversizedReduceOnly::Reject => return Err(RejectReason::ReduceOnly),
                    OversizedReduceOnly::Clip => req.sz = szi.abs(),
                }
            }
        }
        let market = self.markets.get(&req.coin);
        if tif == Tif::Alo && !matches!(req.kind, OrderKind::Trigger { .. }) {
            let bid = market.and_then(|m| m.best(Side::Bid));
            let ask = market.and_then(|m| m.best(Side::Ask));
            let crosses = match req.side {
                Side::Bid => ask.is_some_and(|a| req.limit_px >= a),
                Side::Ask => bid.is_some_and(|b| req.limit_px <= b),
            };
            if crosses {
                return Err(RejectReason::BadAloPx { bid, ask });
            }
        }
        if let OrderKind::Trigger {
            is_market,
            trigger_px,
            tpsl,
        } = req.kind
            && (!waiting || policy::CHECK_WAITING_CHILD_TRIGGER)
            && let Some(mark) = self.reference_px(&req.coin)
        {
            let t = TriggerState {
                is_market,
                trigger_px,
                tpsl,
                triggered: false,
                trailing: None,
            };
            if t.is_due(req.side, mark) {
                return Err(RejectReason::BadTriggerPx);
            }
        }
        if waiting {
            return Ok(());
        }
        let delta = req.side.sign() * req.sz;
        let increase = rules::position_increase(szi, delta);
        // Open-interest cap (trading-rules 4.3): no growing or flipping a position, and no
        // closing order priced through the oracle.
        if self.oi_capped.contains(&req.coin) {
            if increase > zero {
                let flip = !szi.is_zero() && (szi > zero) != ((szi + delta) > zero);
                return Err(RejectReason::OiCapIncrease { flip });
            }
            let oracle = self.markets.get(&req.coin).and_then(|m| m.oracle_px);
            if !matches!(req.kind, OrderKind::Trigger { .. })
                && policy::too_aggressive_vs_oracle(req.side, req.limit_px, oracle)
            {
                return Err(RejectReason::OiCapAggressive);
            }
        }
        if increase > zero {
            let Some(meta) = self.assets.get(&req.coin) else {
                return Err(RejectReason::UnknownAsset);
            };
            let px =
                policy::placement_margin_px(req.side, req.limit_px, self.reference_px(&req.coin));
            let leverage = self.leverage_of(account, &req.coin);
            if rules::tier_for(meta, (szi + delta).abs() * px).max_leverage < leverage {
                return Err(RejectReason::PerpMaxPosition);
            }
            if increase * px / Decimal::from(leverage)
                > self.totals_in(acct, coin_dex(&req.coin)).cross_free()
            {
                return Err(RejectReason::PerpMargin);
            }
        }
        Ok(())
    }

    /// The account checks of a spot order: no reduce-only, post-only must not cross, and the
    /// balance less what open orders hold must cover it (the quote token for a buy at its limit
    /// price, the base token for a sell).
    fn check_spot(
        &self,
        acct: &Account,
        req: &OrderRequest,
        tif: Tif,
        waiting: bool,
        pair: &sb_core::SpotPairMeta,
    ) -> Result<(), RejectReason> {
        if req.reduce_only && policy::SPOT_REDUCE_ONLY_REJECTED {
            return Err(RejectReason::SpotReduceOnly);
        }
        let market = self.markets.get(&req.coin);
        if tif == Tif::Alo && !matches!(req.kind, OrderKind::Trigger { .. }) {
            let bid = market.and_then(|m| m.best(Side::Bid));
            let ask = market.and_then(|m| m.best(Side::Ask));
            let crosses = match req.side {
                Side::Bid => ask.is_some_and(|a| req.limit_px >= a),
                Side::Ask => bid.is_some_and(|b| req.limit_px <= b),
            };
            if crosses {
                return Err(RejectReason::BadAloPx { bid, ask });
            }
        }
        if waiting || (matches!(req.kind, OrderKind::Trigger { .. }) && !policy::SPOT_TRIGGER_HOLDS)
        {
            return Ok(());
        }
        let (token, need) = match req.side {
            Side::Bid => (&pair.quote.name, req.sz * req.limit_px),
            Side::Ask => (&pair.base.name, req.sz),
        };
        if acct.spot_total(token) - self.spot_hold(acct, token, None) < need {
            return Err(RejectReason::InsufficientSpotBalance);
        }
        Ok(())
    }

    /// A new order record with a fresh oid, status open.
    fn new_order(
        &mut self,
        account: &Address,
        req: &OrderRequest,
        tif: Tif,
        builder: Option<BuilderFee>,
        link: Link,
    ) -> Order {
        let oid = self.next_oid;
        self.next_oid += 1;
        let trigger = match req.kind {
            OrderKind::Trigger {
                is_market,
                trigger_px,
                tpsl,
            } => Some(TriggerState {
                is_market,
                trigger_px,
                tpsl,
                triggered: false,
                trailing: None,
            }),
            OrderKind::Limit { .. } => None,
        };
        Order {
            oid,
            account: account.clone(),
            coin: req.coin.clone(),
            side: req.side,
            limit_px: req.limit_px,
            sz: req.sz,
            orig_sz: req.sz,
            reduce_only: req.reduce_only,
            tif,
            cloid: req.cloid.clone(),
            builder,
            timestamp: self.now,
            status: OrderStatus::Open,
            status_timestamp: self.now,
            queue: None,
            trigger,
            is_position_tpsl: link.position_tpsl,
            parent: link.parent,
            children: link.children,
            waiting: link.waiting,
            liquidation: None,
        }
    }

    /// Record a rejected order (it gets an oid and a row in historical orders) and build the
    /// per-order error.
    fn reject(
        &mut self,
        mut order: Order,
        reason: RejectReason,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        order.status = reason.status();
        order.children.clear();
        let oid = order.oid;
        if let Some(acct) = self.accounts.get_mut(&order.account) {
            // A cloid keeps naming its live order: a rejected reuse must not take it over.
            if let Some(c) = &order.cloid
                && !acct
                    .cloids
                    .get(c)
                    .and_then(|o| self.orders.get(o))
                    .is_some_and(|o| o.status.is_open())
            {
                acct.cloids.insert(c.clone(), oid);
            }
            acct.history.push(order.clone());
        }
        let message = self.reject_text(&reason, &order.coin);
        self.orders.insert(oid, order.clone());
        fx.push(Effect::OrderUpdate { order });
        PlaceStatus::Error {
            message,
            oid: Some(oid),
        }
    }

    /// The per-order error for `reason`, with the ` asset=<id>` suffix where the live server
    /// adds one ([`RejectReason::has_asset_suffix`]).
    fn reject_text(&self, reason: &RejectReason, coin: &str) -> String {
        let text = reason.message();
        match self.assets.get(coin) {
            Some(meta) if reason.has_asset_suffix() => format!("{text} asset={}", meta.asset_id),
            _ => text,
        }
    }

    /// An order of the engine's own for `account`, without builder fee or grouping.
    pub(crate) fn place_internal(
        &mut self,
        account: &Address,
        req: OrderRequest,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        self.place(account, req, None, hash, Link::default(), fx)
    }

    fn place(
        &mut self,
        account: &Address,
        mut req: OrderRequest,
        builder: Option<BuilderFee>,
        hash: &str,
        link: Link,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        let tif = match req.kind {
            OrderKind::Limit { tif } => tif,
            OrderKind::Trigger { .. } => Tif::Gtc,
        };
        let priority = link.priority;
        let requested = req.sz;
        // A TWAP slice is the venue's own order; anything a user sends must be ALO.
        let post_only = self.twap_slice.is_none()
            && self.post_only_until.is_some_and(|u| self.now < u)
            && !matches!(req.kind, OrderKind::Limit { tif: Tif::Alo });
        let checked = if post_only {
            Err(RejectReason::PostOnlyWindow)
        } else {
            Ok(())
        };
        let checked = checked
            .and_then(|()| self.check_static(&req, builder.as_ref(), link.position_tpsl))
            .and_then(|()| self.check_vault_market(account, &req.coin))
            .and_then(|()| self.check_dynamic(account, &mut req, tif, link.waiting));
        let mut order = self.new_order(account, &req, tif, builder, link);
        // A reduce-only order shrunk to the position keeps the requested size as `origSz`
        // (testnet probe P1: `"sz": "0.02"`, `"origSz": "0.05"`).
        if !requested.is_zero() {
            order.orig_sz = requested;
        } else if checked.is_ok() && !req.sz.is_zero() && order.trigger.is_none() {
            fx.push(Effect::Warning {
                account: Some(account.clone()),
                warning: Warning::ZeroSizeClosedPosition {
                    oid: order.oid,
                    coin: order.coin.clone(),
                    sz: req.sz,
                },
            });
        }
        if let Err(reason) = checked {
            return self.reject(order, reason, fx);
        }
        let oid = order.oid;
        for c in &order.children {
            if let Some(child) = self.orders.get_mut(c) {
                child.parent = Some(oid);
            }
        }
        if order.trigger.is_none() && !order.waiting {
            let status = self.match_order(order, true, hash, fx);
            if priority > 0 && tif == Tif::Alo {
                self.priority_jump(oid);
            }
            return status;
        }
        // Untriggered trigger orders and waiting children are recorded but not on the book.
        let (coin, waiting, is_trigger) =
            (order.coin.clone(), order.waiting, order.trigger.is_some());
        self.orders.insert(oid, order.clone());
        if let Some(acct) = self.accounts.get_mut(account) {
            if !waiting {
                acct.open_orders.insert(oid);
            }
            if let Some(c) = &req.cloid {
                acct.cloids.insert(c.clone(), oid);
            }
            acct.history.push(order.clone());
        }
        if is_trigger && !waiting {
            self.triggers.entry(coin).or_default().insert(oid);
        }
        fx.push(Effect::OrderUpdate { order });
        PlaceStatus::Resting {
            oid,
            cloid: req.cloid,
        }
    }

    /// Walk the mirrored book for an order, cancel the account's own orders it would cross, then
    /// fill it and rest or finish the remainder. A `fresh` order is recorded here once accepted;
    /// otherwise it is already open (a triggered or a liquidation order).
    pub(crate) fn match_order(
        &mut self,
        mut order: Order,
        fresh: bool,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        let zero = Decimal::ZERO;
        let now = self.now;
        let (oid, account, coin) = (order.oid, order.account.clone(), order.coin.clone());
        let (side, tif, limit_px, sz) = (order.side, order.tif, order.limit_px, order.sz);
        let cloid = order.cloid.clone();

        // Plan the walk through the mirrored book: level by level, capped by the limit price.
        let opp = side.opposite();
        let mut plan: Vec<(Px, Sz)> = Vec::new();
        let mut modelled = false;
        let mut left = sz;
        if tif != Tif::Alo
            && let Some(m) = self.markets.get(&coin)
        {
            modelled = self.config.impact_share > zero
                && sz > m.visible_sz(opp) * self.config.depth_warning_share;
            let decimals = self.assets.get(&coin).map_or(0, |a| a.sz_decimals);
            for level in m.side(opp) {
                if left.is_zero() || better(opp, limit_px, level.px) {
                    break;
                }
                let mut available = m.available(opp, level);
                if modelled {
                    // Stress only this walk. Never invent prices or fractional lots.
                    available = (available
                        * (Decimal::ONE - self.config.impact_share.min(Decimal::ONE)))
                    .trunc_with_scale(decimals);
                }
                let take = available.min(left);
                if take > zero {
                    plan.push((level.px, take));
                    left -= take;
                }
            }
        }

        // Self-trade prevention (trading-rules 6): the account's own resting orders that the
        // aggressor reaches are canceled, and the aggressor carries on against the book.
        if tif != Tif::Alo {
            let reach = match plan.last() {
                Some((px, _)) if left.is_zero() => *px,
                _ => limit_px,
            };
            let own: Vec<Oid> = self
                .resting
                .get(&coin)
                .into_iter()
                .flatten()
                .filter(|o| {
                    **o != oid
                        && self.orders.get(o).is_some_and(|r| {
                            r.account == account && r.side == opp && !better(opp, reach, r.limit_px)
                        })
                })
                .copied()
                .collect();
            for o in own {
                self.finish(o, OrderStatus::SelfTradeCanceled, fx);
            }
        }
        if tif == Tif::Ioc && plan.is_empty() {
            if fresh {
                return self.reject(order, RejectReason::IocCancel, fx);
            }
            // A server-side market order (triggered TP/SL, liquidation) found nothing.
            let reason = RejectReason::MarketOrderNoLiquidity;
            self.finish(oid, reason.status(), fx);
            return PlaceStatus::Error {
                message: reason.message(),
                oid: Some(oid),
            };
        }

        // Accepted: the order exists and is open before anything fills.
        let market = self.markets.entry(coin.clone()).or_default();
        let visible = market.visible_sz(if plan.is_empty() { side } else { opp });
        let queue = (plan.is_empty() || !left.is_zero()).then(|| match self.l4.get(&coin) {
            Some(book) => QueueState::at_placement_exact(book.level(side, limit_px)),
            None => Self::placement_queue(market, side, limit_px, self.config.visible_levels),
        });
        self.resting.entry(coin.clone()).or_default().insert(oid);
        if fresh {
            order.queue = queue;
            self.orders.insert(oid, order.clone());
            if let Some(acct) = self.accounts.get_mut(&account) {
                acct.open_orders.insert(oid);
                if let Some(c) = &cloid {
                    acct.cloids.insert(c.clone(), oid);
                }
                acct.history.push(order.clone());
            }
            fx.push(Effect::OrderUpdate { order });
        } else if let Some(o) = self.orders.get_mut(&oid) {
            o.queue = queue;
        }
        if visible > zero && sz > visible * self.config.depth_warning_share {
            fx.push(Effect::Warning {
                account: Some(account.clone()),
                warning: Warning::LargeOrder {
                    oid,
                    coin: coin.clone(),
                    sz,
                    visible_sz: visible,
                },
            });
        }

        let (mut total, mut ntl) = (zero, zero);
        let twin = crate::outcome::twin(&coin);
        for (px, take) in plan {
            if let Some(m) = self.markets.get_mut(&coin) {
                m.consume(opp, px, take);
            }
            // One HIP-4 book: Yes asks at p are No bids at 1 - p, so the twin side's mirrored
            // book loses the same depth.
            if let Some(m) = twin.as_ref().and_then(|t| self.markets.get_mut(t)) {
                let side = match opp {
                    Side::Bid => Side::Ask,
                    Side::Ask => Side::Bid,
                };
                m.consume(side, Decimal::ONE - px, take);
            }
            self.fill(oid, px, take, true, modelled, now, hash, None, fx);
            total += take;
            ntl += px * take;
        }
        if tif == Tif::Ioc && !left.is_zero() {
            self.finish(oid, policy::PARTIAL_IOC_STATUS, fx);
        }
        self.sweep_reduce_only(&account, &coin, fx);
        if total > zero {
            PlaceStatus::Filled {
                oid,
                total_sz: total,
                avg_px: ntl / total,
                cloid,
            }
        } else {
            PlaceStatus::Resting { oid, cloid }
        }
    }

    fn cancel(
        &mut self,
        account: &Address,
        coin: &str,
        oid: Option<Oid>,
        fx: &mut Vec<Effect>,
    ) -> CancelStatus {
        let open = oid
            .and_then(|o| self.orders.get(&o))
            .is_some_and(|o| o.account == *account && o.coin == coin && o.status.is_open());
        match oid {
            Some(o) if open => {
                self.finish(o, OrderStatus::Canceled, fx);
                CancelStatus::Success
            }
            _ => CancelStatus::Error(match self.assets.get(coin) {
                // Testnet capture: `... or filled. asset=4` (tickwright, 2026-10-06).
                Some(meta) => format!("{ERR_MISSING_ORDER} asset={}", meta.asset_id),
                None => ERR_MISSING_ORDER.into(),
            }),
        }
    }

    /// Cancel-and-replace. The replacement gets a new oid and joins the back of the queue. If the
    /// replacement fails the payload checks the original is left alone. TP/SL links (parent,
    /// children, position TP/SL) move to the replacement.
    fn modify(
        &mut self,
        account: &Address,
        m: ModifyRequest,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        let ModifyRequest {
            target,
            order: mut new_order,
            always_place,
        } = m;
        let oid = match &target {
            OrderRef::Oid(o) => Some(*o),
            OrderRef::Cloid(c) => self
                .accounts
                .get(account)
                .and_then(|a| a.cloids.get(c).copied()),
        };
        let old = oid
            .and_then(|o| self.orders.get(&o))
            .filter(|o| o.account == *account && o.status.is_open())
            .map(|o| {
                let link = Link {
                    parent: o.parent,
                    children: o.children.clone(),
                    position_tpsl: o.is_position_tpsl,
                    waiting: o.waiting,
                    priority: 0,
                };
                (o.oid, o.builder.clone(), link)
            });
        let Some((oid, builder, link)) = old else {
            // `always_place` (`exchange.md` 11.5): the replacement goes in although the cancel
            // found nothing, as a plain new order.
            if always_place {
                return self.place(account, new_order, None, hash, Link::default(), fx);
            }
            return PlaceStatus::Error {
                message: policy::ERR_MODIFY_MISSING.into(),
                oid: None,
            };
        };
        if !always_place && policy::MODIFY_PASSIVE_WITHOUT_ALWAYS_PLACE {
            match new_order.kind {
                OrderKind::Trigger { .. } | OrderKind::Limit { tif: Tif::Ioc } => {
                    return PlaceStatus::Error {
                        message: RejectReason::ModifyNeedsAlwaysPlace.message(),
                        oid: None,
                    };
                }
                OrderKind::Limit { tif: Tif::Gtc } => {
                    new_order.kind = OrderKind::Limit { tif: Tif::Alo };
                }
                OrderKind::Limit { .. } => {}
            }
        }
        if let Err(reason) = self.check_static(&new_order, builder.as_ref(), link.position_tpsl) {
            return PlaceStatus::Error {
                message: self.reject_text(&reason, &new_order.coin),
                oid: None,
            };
        }
        // Detach the children so that canceling the original does not cancel them.
        if let Some(o) = self.orders.get_mut(&oid) {
            o.children.clear();
        }
        self.finish(oid, OrderStatus::Canceled, fx);
        let (parent, children) = (link.parent, link.children.clone());
        let status = self.place(account, new_order, builder, hash, link, fx);
        match &status {
            PlaceStatus::Resting { oid: new, .. } | PlaceStatus::Filled { oid: new, .. } => {
                if let Some(p) = parent.and_then(|p| self.orders.get_mut(&p)) {
                    for c in p.children.iter_mut().filter(|c| **c == oid) {
                        *c = *new;
                    }
                }
            }
            PlaceStatus::Error { .. } => {
                for c in children {
                    self.finish(c, OrderStatus::Canceled, fx);
                }
            }
        }
        status
    }

    fn update_leverage(
        &mut self,
        account: &Address,
        coin: &str,
        is_cross: bool,
        leverage: u32,
    ) -> Result<(), String> {
        let meta = self.assets.get(coin).ok_or(policy::ERR_UNKNOWN_ASSET)?;
        let (max, only_isolated) = (meta.max_leverage, meta.only_isolated);
        if is_cross && only_isolated {
            return Err(policy::ERR_CROSS_NOT_ALLOWED.into());
        }
        if leverage == 0 || leverage > max {
            return Err(policy::ERR_INVALID_LEVERAGE.into());
        }
        let Some(acct) = self.accounts.get(account) else {
            return Err(policy::ERR_LEVERAGE_MARGIN.into());
        };
        let was_isolated = self.isolated_in(acct, coin);
        let old = acct.positions.get(coin).cloned().unwrap_or_default();
        if was_isolated == is_cross && !old.szi.is_zero() {
            return Err(policy::ERR_MARGIN_MODE_SWITCH.into());
        }
        let old_leverage = self.leverage_in(acct, coin);
        let mark = self.reference_px(coin).unwrap_or_else(|| old.entry_px());
        // A position already in a margin tier whose max leverage is below the request (the
        // node's "Max leverage at current position size is {}x").
        if !old.szi.is_zero() {
            let tier_max = rules::tier_for(meta, old.szi.abs() * mark).max_leverage;
            if leverage > tier_max {
                return Err(policy::err_tier_leverage(tier_max));
            }
        }
        if let Some(a) = self.accounts.get_mut(account) {
            let p = a.positions.entry(coin.to_string()).or_default();
            p.leverage = Some(leverage);
            p.isolated = Some(!is_cross);
        }
        // Lowering leverage raises the margin the position and its orders lock (section 9.2).
        if leverage < old_leverage
            && let Some(acct) = self.accounts.get(account)
        {
            let t = self.totals_in(acct, coin_dex(coin));
            let cross_short = (t.cross_margin_used > Decimal::ZERO || t.reserved > Decimal::ZERO)
                && t.cross_value < t.cross_margin_used + t.reserved;
            let isolated_short = !is_cross
                && !old.szi.is_zero()
                && old.iso_raw_usd + old.szi * mark
                    < old.szi.abs() * mark / Decimal::from(leverage);
            if cross_short || isolated_short {
                if let Some(a) = self.accounts.get_mut(account)
                    && let Some(p) = a.positions.get_mut(coin)
                {
                    p.leverage = old.leverage;
                    p.isolated = old.isolated;
                }
                return Err(if isolated_short {
                    policy::ERR_LEVERAGE_MARGIN_ISOLATED
                } else {
                    policy::ERR_LEVERAGE_MARGIN
                }
                .into());
            }
        }
        Ok(())
    }

    /// `updateIsolatedMargin`: move USDC between the cross balance and an open isolated position
    /// (trading-rules 9.1, 10.1 transfer requirement).
    fn update_isolated_margin(
        &mut self,
        account: &Address,
        coin: &str,
        amount: Usd,
    ) -> Result<(), &'static str> {
        let meta = self.assets.get(coin).ok_or(policy::ERR_UNKNOWN_ASSET)?;
        let strict = policy::strict_isolated(meta.only_isolated, meta.no_cross);
        if amount.abs() > policy::MAX_MAGNITUDE {
            return Err(policy::ERR_INVALID_AMOUNT);
        }
        if amount.is_zero() {
            return Err(policy::ERR_ISOLATED_ZERO);
        }
        let acct = self
            .accounts
            .get(account)
            .ok_or(policy::ERR_NO_ISOLATED_POSITION)?;
        let pos = acct
            .positions
            .get(coin)
            .filter(|p| !p.szi.is_zero())
            .ok_or(policy::ERR_NO_ISOLATED_POSITION)?;
        if !self.isolated_in(acct, coin) {
            return Err(policy::ERR_NOT_ISOLATED);
        }
        if amount > Decimal::ZERO {
            if amount > self.totals_in(acct, coin_dex(coin)).cross_transferable() {
                return Err(policy::ERR_ISOLATED_MARGIN);
            }
        } else {
            if strict {
                return Err(policy::ERR_STRICT_ISOLATED);
            }
            let mark = self.reference_px(coin).unwrap_or_else(|| pos.entry_px());
            let ntl = pos.szi.abs() * mark;
            let leverage = Decimal::from(self.leverage_in(acct, coin));
            let need = (ntl / leverage).max(ntl / Decimal::TEN);
            if pos.iso_raw_usd + pos.szi * mark + amount < need {
                return Err(policy::ERR_ISOLATED_MARGIN_REMOVE);
            }
        }
        if let Some(a) = self.accounts.get_mut(account)
            && let Some(p) = a.positions.get_mut(coin)
        {
            p.iso_raw_usd += amount;
            *a.cash_mut(coin_dex(coin)) -= amount;
        }
        Ok(())
    }

    /// Move `amount` of `token` between two of the account's balances. What may leave a perp dex
    /// is its transfer requirement (trading-rules 10.1, as for `withdrawable`); what may leave
    /// spot is the balance less what open orders hold.
    fn transfer(
        &mut self,
        account: &Address,
        from: &Pool,
        to: &Pool,
        token: &TokenRef,
        amount: Decimal,
    ) -> Result<(), &'static str> {
        if amount <= Decimal::ZERO || amount > policy::MAX_MAGNITUDE || from == to {
            return Err(policy::ERR_INVALID_AMOUNT);
        }
        let acct = self
            .accounts
            .get(account)
            .ok_or(policy::ERR_INSUFFICIENT_TRANSFER)?;
        let available = match from {
            Pool::Perp(dex) => self.totals_in(acct, dex).cross_transferable(),
            Pool::Spot => acct.spot_total(&token.name) - self.spot_hold(acct, &token.name, None),
        };
        if amount > available {
            return Err(policy::ERR_INSUFFICIENT_TRANSFER);
        }
        let Some(acct) = self.accounts.get_mut(account) else {
            return Err(policy::ERR_INSUFFICIENT_TRANSFER);
        };
        for (pool, delta) in [(from, -amount), (to, amount)] {
            match pool {
                Pool::Perp(dex) => *acct.cash_mut(dex) += delta,
                Pool::Spot => {
                    let b = acct.spot.entry(token.name.clone()).or_default();
                    b.token = token.index;
                    b.total += delta;
                }
            }
        }
        Ok(())
    }

    /// `topUpIsolatedOnlyMargin`: add what brings the isolated position's margin (its equity at
    /// the mark) up to `notional / leverage`; nothing when it is already there
    /// ([`policy::top_up_amount`]).
    fn top_up_isolated_margin(
        &mut self,
        account: &Address,
        coin: &str,
        leverage: Decimal,
    ) -> Result<(), &'static str> {
        let meta = self.assets.get(coin).ok_or(policy::ERR_UNKNOWN_ASSET)?;
        if !policy::strict_isolated(meta.only_isolated, meta.no_cross) {
            return Err(policy::ERR_NOT_STRICT_ISOLATED);
        }
        // Fractional leverage below 1 is a margin above the notional: the nktkas SDK's testnet
        // test sends "0.5" and gets `ok`.
        if leverage <= Decimal::ZERO || leverage > Decimal::from(meta.max_leverage) {
            return Err(policy::ERR_INVALID_LEVERAGE);
        }
        let acct = self
            .accounts
            .get(account)
            .ok_or(policy::ERR_NO_ISOLATED_POSITION)?;
        let pos = acct
            .positions
            .get(coin)
            .filter(|p| !p.szi.is_zero() && self.isolated_in(acct, coin))
            .ok_or(policy::ERR_NO_ISOLATED_POSITION)?;
        let mark = self.reference_px(coin).unwrap_or_else(|| pos.entry_px());
        let equity = pos.iso_raw_usd + pos.szi * mark;
        let amount = policy::top_up_amount(pos.szi.abs() * mark, equity, leverage);
        if amount.is_zero() {
            return Ok(());
        }
        self.update_isolated_margin(account, coin, amount)
    }

    // ---------------------------------------------------------------------------------------
    // Trigger orders and TP/SL groupings
    // ---------------------------------------------------------------------------------------

    /// After a book or top-of-book update: a coin that never received a mirrored mark (a
    /// recording without `activeAssetCtx`) uses its fallback reference price as the mark.
    fn on_fallback_mark(&mut self, coin: &str, fx: &mut Vec<Effect>) {
        if self.markets.get(coin).is_some_and(|m| m.mark_px.is_none()) {
            self.on_mark(coin, fx);
        }
    }

    /// A new mark price for `coin`: fire due trigger orders and run liquidation checks
    /// (trading-rules 2.3, 11.1).
    pub(crate) fn on_mark(&mut self, coin: &str, fx: &mut Vec<Effect>) {
        let Some(mark) = self.reference_px(coin) else {
            return;
        };
        if policy::TRIGGERS_BEFORE_LIQUIDATION {
            self.run_triggers(coin, mark, fx);
            self.check_liquidations(coin, fx);
        } else {
            self.check_liquidations(coin, fx);
            self.run_triggers(coin, mark, fx);
        }
    }

    /// `trailingStop`: a stop-market order whose trigger the engine places one retracement
    /// from the mark (or from the activation price once reached) and then moves with the mark.
    fn place_trailing_stop(
        &mut self,
        account: &Address,
        mut req: OrderRequest,
        retracement: Retracement,
        activation_px: Option<Px>,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        let Some((spot, sz_decimals)) = self
            .assets
            .get(&req.coin)
            .filter(|m| !m.is_delisted)
            .map(|m| (m.is_spot(), m.sz_decimals))
        else {
            // The usual per-order rejection for an unknown asset.
            let status = self.place(account, req, None, hash, Link::default(), fx);
            return CommandOutcome::Order(vec![status]);
        };
        if spot {
            return CommandOutcome::Error(policy::ERR_TRAILING_PERP_ONLY.into());
        }
        let valid = match retracement {
            Retracement::Pct(p) => p > Decimal::ZERO && p < Decimal::ONE,
            Retracement::Px(d) => d > Decimal::ZERO && d <= policy::MAX_MAGNITUDE,
        };
        if !valid || activation_px.is_some_and(|a| a <= Decimal::ZERO) {
            return CommandOutcome::Error(policy::ERR_TRAILING_RETRACEMENT.into());
        }
        let Some(mark) = self.reference_px(&req.coin) else {
            return CommandOutcome::Error(policy::ERR_TRAILING_NO_MARK.into());
        };
        let trailing = Trailing {
            retracement,
            activation_px,
            active: false,
            extreme: mark,
        };
        // Until activation the order cannot fire; its trigger shows one retracement from the
        // current mark, so it passes the usual placement checks.
        let Some(trigger_px) = trailing.level(req.side, mark, sz_decimals) else {
            return CommandOutcome::Error(policy::ERR_TRAILING_RETRACEMENT.into());
        };
        req.limit_px = policy::trigger_market_px(req.side, trigger_px, sz_decimals);
        req.kind = OrderKind::Trigger {
            is_market: true,
            trigger_px,
            tpsl: Tpsl::Sl,
        };
        let status = self.place(account, req.clone(), None, hash, Link::default(), fx);
        if let PlaceStatus::Resting { oid, .. } = &status
            && let Some(t) = self.orders.get_mut(oid).and_then(|o| o.trigger.as_mut())
        {
            t.trailing = Some(trailing);
            t.trail(req.side, mark, sz_decimals);
        }
        CommandOutcome::Order(vec![status])
    }

    fn run_triggers(&mut self, coin: &str, mark: Px, fx: &mut Vec<Effect>) {
        let sz_decimals = self.assets.get(coin).map_or(0, |m| m.sz_decimals);
        let trailing: Vec<Oid> = self
            .triggers
            .get(coin)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        for oid in trailing {
            if let Some(o) = self.orders.get_mut(&oid) {
                let side = o.side;
                if let Some(t) = o.trigger.as_mut().filter(|t| !t.triggered) {
                    t.trail(side, mark, sz_decimals);
                }
            }
        }
        let due: Vec<Oid> = self
            .triggers
            .get(coin)
            .into_iter()
            .flatten()
            .filter(|o| {
                self.orders.get(o).is_some_and(|o| {
                    o.status.is_open()
                        && o.trigger
                            .as_ref()
                            .is_some_and(|t| !t.triggered && t.is_due(o.side, mark))
                })
            })
            .copied()
            .collect();
        for oid in due {
            self.fire_trigger(oid, mark, fx);
        }
    }

    /// The mark crossed an order's trigger price: record `triggered`, then execute it as a
    /// market-style IOC bounded 10% around the mark, or as a limit order at its limit price.
    fn fire_trigger(&mut self, oid: Oid, mark: Px, fx: &mut Vec<Effect>) {
        let now = self.now;
        let Some(order) = self
            .orders
            .get(&oid)
            .filter(|o| o.status.is_open() && o.is_untriggered())
            .cloned()
        else {
            return;
        };
        let (account, coin, side) = (order.account.clone(), order.coin.clone(), order.side);
        let is_market = order.trigger.as_ref().is_some_and(|t| t.is_market);
        if let Some(set) = self.triggers.get_mut(&coin) {
            set.remove(&oid);
        }
        let mut snapshot = order.clone();
        snapshot.status = OrderStatus::Triggered;
        snapshot.status_timestamp = now;
        if let Some(acct) = self.accounts.get_mut(&account) {
            acct.history.push(snapshot.clone());
        }
        fx.push(Effect::OrderUpdate { order: snapshot });

        let szi = self
            .accounts
            .get(&account)
            .and_then(|a| a.positions.get(&coin))
            .map_or(Decimal::ZERO, |p| p.szi);
        let mut sz = order.sz;
        let mut stale = None;
        if order.reduce_only {
            if szi.is_zero() || (szi > Decimal::ZERO) == side.is_buy() {
                stale = Some(policy::REDUCE_ONLY_STALE_STATUS);
            } else if sz.is_zero() || sz > szi.abs() {
                // Size "0" (position TP/SL) and anything larger close the whole position.
                sz = szi.abs();
            }
        }
        if sz.is_zero() && stale.is_none() {
            stale = Some(OrderStatus::Canceled);
        }
        let increase = rules::position_increase(szi, side.sign() * sz);
        if stale.is_none() && self.is_spot(&coin) {
            // A spot trigger holds nothing while it waits: the balance must cover it now.
            let pair = self.assets.get(&coin).and_then(|m| m.spot.clone());
            if let (Some(pair), Some(acct)) = (pair, self.accounts.get(&account)) {
                let px = if is_market { mark } else { order.limit_px };
                let (token, need) = match side {
                    Side::Bid => (pair.quote.name, sz * px),
                    Side::Ask => (pair.base.name, sz),
                };
                if acct.spot_total(&token) - self.spot_hold(acct, &token, Some(oid)) < need {
                    stale = Some(OrderStatus::Canceled);
                }
            }
        } else if stale.is_none()
            && increase > Decimal::ZERO
            && let Some(acct) = self.accounts.get(&account)
        {
            let own = if policy::UNTRIGGERED_RESERVES_MARGIN {
                self.order_reserve(acct, &order)
            } else {
                Decimal::ZERO
            };
            let px = if is_market { mark } else { order.limit_px };
            let need = increase * px / Decimal::from(self.leverage_in(acct, &coin));
            if need > self.totals_in(acct, coin_dex(&coin)).cross_free() + own {
                stale = Some(OrderStatus::MarginCanceled);
            }
        }
        let sz_decimals = self.assets.get(&coin).map_or(0, |m| m.sz_decimals);
        if let Some(o) = self.orders.get_mut(&oid) {
            if let Some(t) = o.trigger.as_mut() {
                t.triggered = true;
            }
            o.status_timestamp = now;
        }
        if let Some(status) = stale {
            self.finish(oid, status, fx);
            return;
        }
        let Some(o) = self.orders.get_mut(&oid) else {
            return;
        };
        o.sz = sz;
        if is_market {
            o.limit_px = policy::trigger_market_px(side, mark, sz_decimals);
            o.tif = Tif::Ioc;
        } else {
            o.tif = Tif::Gtc;
        }
        let order = o.clone();
        let hash = format!("0x{:064x}", self.take_seq());
        self.match_order(order, false, &hash, fx);
    }

    /// A waiting `normalTpsl` child whose parent filled: it becomes an untriggered trigger order
    /// on the open-order list, or is canceled when it would not reduce the position.
    fn activate_child(&mut self, oid: Oid, fx: &mut Vec<Effect>) {
        let Some(o) = self
            .orders
            .get_mut(&oid)
            .filter(|o| o.waiting && o.status.is_open())
        else {
            return;
        };
        o.waiting = false;
        let (account, coin, side) = (o.account.clone(), o.coin.clone(), o.side);
        let trigger = o.trigger.clone();
        let szi = self
            .accounts
            .get(&account)
            .and_then(|a| a.positions.get(&coin))
            .map_or(Decimal::ZERO, |p| p.szi);
        if szi.is_zero() || (szi > Decimal::ZERO) == side.is_buy() {
            self.finish(oid, policy::REDUCE_ONLY_STALE_STATUS, fx);
            return;
        }
        if let Some(acct) = self.accounts.get_mut(&account) {
            acct.open_orders.insert(oid);
        }
        self.triggers.entry(coin.clone()).or_default().insert(oid);
        if let (Some(t), Some(mark)) = (trigger, self.reference_px(&coin))
            && t.is_due(side, mark)
        {
            self.fire_trigger(oid, mark, fx);
        }
    }

    /// Group lifecycle after an order reached a terminal status (trading-rules 2.5): a parent's
    /// waiting children are activated or canceled, a filled child cancels its siblings.
    fn after_finish(&mut self, order: &Order, fx: &mut Vec<Effect>) {
        if order.trigger.is_some()
            && let Some(set) = self.triggers.get_mut(&order.coin)
        {
            set.remove(&order.oid);
        }
        if !order.children.is_empty() {
            let activate = Self::children_activate(order, order.status);
            for c in &order.children {
                if !self
                    .orders
                    .get(c)
                    .is_some_and(|o| o.waiting && o.status.is_open())
                {
                    continue;
                }
                if activate {
                    self.activate_child(*c, fx);
                } else {
                    self.finish(*c, OrderStatus::Canceled, fx);
                }
            }
        }
        if order.status == OrderStatus::Filled
            && let Some(p) = order.parent
        {
            let siblings: Vec<Oid> = self
                .orders
                .get(&p)
                .map(|p| {
                    p.children
                        .iter()
                        .copied()
                        .filter(|c| *c != order.oid)
                        .collect()
                })
                .unwrap_or_default();
            for s in siblings {
                self.finish(s, OrderStatus::SiblingFilledCanceled, fx);
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Orders and fills
    // ---------------------------------------------------------------------------------------

    /// Move an open order to a terminal status, then apply the TP/SL group lifecycle.
    pub(crate) fn finish(&mut self, oid: Oid, status: OrderStatus, fx: &mut Vec<Effect>) {
        let now = self.now;
        let Some(order) = self.orders.get_mut(&oid).filter(|o| o.status.is_open()) else {
            return;
        };
        order.status = status;
        order.status_timestamp = now;
        let order = order.clone();
        if let Some(set) = self.resting.get_mut(&order.coin) {
            set.remove(&oid);
        }
        if let Some(acct) = self.accounts.get_mut(&order.account) {
            acct.open_orders.remove(&oid);
            acct.history.push(order.clone());
        }
        fx.push(Effect::OrderUpdate {
            order: order.clone(),
        });
        self.after_finish(&order, fx);
    }

    /// Execute `sz` of an order at `px`: position, cash, fees, volume, the fill row, and the
    /// `filled` status when nothing remains. An isolated position moves its margin between the
    /// cross balance and its own `rawUsd` (trading-rules 9.1, 12).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fill(
        &mut self,
        oid: Oid,
        px: Px,
        sz: Sz,
        crossed: bool,
        modelled: bool,
        time: TimeMs,
        hash: &str,
        queue: Option<QueueFillInfo>,
        fx: &mut Vec<Effect>,
    ) {
        let zero = Decimal::ZERO;
        let Some(order) = self.orders.get(&oid) else {
            return;
        };
        let (account, coin, side) = (order.account.clone(), order.coin.clone(), order.side);
        let (cloid, builder) = (order.cloid.clone(), order.builder.clone());
        let liquidation = order.liquidation.clone();
        if self.is_spot(&coin) {
            return self.fill_spot(oid, px, sz, crossed, modelled, time, hash, queue, fx);
        }
        let hip3 = self
            .assets
            .get(&coin)
            .map(|m| (m.deployer_fee_scale, m.growth_mode));
        let isolated = self.is_isolated(&account, &coin);
        let leverage = Decimal::from(self.leverage_of(&account, &coin));
        let rates = self
            .accounts
            .get(&account)
            .map(|a| self.fee_rates(a, time / MS_PER_DAY));
        let Some(order) = self.orders.get_mut(&oid) else {
            return;
        };
        order.sz = (order.sz - sz).max(zero);
        let done = order.sz.is_zero();
        let Some(acct) = self.accounts.get_mut(&account) else {
            return;
        };
        let ntl = px * sz;
        let rate = match (&rates, crossed) {
            (Some(r), true) => r.taker,
            (Some(r), false) => r.maker,
            (None, true) => self.config.taker_fee_rate,
            (None, false) => self.config.maker_fee_rate,
        };
        let rate = match hip3 {
            Some((scale, growth)) => policy::market_fee_rate(rate, scale, growth),
            None => rate,
        };
        // Backstop and ADL fills are transfers at the mark, not trades: no fee.
        let backstop = liquidation
            .as_ref()
            .is_some_and(|l| l.method != LiquidationMethod::Market);
        let fee = if backstop {
            zero
        } else {
            rules::fee(ntl, rate)
        };
        let builder_fee = builder
            .map(|b| rules::builder_fee(ntl, b.fee))
            .filter(|f| !f.is_zero());
        // What the fill moves in or out of the cross balance of the coin's dex.
        let mut cash_delta = zero;
        let entry_dp = rules::entry_px_dp(self.assets.get(&coin).map_or(0, |m| m.sz_decimals));
        let pos = acct.positions.entry(coin.clone()).or_default();
        let start_position = pos.szi;
        let change = rules::apply_fill(pos.szi, pos.entry_ntl, side, px, sz, entry_dp);
        if isolated {
            let abs = start_position.abs();
            let reducing = !start_position.is_zero() && (start_position > zero) != side.is_buy();
            let closed = if reducing { sz.min(abs) } else { zero };
            let opened = sz - closed;
            if closed > zero {
                // The closed share of the position's equity goes back to the cross balance.
                let equity = pos.iso_raw_usd + start_position * px;
                let release = if closed == abs {
                    equity
                } else if policy::ISOLATED_RELEASE_PROPORTIONAL {
                    (equity * closed / abs).round_dp(policy::ISOLATED_DP)
                } else {
                    zero
                };
                pos.iso_raw_usd -= side.sign() * px * closed + release;
                cash_delta += release;
            }
            if opened > zero {
                let margin = (px * opened / leverage).round_dp(policy::ISOLATED_DP);
                pos.iso_raw_usd += margin - side.sign() * px * opened;
                cash_delta -= margin;
            }
            let charges = fee + builder_fee.unwrap_or_default();
            if policy::ISOLATED_FEE_FROM_CROSS {
                cash_delta -= charges;
            } else {
                pos.iso_raw_usd -= charges;
            }
        } else {
            cash_delta -= side.sign() * ntl + fee + builder_fee.unwrap_or_default();
        }
        pos.szi = change.szi;
        pos.entry_ntl = change.entry_ntl;
        pos.funding_since_change = zero;
        if change.reopened || change.szi.is_zero() {
            pos.funding_since_open = zero;
        }
        *acct.cash_mut(coin_dex(&coin)) += cash_delta;
        acct.cum_vlm += ntl;
        let day = acct.daily_vlm.entry(time / MS_PER_DAY).or_default();
        if crossed {
            day.0 += ntl;
        } else {
            day.1 += ntl;
        }
        let tid = self.next_tid;
        self.next_tid += 1;
        let dir = match &liquidation {
            Some(l) if l.method == LiquidationMethod::Adl => policy::ADL_DIR.to_string(),
            Some(l) if l.method == LiquidationMethod::Backstop => {
                policy::liquidation_dir(l.isolated, start_position > zero)
            }
            _ => change.dir,
        };
        let fill = Fill {
            coin,
            px,
            sz,
            side,
            time,
            start_position,
            dir,
            closed_pnl: change.closed_pnl,
            hash: hash.to_string(),
            oid,
            crossed,
            modelled,
            fee,
            tid,
            cloid,
            builder_fee,
            fee_token: "USDC".into(),
            queue,
            liquidation: liquidation.map(|l| FillLiquidation {
                liquidated_user: l.liquidated_user.unwrap_or_else(|| account.clone()),
                mark_px: l.mark_px,
                method: l.method,
            }),
            twap_id: self.twap_slice,
        };
        acct.fills.push(fill.clone());
        fx.push(Effect::Fill { account, fill });
        if done {
            self.finish(oid, OrderStatus::Filled, fx);
        }
    }

    /// Execute `sz` of a spot order at `px` (trading-rules 7.4): the buyer pays the quote and
    /// receives the base less the fee, the seller the reverse; the fee is charged in the token
    /// received, and a builder fee only on the quote side (sells). `startPosition` is the base
    /// balance before the fill and `dir` is `Buy` / `Sell`.
    #[allow(clippy::too_many_arguments)]
    fn fill_spot(
        &mut self,
        oid: Oid,
        px: Px,
        sz: Sz,
        crossed: bool,
        modelled: bool,
        time: TimeMs,
        hash: &str,
        queue: Option<QueueFillInfo>,
        fx: &mut Vec<Effect>,
    ) {
        let zero = Decimal::ZERO;
        let Some(order) = self.orders.get_mut(&oid) else {
            return;
        };
        let (account, coin, side) = (order.account.clone(), order.coin.clone(), order.side);
        let (cloid, builder) = (order.cloid.clone(), order.builder.clone());
        order.sz = (order.sz - sz).max(zero);
        let done = order.sz.is_zero();
        let Some(pair) = self.assets.get(&coin).and_then(|m| m.spot.clone()) else {
            return;
        };
        let mut rate = self.spot_fee_rate(&account, crossed, time);
        if self.is_stable_pair(&pair) {
            rate *= policy::STABLE_PAIR_FEE_SCALE;
        }
        let scale = self.assets.get(&coin).and_then(|m| m.deployer_fee_scale);
        let Some(acct) = self.accounts.get_mut(&account) else {
            return;
        };
        let ntl = px * sz;
        let start_position = acct.spot_total(&pair.base.name);
        let mut closed_pnl = zero;
        let (fee, fee_token, builder_fee) = match side {
            Side::Bid => {
                // HIP-4 outcome shares are free to open; only closing pays.
                let fee = if coin.starts_with('#') {
                    zero
                } else {
                    policy::round_spot_fee(sz * rate, pair.base.wei_decimals)
                };
                let quote = acct.spot.entry(pair.quote.name.clone()).or_default();
                quote.token = pair.quote.index;
                quote.total -= ntl;
                let base = acct.spot.entry(pair.base.name.clone()).or_default();
                base.token = pair.base.index;
                base.total += sz - fee;
                base.entry_ntl += ntl;
                (fee, pair.base.name.clone(), None)
            }
            Side::Ask => {
                let rate = if coin.starts_with('#') {
                    policy::market_fee_rate(rate, scale, false)
                } else {
                    rate
                };
                let fee = policy::round_spot_fee(ntl * rate, pair.quote.wei_decimals);
                let builder_fee = builder
                    .map(|b| {
                        policy::round_spot_fee(
                            ntl * Decimal::from(b.fee) / dec!(100000),
                            pair.quote.wei_decimals,
                        )
                    })
                    .filter(|f| !f.is_zero());
                let base = acct.spot.entry(pair.base.name.clone()).or_default();
                base.token = pair.base.index;
                let sold_entry = if base.total > zero {
                    (base.entry_ntl * sz.min(base.total) / base.total)
                        .round_dp_with_strategy(policy::SPOT_FEE_DECIMALS, RoundingStrategy::ToZero)
                } else {
                    zero
                };
                base.entry_ntl -= sold_entry;
                base.total -= sz;
                if base.total.is_zero() {
                    base.entry_ntl = zero;
                }
                closed_pnl = ntl - sold_entry;
                let quote = acct.spot.entry(pair.quote.name.clone()).or_default();
                quote.token = pair.quote.index;
                quote.total += ntl - fee - builder_fee.unwrap_or_default();
                (fee, pair.quote.name.clone(), builder_fee)
            }
        };
        acct.cum_vlm += ntl;
        let day = acct.daily_vlm.entry(time / MS_PER_DAY).or_default();
        if crossed {
            day.0 += ntl;
        } else {
            day.1 += ntl;
        }
        let tid = self.next_tid;
        self.next_tid += 1;
        let fill = Fill {
            coin,
            px,
            sz,
            side,
            time,
            start_position,
            dir: if side.is_buy() { "Buy" } else { "Sell" }.to_string(),
            closed_pnl,
            hash: hash.to_string(),
            oid,
            crossed,
            modelled,
            fee,
            tid,
            cloid,
            builder_fee,
            fee_token,
            queue,
            liquidation: None,
            twap_id: self.twap_slice,
        };
        acct.fills.push(fill.clone());
        fx.push(Effect::Fill { account, fill });
        if done {
            self.finish(oid, OrderStatus::Filled, fx);
        }
    }

    /// A spot pair between two quote tokens (USDT0/USDC, USDE/USDC, USDH/USDC on mainnet): its
    /// base is the quote of some listed pair.
    fn is_stable_pair(&self, pair: &sb_core::SpotPairMeta) -> bool {
        self.assets
            .values()
            .filter_map(|m| m.spot.as_ref())
            .any(|p| p.quote.name == pair.base.name)
    }

    /// The spot fee rate of an account (trading-rules 7.1 base tier: `spotCross` / `spotAdd`).
    pub(crate) fn spot_fee_rate(&self, _account: &str, crossed: bool, _time: TimeMs) -> Decimal {
        if crossed {
            policy::SPOT_TAKER_FEE_RATE
        } else {
            policy::SPOT_MAKER_FEE_RATE
        }
    }

    /// Cancel resting reduce-only orders that no longer reduce the position (trading-rules 2.4).
    pub(crate) fn sweep_reduce_only(
        &mut self,
        account: &Address,
        coin: &str,
        fx: &mut Vec<Effect>,
    ) {
        let Some(acct) = self.accounts.get(account) else {
            return;
        };
        let szi = acct.positions.get(coin).map_or(Decimal::ZERO, |p| p.szi);
        let stale: Vec<(Oid, bool)> = acct
            .open_orders
            .iter()
            .filter_map(|o| self.orders.get(o))
            .filter(|r| {
                r.reduce_only
                    && r.coin == coin
                    && (szi.is_zero() || (szi > Decimal::ZERO) == r.side.is_buy())
            })
            .map(|r| (r.oid, r.is_position_tpsl))
            .collect();
        for (oid, position_tpsl) in stale {
            let status = if position_tpsl {
                policy::POSITION_TPSL_FLAT_STATUS
            } else {
                policy::REDUCE_ONLY_STALE_STATUS
            };
            self.finish(oid, status, fx);
        }
    }

    /// Rule 2 of the estimator for one real trade row, for every resting paper order it reaches.
    #[allow(clippy::too_many_arguments)]
    fn on_trade(
        &mut self,
        coin: &str,
        time: TimeMs,
        px: Px,
        sz: Sz,
        aggressor: Side,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) {
        self.markets.entry(coin.to_string()).or_default().trade(
            time,
            px,
            sz,
            aggressor,
            self.config.carry_consumption,
        );
        let side = aggressor.opposite();
        // Orders at or through the trade price, in price-time priority.
        let mut reached: Vec<(Px, Oid)> = self
            .resting
            .get(coin)
            .into_iter()
            .flatten()
            .filter_map(|o| self.orders.get(o))
            .filter(|o| o.side == side && !better(side, px, o.limit_px))
            .map(|o| (o.limit_px, o.oid))
            .collect();
        reached.sort_by(|a, b| match side {
            Side::Bid => b.0.cmp(&a.0).then(a.1.cmp(&b.1)),
            Side::Ask => a.0.cmp(&b.0).then(a.1.cmp(&b.1)),
        });
        let mut paper_used = Decimal::ZERO;
        for (limit_px, oid) in reached {
            let Some(order) = self.orders.get_mut(&oid).filter(|o| o.status.is_open()) else {
                continue;
            };
            let remaining = order.sz;
            let Some(q) = order.queue.as_mut() else {
                continue;
            };
            let Some((mut fill_sz, info)) =
                q.on_trade(time, sz, limit_px != px, remaining, paper_used)
            else {
                continue;
            };
            // The estimate is a real number but an execution is a whole number of lots: round the
            // overflow down, so no fill or position ever has a size the lot rule forbids.
            if let Some(meta) = self.assets.get(coin) {
                fill_sz =
                    fill_sz.round_dp_with_strategy(meta.sz_decimals, RoundingStrategy::ToZero);
                if fill_sz.is_zero() {
                    continue;
                }
            }
            let (account, reduce_only) = (order.account.clone(), order.reduce_only);
            let szi = self
                .accounts
                .get(&account)
                .and_then(|a| a.positions.get(coin))
                .map_or(Decimal::ZERO, |p| p.szi);
            if reduce_only {
                fill_sz = fill_sz.min(szi.abs());
                if fill_sz.is_zero() {
                    self.sweep_reduce_only(&account, coin, fx);
                    continue;
                }
            }
            // Margin is checked again for the resting side when it matches (section 10.1).
            let increase = rules::position_increase(szi, side.sign() * fill_sz);
            if increase > Decimal::ZERO
                && !self.is_spot(coin)
                && let Some(acct) = self.accounts.get(&account)
            {
                let t = self.totals_in(acct, coin_dex(coin));
                let need = increase * limit_px / Decimal::from(self.leverage_of(&account, coin));
                if need > t.cross_value - t.cross_margin_used {
                    self.finish(oid, OrderStatus::MarginCanceled, fx);
                    continue;
                }
            }
            self.fill(
                oid,
                limit_px,
                fill_sz,
                false,
                false,
                time,
                hash,
                Some(info),
                fx,
            );
            paper_used += fill_sz;
            self.sweep_reduce_only(&account, coin, fx);
        }
    }

    /// One block of an order-level feed: keep the coin's order-level book current and move the
    /// counted queue of every resting paper order at a changed price.
    fn on_order_diffs(&mut self, coin: &str, diffs: &[OrderDiff]) {
        if let Some(book) = self.l4.get_mut(coin) {
            for d in diffs {
                book.apply(d);
            }
        }
        let Some(oids) = self.resting.get(coin) else {
            return;
        };
        for oid in oids {
            let Some(o) = self.orders.get_mut(oid) else {
                continue;
            };
            let (side, px) = (o.side, o.limit_px);
            let Some(q) = o.queue.as_mut().filter(|q| q.is_exact()) else {
                continue;
            };
            for d in diffs.iter().filter(|d| d.side == side && d.px == px) {
                q.on_order_diff(d);
            }
        }
    }

    /// A resting ALO that paid the priority fee goes ahead of the size that joined its level within
    /// the last 400 ms ([`QueueState::jump_fresh`]). Not applied to a counted queue: the
    /// order-level feed does not say when each order joined, so the jump is left out there.
    fn priority_jump(&mut self, oid: Oid) {
        let Some(o) = self.orders.get_mut(&oid) else {
            return;
        };
        if o.queue.as_ref().is_some_and(QueueState::is_exact) {
            return;
        }
        let (Some(q), Some(market)) = (o.queue.as_mut(), self.markets.get(&o.coin)) else {
            return;
        };
        if let Some(fresh) =
            market.fresh_sz(o.side, o.limit_px, self.now, self.config.visible_levels)
        {
            q.jump_fresh(fresh, Decimal::ONE);
        }
    }

    /// Rule 1 with the level's order count.
    fn placement_queue(market: &Market, side: Side, px: Px, visible: usize) -> QueueState {
        let shown = market.displayed_n(side, px, visible);
        QueueState::at_placement_n(shown.map(|l| l.0), shown.map(|l| l.1))
    }

    /// Rules 3-6 for every resting order of `coin` from a full book snapshot.
    fn sample_book(&mut self, coin: &str) {
        let (Some(market), Some(oids)) = (self.markets.get(coin), self.resting.get(coin)) else {
            return;
        };
        let params = self.config.queue_params(coin);
        for oid in oids {
            if let Some(o) = self.orders.get_mut(oid)
                && let Some(q) = o.queue.as_mut()
            {
                let shown = market.displayed_n(o.side, o.limit_px, self.config.visible_levels);
                q.on_sample_n(shown.map(|l| l.0), shown.map(|l| l.1), params);
            }
        }
    }

    /// Rules 3-5 from a top-of-book update: it samples the touch and proves that every better
    /// price is empty. It says nothing about deeper levels.
    fn sample_bbo(&mut self, coin: &str, bid: Option<&Level>, ask: Option<&Level>) {
        let Some(oids) = self.resting.get(coin) else {
            return;
        };
        let params = self.config.queue_params(coin);
        for oid in oids {
            let Some(o) = self.orders.get_mut(oid) else {
                continue;
            };
            let top = if o.side == Side::Bid { bid } else { ask };
            let (displayed, n) = match top {
                None => (Decimal::ZERO, 0),
                Some(t) if t.px == o.limit_px => (t.sz, t.n),
                Some(t) if better(o.side, o.limit_px, t.px) => (Decimal::ZERO, 0),
                Some(_) => continue,
            };
            if let Some(q) = o.queue.as_mut() {
                q.on_sample_n(Some(displayed), Some(n), params);
            }
        }
    }

    /// Synthetic funding at `t` (trading-rules 8.1): every main-dex perp with a book closes the
    /// hours that ended, samples its premium once per 5-second slot from the visible book
    /// against the oracle (mark, then mid, when there is none), and settles each closed hour
    /// [`policy::SYNTHETIC_FUNDING_GRACE_MS`] after it ended unless a mirrored settlement for it
    /// arrived. An hour without samples pays the interest rate alone.
    fn synthetic_funding(&mut self, t: TimeMs, fx: &mut Vec<Effect>) {
        let coins: Vec<Coin> = self
            .markets
            .keys()
            .filter(|c| {
                !c.contains(':')
                    && !c.starts_with('#')
                    && self.assets.get(*c).is_some_and(|m| m.spot.is_none())
            })
            .cloned()
            .collect();
        let hour = t / MS_PER_HOUR;
        let slot = t / policy::PREMIUM_SAMPLE_MS;
        let mut settle = Vec::new();
        for coin in coins {
            let Some(m) = self.markets.get_mut(&coin) else {
                continue;
            };
            let oracle = m.oracle_px.or(m.mark_px).or_else(|| m.mid());
            let sample = match (oracle, m.bids.is_empty() || m.asks.is_empty()) {
                (Some(o), false) if o > Decimal::ZERO => {
                    let n = policy::impact_notional(&coin);
                    crate::market::impact_px(&m.bids, n)
                        .zip(crate::market::impact_px(&m.asks, n))
                        .map(|(b, a)| policy::premium_sample(b, a, o))
                }
                _ => None,
            };
            let acc = m
                .premium
                .get_or_insert_with(|| crate::market::PremiumAccrual {
                    hour,
                    ..Default::default()
                });
            if hour > acc.hour {
                let avg = if acc.n == 0 {
                    Decimal::ZERO
                } else {
                    acc.sum / Decimal::from(acc.n)
                };
                acc.due
                    .push((acc.hour + 1, policy::hourly_funding_rate(avg)));
                // Hours with no event at all pay the interest rate alone.
                for b in acc.hour + 2..=hour {
                    acc.due
                        .push((b, policy::hourly_funding_rate(Decimal::ZERO)));
                }
                *acc = crate::market::PremiumAccrual {
                    hour,
                    due: std::mem::take(&mut acc.due),
                    ..Default::default()
                };
            }
            if slot > acc.slot
                && let Some(p) = sample
            {
                acc.sum += p;
                acc.n += 1;
                acc.slot = slot;
            }
            while let Some(&(b, rate)) = acc.due.first() {
                if t < (b * MS_PER_HOUR).saturating_add(policy::SYNTHETIC_FUNDING_GRACE_MS) {
                    break;
                }
                acc.due.remove(0);
                if m.last_funding_hour.is_none_or(|h| h < b) {
                    m.last_funding_hour = Some(b);
                    if let Some(o) = oracle {
                        settle.push((coin.clone(), b * MS_PER_HOUR, rate, o));
                    }
                }
            }
        }
        for (coin, time, rate, oracle) in settle {
            self.settle_funding(&coin, time, rate, oracle, fx);
        }
    }

    /// Apply one mainnet funding settlement to every open position in `coin` (trading-rules 8):
    /// `usdc = −szi × oracle × rate`, positive = received.
    fn settle_funding(
        &mut self,
        coin: &str,
        time: TimeMs,
        rate: Decimal,
        oracle_px: Px,
        fx: &mut Vec<Effect>,
    ) {
        let default_isolated = self.assets.get(coin).is_some_and(|m| m.only_isolated);
        for (addr, acct) in self.accounts.iter_mut() {
            let Some(pos) = acct.positions.get_mut(coin).filter(|p| !p.szi.is_zero()) else {
                continue;
            };
            let isolated = pos.isolated.unwrap_or(default_isolated);
            let usdc = policy::round_funding(-pos.szi * oracle_px * rate);
            pos.funding_all_time -= usdc;
            pos.funding_since_open -= usdc;
            pos.funding_since_change -= usdc;
            let payment = FundingPayment {
                time,
                coin: coin.to_string(),
                usdc,
                szi: pos.szi,
                funding_rate: rate,
            };
            // Funding of an isolated position stays inside its margin.
            if isolated {
                pos.iso_raw_usd += usdc;
            } else {
                *acct.cash_mut(coin_dex(coin)) += usdc;
            }
            acct.funding.push(payment.clone());
            fx.push(Effect::Funding {
                account: addr.clone(),
                payment,
            });
        }
    }

    // ---------------------------------------------------------------------------------------
    // Derived numbers
    // ---------------------------------------------------------------------------------------

    /// The price used for margin and PnL in `coin` (mirrored mark, with fallbacks).
    pub fn reference_px(&self, coin: &str) -> Option<Px> {
        self.markets.get(coin).and_then(Market::reference_px)
    }

    /// The account's leverage setting for `coin`: what `updateLeverage` set, else
    /// `min(20, maxLeverage)`.
    pub fn leverage_of(&self, account: &str, coin: &str) -> u32 {
        self.accounts
            .get(account)
            .and_then(|a| a.positions.get(coin))
            .and_then(|p| p.leverage)
            .unwrap_or_else(|| {
                policy::default_leverage(self.assets.get(coin).map_or(1, |m| m.max_leverage))
            })
            .max(1)
    }

    pub(crate) fn leverage_in(&self, acct: &Account, coin: &str) -> u32 {
        acct.positions
            .get(coin)
            .and_then(|p| p.leverage)
            .unwrap_or_else(|| {
                policy::default_leverage(self.assets.get(coin).map_or(1, |m| m.max_leverage))
            })
            .max(1)
    }

    /// True when the account's position in `coin` is (or would be) isolated.
    pub fn is_isolated(&self, account: &str, coin: &str) -> bool {
        match self.accounts.get(account) {
            Some(a) => self.isolated_in(a, coin),
            None => self.assets.get(coin).is_some_and(|m| m.only_isolated),
        }
    }

    pub(crate) fn isolated_in(&self, acct: &Account, coin: &str) -> bool {
        acct.positions
            .get(coin)
            .and_then(|p| p.isolated)
            .unwrap_or_else(|| self.assets.get(coin).is_some_and(|m| m.only_isolated))
    }

    /// Maintenance margin of a position of notional `value` in `coin`.
    pub(crate) fn maintenance_of(&self, coin: &str, value: Usd) -> Usd {
        match self.assets.get(coin) {
            Some(meta) => rules::maintenance_margin(meta, value),
            None => value / Decimal::TWO,
        }
    }

    /// The mark of `coin`, or the entry price of `pos` when no price is known.
    pub(crate) fn mark_or_entry(&self, coin: &str, pos: &Position) -> Px {
        self.reference_px(coin).unwrap_or_else(|| pos.entry_px())
    }

    /// `(equity, maintenance, notional)` of an open isolated position.
    pub(crate) fn iso_figures(&self, acct: &Account, coin: &str) -> Option<(Usd, Usd, Usd)> {
        let pos = acct.positions.get(coin).filter(|p| !p.szi.is_zero())?;
        let mark = self.mark_or_entry(coin, pos);
        let value = pos.szi.abs() * mark;
        Some((
            pos.iso_raw_usd + pos.szi * mark,
            self.maintenance_of(coin, value),
            value,
        ))
    }

    /// Margin one open order reserves (trading-rules 10.1, `policy::resting_order_reserve`).
    pub(crate) fn order_reserve(&self, acct: &Account, o: &Order) -> Usd {
        if o.reduce_only
            || o.waiting
            || (o.is_untriggered() && !policy::UNTRIGGERED_RESERVES_MARGIN)
        {
            return Decimal::ZERO;
        }
        let szi = acct.positions.get(&o.coin).map_or(Decimal::ZERO, |p| p.szi);
        let increase = rules::position_increase(szi, o.side.sign() * o.sz);
        policy::resting_order_reserve(increase, o.limit_px, self.leverage_in(acct, &o.coin))
    }

    /// Totals of one perp dex's clearinghouse (`""` = the first dex): its balance, its
    /// positions and the margin its open orders reserve.
    pub(crate) fn totals_in(&self, acct: &Account, dex: &str) -> Totals {
        let zero = Decimal::ZERO;
        let mut t = Totals {
            cross_value: acct.cash_of(dex),
            cross_ntl: zero,
            cross_margin_used: zero,
            cross_maintenance: zero,
            reserved: zero,
            transfer_margin: zero,
            iso_equity: zero,
            iso_ntl: zero,
        };
        for (coin, pos) in acct.positions.iter().filter(|(c, _)| coin_dex(c) == dex) {
            if pos.szi.is_zero() {
                // A flat isolated position holds no margin; keep any residue visible.
                t.iso_equity += pos.iso_raw_usd;
                continue;
            }
            let mark = self.mark_or_entry(coin, pos);
            let value = pos.szi.abs() * mark;
            if self.isolated_in(acct, coin) {
                t.iso_equity += pos.iso_raw_usd + pos.szi * mark;
                t.iso_ntl += value;
            } else {
                t.cross_value += pos.szi * mark;
                t.cross_ntl += value;
                let initial = value / Decimal::from(self.leverage_in(acct, coin));
                t.cross_margin_used += initial;
                t.transfer_margin += policy::transfer_margin(dex, initial, value);
                t.cross_maintenance += self.maintenance_of(coin, value);
            }
        }
        for o in acct
            .open_orders
            .iter()
            .filter_map(|o| self.orders.get(o))
            .filter(|o| coin_dex(&o.coin) == dex && !self.is_spot(&o.coin))
        {
            t.reserved += self.order_reserve(acct, o);
        }
        t
    }

    /// The collateral token of a perp dex (`""` = the first dex, USDC): the `collateralToken` of
    /// any of its assets, 0 when none is known.
    pub(crate) fn dex_collateral(&self, dex: &str) -> u32 {
        if dex.is_empty() {
            return 0;
        }
        let prefix = format!("{dex}:");
        self.assets
            .range(prefix.clone()..)
            .next()
            .filter(|(c, _)| c.starts_with(&prefix))
            .map_or(0, |(_, m)| m.collateral_token)
    }

    /// True when `dex`'s cross positions are margined by a unified account's one USDC balance.
    pub(crate) fn unified_pooled(&self, acct: &Account, dex: &str) -> bool {
        policy::UNIFIED_CROSS_POOL
            && acct.abstraction == Abstraction::Unified
            && self.dex_collateral(dex) == 0
    }

    /// The perp dexes whose cross positions share one margin check with `dex`'s. A unified
    /// account margins every USDC dex from its one balance (`policy::UNIFIED_CROSS_POOL`): the
    /// first dex plus each USDC builder dex it holds a balance or position on. Otherwise just
    /// `dex`.
    pub(crate) fn cross_pool(&self, acct: &Account, dex: &str) -> Vec<String> {
        if !self.unified_pooled(acct, dex) {
            return vec![dex.to_string()];
        }
        let mut pool: BTreeSet<String> = BTreeSet::from([String::new()]);
        pool.extend(acct.dex_cash.keys().cloned());
        pool.extend(acct.positions.keys().map(|c| coin_dex(c).to_string()));
        pool.into_iter()
            .filter(|d| self.dex_collateral(d) == 0)
            .collect()
    }

    /// `(equity, maintenance, notional)` of the cross margin check `dex` belongs to: the dex's
    /// cross account, or for a unified account the pooled cross accounts of every USDC dex plus
    /// the spot USDC its open orders hold (mainnet counts the whole spot USDC balance).
    pub(crate) fn cross_figures(&self, acct: &Account, dex: &str) -> (Usd, Usd, Usd) {
        let mut equity = if self.unified_pooled(acct, dex) {
            acct.spot_total(USDC)
        } else {
            Decimal::ZERO
        };
        let (mut mm, mut ntl) = (Decimal::ZERO, Decimal::ZERO);
        for d in self.cross_pool(acct, dex) {
            let t = self.totals_in(acct, &d);
            equity += t.cross_value;
            mm += t.cross_maintenance;
            ntl += t.cross_ntl;
        }
        (equity, mm, ntl)
    }

    /// A unified account's perp side as its spot USDC row reports it (trading-rules 11.2a):
    /// `(total, hold)` summed over the USDC dexes it uses, the account value of each and what it
    /// keeps back (transfer margin of the cross positions, order reserve, isolated margins).
    /// `None` for a standard account.
    pub fn unified_perp_usdc(&self, address: &str) -> Option<(Usd, Usd)> {
        let acct = self.accounts.get(address)?;
        if !self.unified_pooled(acct, "") {
            return None;
        }
        let (mut total, mut hold) = (Decimal::ZERO, Decimal::ZERO);
        for d in self.cross_pool(acct, "") {
            let t = self.totals_in(acct, &d);
            total += t.account_value();
            hold += t.transfer_margin + t.reserved + t.iso_equity;
        }
        Some((total, hold))
    }

    /// True when `coin` is a spot pair.
    pub fn is_spot(&self, coin: &str) -> bool {
        self.assets.get(coin).is_some_and(AssetMeta::is_spot)
    }

    /// What open orders hold of a spot token (`spotClearinghouseState.hold`,
    /// [`policy::SPOT_TRIGGER_HOLDS`]), optionally leaving one order out.
    pub(crate) fn spot_hold(&self, acct: &Account, token: &str, except: Option<Oid>) -> Decimal {
        let mut hold = Decimal::ZERO;
        for o in acct.open_orders.iter().filter_map(|o| self.orders.get(o)) {
            if Some(o.oid) == except
                || o.waiting
                || (o.is_untriggered() && !policy::SPOT_TRIGGER_HOLDS)
            {
                continue;
            }
            let Some(pair) = self.assets.get(&o.coin).and_then(|m| m.spot.as_ref()) else {
                continue;
            };
            match o.side {
                Side::Ask if pair.base.name == token => hold += o.sz,
                Side::Bid if pair.quote.name == token => hold += o.sz * o.limit_px,
                _ => {}
            }
        }
        hold
    }

    // ---------------------------------------------------------------------------------------
    // Views
    // ---------------------------------------------------------------------------------------

    /// Current exchange time: the latest time any event or command carried.
    pub fn now(&self) -> TimeMs {
        self.now
    }

    /// The configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Metadata of `coin`, if mirrored.
    pub fn asset(&self, coin: &str) -> Option<&AssetMeta> {
        self.assets.get(coin)
    }

    /// Metadata of the asset with wire id `asset_id` (the `a` of an order action).
    pub fn asset_by_id(&self, asset_id: u32) -> Option<&AssetMeta> {
        self.assets.values().find(|a| a.asset_id == asset_id)
    }

    /// The mirrored market of `coin`.
    pub fn market(&self, coin: &str) -> Option<&Market> {
        self.markets.get(coin)
    }

    /// Replace the configuration, keeping all state. Used by the server after loading a snapshot
    /// so that the operator's current settings win over the ones stored with the state. The
    /// order-id counter is not touched.
    pub fn set_config(&mut self, config: EngineConfig) {
        self.config = config;
    }

    /// Addresses of every paper account, in address order.
    pub fn account_addresses(&self) -> Vec<&str> {
        self.accounts.keys().map(String::as_str).collect()
    }

    /// Admin: put an account back to a fresh state with `balance` (or the configured starting
    /// balance). Its open orders are canceled first (one [`Effect::OrderUpdate`] each), then
    /// positions, fills, funding, order history and counters are dropped. Registered agents are
    /// kept. Creates the account when it does not exist.
    pub fn reset_account(&mut self, address: &str, balance: Option<Usd>) -> Vec<Effect> {
        let mut fx = Vec::new();
        let open: Vec<Oid> = self
            .accounts
            .get(address)
            .map(|a| a.open_orders.iter().copied().collect())
            .unwrap_or_default();
        for oid in open {
            self.finish(oid, OrderStatus::Canceled, &mut fx);
        }
        self.orders.retain(|_, o| o.account != address);
        self.pending.retain(|(_, s)| s.account != address);
        self.accounts.insert(
            address.to_string(),
            Account {
                cash: balance.unwrap_or(self.config.starting_balance),
                ..Account::default()
            },
        );
        fx
    }

    /// True when `address` has a paper account.
    pub fn has_account(&self, address: &str) -> bool {
        self.accounts.contains_key(address)
    }

    /// Raw stored state of an account.
    pub fn account(&self, address: &str) -> Option<&Account> {
        self.accounts.get(address)
    }

    /// The account a signer acts for: its master when it is a registered agent, else itself when
    /// it is an account. The agent mapping wins because an address can hold a paper account it
    /// never asked for (one funded when a read named it) and still be approved as an agent later;
    /// on Hyperliquid an approved agent always signs for its master.
    pub fn resolve_signer(&self, signer: &str) -> Option<&str> {
        match self.agents.get(signer) {
            Some(master) => Some(master.as_str()),
            None => self.accounts.get_key_value(signer).map(|(k, _)| k.as_str()),
        }
    }

    /// Agent wallets registered for `master`.
    pub fn agents_of(&self, master: &str) -> Vec<&str> {
        self.agents
            .iter()
            .filter(|(_, m)| m.as_str() == master)
            .map(|(a, _)| a.as_str())
            .collect()
    }

    /// `clearinghouseState` with every identity of trading-rules section 12 recomputed from the
    /// latest mark prices. An unknown address gets the all-zero state.
    pub fn clearinghouse_state(&self, address: &str) -> ClearinghouseState {
        self.clearinghouse_state_in(address, "")
    }

    /// `clearinghouseState` of one perp dex (`""` = the first dex, else a builder dex): that
    /// dex's balance and positions only (`info.md` 5.1).
    pub fn clearinghouse_state_in(&self, address: &str, dex: &str) -> ClearinghouseState {
        let zero = Decimal::ZERO;
        let empty = Account::default();
        let acct = self.accounts.get(address).unwrap_or(&empty);
        let t = self.totals_in(acct, dex);
        let (pool_equity, pool_mm, _) = self.cross_figures(acct, dex);
        let mut asset_positions = Vec::new();
        for (coin, pos) in acct
            .positions
            .iter()
            .filter(|(c, p)| !p.szi.is_zero() && coin_dex(c) == dex)
        {
            let mark = self.mark_or_entry(coin, pos);
            let leverage = self.leverage_in(acct, coin);
            let isolated = self.isolated_in(acct, coin);
            let position_value = pos.szi.abs() * mark;
            let unrealized_pnl = pos.szi * (mark - pos.entry_px());
            // Displayed truncated to `6 − szDecimals` decimals; uPnL uses the exact cost basis.
            let entry_px = pos.entry_px().round_dp_with_strategy(
                rules::entry_px_dp(self.assets.get(coin).map_or(0, |m| m.sz_decimals)),
                RoundingStrategy::ToZero,
            );
            let equity_at_entry = pos.entry_ntl / Decimal::from(leverage);
            let meta = self.assets.get(coin);
            let (margin_used, margin_available) = if isolated {
                let equity = pos.iso_raw_usd + pos.szi * mark;
                (equity, equity - self.maintenance_of(coin, position_value))
            } else {
                (
                    position_value / Decimal::from(leverage),
                    pool_equity - pool_mm,
                )
            };
            asset_positions.push(PositionView {
                coin: coin.clone(),
                szi: pos.szi,
                leverage,
                isolated_raw_usd: isolated.then_some(pos.iso_raw_usd),
                entry_px,
                position_value,
                unrealized_pnl,
                return_on_equity: if equity_at_entry.is_zero() {
                    zero
                } else {
                    unrealized_pnl / equity_at_entry
                },
                liquidation_px: meta
                    .and_then(|m| rules::liquidation_px(m, pos.szi, mark, margin_available)),
                margin_used,
                max_leverage: meta.map_or(leverage, |m| m.max_leverage),
                cum_funding: CumFunding {
                    all_time: pos.funding_all_time,
                    since_open: pos.funding_since_open,
                    since_change: pos.funding_since_change,
                },
            });
        }
        let margin_summary = MarginSummary {
            account_value: t.account_value(),
            total_ntl_pos: t.cross_ntl + t.iso_ntl,
            total_raw_usd: acct.total_cash_in(dex),
            total_margin_used: t.cross_margin_used + t.iso_equity,
        };
        let cross_margin_summary = MarginSummary {
            account_value: t.cross_value,
            total_ntl_pos: t.cross_ntl,
            total_raw_usd: acct.cash_of(dex),
            total_margin_used: t.cross_margin_used,
        };
        ClearinghouseState {
            margin_summary,
            cross_margin_summary,
            cross_maintenance_margin_used: t.cross_maintenance,
            withdrawable: t.cross_transferable().max(zero),
            asset_positions,
            time: self.now,
        }
    }

    /// Spot balances (`spotClearinghouseState.balances`), by token index: `(name, balance,
    /// hold)`. Every token the account ever held is listed.
    pub fn spot_balances(&self, address: &str) -> Vec<(String, SpotBalance, Decimal)> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        let mut out: Vec<(String, SpotBalance, Decimal)> = acct
            .spot
            .iter()
            .map(|(name, b)| (name.clone(), b.clone(), self.spot_hold(acct, name, None)))
            .collect();
        out.sort_by_key(|(_, b, _)| b.token);
        out
    }

    /// The children of a `normalTpsl` parent, in placement order, as they are now.
    pub fn children_of(&self, order: &Order) -> Vec<Order> {
        order
            .children
            .iter()
            .filter_map(|c| self.orders.get(c))
            .cloned()
            .collect()
    }

    /// Admin: set the mark price of `coin` (until the feed's next one) and run the trigger and
    /// liquidation checks against it.
    pub fn set_mark(&mut self, coin: &str, mark_px: Px) -> Vec<Effect> {
        let mut fx = Vec::new();
        self.markets.entry(coin.to_string()).or_default().mark_px = Some(mark_px);
        self.on_mark(coin, &mut fx);
        self.check_challenges(&mut fx);
        self.enforce_retention();
        fx
    }

    /// Open orders, newest first (`openOrders` / `frontendOpenOrders`).
    pub fn open_orders(&self, address: &str) -> Vec<Order> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        acct.open_orders
            .iter()
            .rev()
            .filter_map(|o| self.orders.get(o))
            .cloned()
            .collect()
    }

    /// One order with its status (`orderStatus`). Scoped to `address`: another account's order is
    /// unknown. A cloid resolves to the latest order that used it.
    pub fn order_status(&self, address: &str, order: &OrderRef) -> Option<Order> {
        let acct = self.accounts.get(address)?;
        let oid = match order {
            OrderRef::Oid(o) => *o,
            OrderRef::Cloid(c) => *acct.cloids.get(c)?,
        };
        self.orders
            .get(&oid)
            .filter(|o| o.account == address)
            .cloned()
    }

    /// Fills, newest first, at most `limit` (`userFills`).
    pub fn fills(&self, address: &str, limit: usize) -> Vec<Fill> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        newest(&acct.fills, self.config.retention.fills)
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    /// Fills with `start <= time <= end`, oldest first, at most `limit` (`userFillsByTime`).
    pub fn fills_by_time(
        &self,
        address: &str,
        start: TimeMs,
        end: Option<TimeMs>,
        limit: usize,
    ) -> Vec<Fill> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        let end = end.unwrap_or(TimeMs::MAX);
        newest(&acct.fills, self.config.retention.fills)
            .iter()
            .filter(|f| f.time >= start && f.time <= end)
            .take(limit)
            .cloned()
            .collect()
    }

    /// One row per order status change, newest first, at most `limit` (`historicalOrders`). Each
    /// row is the order as it was at that change, with `status` and `status_timestamp`.
    pub fn historical_orders(&self, address: &str, limit: usize) -> Vec<Order> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        newest(&acct.history, self.config.retention.history_rows)
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    /// Funding payments with `start <= time <= end`, oldest first, at most `limit` (`userFunding`).
    pub fn funding_history(
        &self,
        address: &str,
        start: TimeMs,
        end: Option<TimeMs>,
        limit: usize,
    ) -> Vec<FundingPayment> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        let end = end.unwrap_or(TimeMs::MAX);
        newest(&acct.funding, self.config.retention.funding)
            .iter()
            .filter(|f| f.time >= start && f.time <= end)
            .take(limit)
            .cloned()
            .collect()
    }

    /// Fee schedule and the account's daily paper volume (`userFees`).
    pub fn fees(&self, address: &str) -> FeeView {
        let daily_user_vlm = self
            .accounts
            .get(address)
            .map(|a| {
                a.daily_vlm
                    .iter()
                    .map(|(day, (cross, add))| DailyVolume {
                        day: *day,
                        user_cross: *cross,
                        user_add: *add,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let today = self.now / MS_PER_DAY;
        let rates = self
            .accounts
            .get(address)
            .map(|a| self.fee_rates(a, today))
            .unwrap_or_else(|| self.fee_rates(&Account::default(), today));
        FeeView {
            cross: self.config.taker_fee_rate,
            add: self.config.maker_fee_rate,
            user_cross_rate: rates.user_cross,
            user_add_rate: rates.user_add,
            tier: rates.tier,
            staking_discount: rates.staking,
            staking_bps_of_max_supply: rates.staking_bps,
            referral_discount: rates.referral,
            daily_user_vlm,
        }
    }

    /// End of the post-only window, when one is open.
    pub fn post_only_until(&self) -> Option<TimeMs> {
        self.post_only_until.filter(|u| self.now < *u)
    }

    /// Request counters (`userRateLimit`): `nRequestsCap = 10000 + floor(cumVlm)`; reserved
    /// requests offset the count ("nRequestsUsed: max(0, cumulative_used minus reserved)",
    /// "nRequestsSurplus: max(0, reserved minus cumulative_used)", info-endpoint docs).
    pub fn rate_limit(&self, address: &str) -> RateLimitView {
        let (cum_vlm, used, reserved) = self
            .accounts
            .get(address)
            .map_or((Decimal::ZERO, 0, 0), |a| {
                (a.cum_vlm, a.n_requests, a.reserved_requests)
            });
        RateLimitView {
            cum_vlm,
            n_requests_used: used.saturating_sub(reserved),
            n_requests_cap: policy::request_cap(cum_vlm),
            n_requests_surplus: reserved.saturating_sub(used),
        }
    }

    /// `reserveRequestWeight`: the cost leaves the signer's cross perp balance (first dex) and
    /// the requests go to `destination`, which must already exist (exchange-endpoint docs).
    fn reserve_request_weight(
        &mut self,
        account: &Address,
        weight: u64,
        destination: Option<Address>,
    ) -> CommandOutcome {
        let to = destination.unwrap_or_else(|| account.clone());
        if !self.accounts.contains_key(&to) {
            return CommandOutcome::Error(policy::err_reserve_destination(&to));
        }
        let cost = Decimal::from(weight) * policy::RESERVE_REQUEST_COST;
        let available = self.accounts.get(account).map_or(Decimal::ZERO, |a| {
            self.totals_in(a, "").cross_transferable()
        });
        if weight == 0 || cost > available {
            return CommandOutcome::Error(policy::ERR_RESERVE_BALANCE.into());
        }
        if let Some(a) = self.accounts.get_mut(account) {
            *a.cash_mut("") -= cost;
        }
        if let Some(a) = self.accounts.get_mut(&to) {
            a.reserved_requests = a.reserved_requests.saturating_add(weight);
        }
        CommandOutcome::Default
    }
}
