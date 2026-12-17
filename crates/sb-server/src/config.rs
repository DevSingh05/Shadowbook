//! Server configuration. Every field has a default, so an empty TOML file is a valid config.

use std::net::SocketAddr;
use std::path::PathBuf;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Which chain an L1 signature is assumed to be for when neither candidate signer is known.
///
/// The official Python, Rust and Go SDKs sign as testnet (`"b"`) whenever their base URL is not
/// the mainnet URL; ccxt and nktkas keep signing as mainnet (`"a"`). See
/// `docs/spec/client-compat.md` blocker B1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultSource {
    /// `source: "a"`.
    Mainnet,
    /// `source: "b"`.
    Testnet,
}

/// How far the engine's exchange time trails the wall clock in live mode: the public feed runs
/// about 300 ms behind the block timestamps (`market-data-measurements.md` 3: `bbo` p50 315 ms;
/// 288 ms measured again for issue #14) and the feed holds every event 150 ms to put it in
/// exchange-time order. An order the bot sends now reaches the chain at a block time later than
/// anything the engine has seen by about this much plus the bot's one-way network time.
pub const FEED_OFFSET_MS: u64 = 450;

/// Where the bot would sit if it traded on mainnet. Each preset is `FEED_OFFSET_MS` plus a
/// one-way network time as the base, and a jitter that covers the wait for the next block
/// (blocks come every 60-80 ms, `market-data-measurements.md` 2) plus the network's spread.
/// `docs/configuration.md` has the derivation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LatencyProfile {
    /// A server next to the API in Tokyo: under a millisecond one way. Base 450, jitter 70.
    Colocated,
    /// A wired connection like the one measured for issue #14 (ping 155-170 ms round trip,
    /// so ~80 ms one way). Base 530, jitter 120.
    #[default]
    Default,
    /// A residential wifi link far from Tokyo: ~120 ms one way with a long tail. Base 570,
    /// jitter 220.
    HomeWifi,
}

impl LatencyProfile {
    /// The preset's numbers.
    pub fn latency(self) -> Latency {
        let (one_way, jitter_ms) = match self {
            Self::Colocated => (0, 70),
            Self::Default => (80, 120),
            Self::HomeWifi => (120, 220),
        };
        Latency {
            base_ms: FEED_OFFSET_MS + one_way,
            jitter_ms,
        }
    }
}

/// The latency model: a command lands `base_ms + jitter` after the latest exchange time the
/// engine has seen, with `jitter` in `[0, jitter_ms]` drawn from the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latency {
    /// Fixed part, ms.
    pub base_ms: u64,
    /// Largest jitter, ms.
    pub jitter_ms: u64,
}

impl Latency {
    /// No modelled latency (tests).
    pub const ZERO: Self = Self {
        base_ms: 0,
        jitter_ms: 0,
    };

    /// The delay of a request whose identity hashes to `seed`.
    pub fn delay_ms(&self, seed: &[u8]) -> u64 {
        if self.jitter_ms == 0 {
            return self.base_ms;
        }
        // FNV-1a, then the splitmix64 finalizer so nearby inputs spread over the range.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in seed {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        self.base_ms
            .saturating_add(h % self.jitter_ms.saturating_add(1))
    }
}

/// How a replay is paced.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayPace {
    /// As recorded (times `speed`).
    Recorded,
    /// As fast as the engine consumes it.
    Fast,
    /// Pause at each decision. A synchronous submission consumes only its modelled delay.
    Strategy,
}

/// Run against a recording instead of mainnet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayConfig {
    /// A directory made by `shadowbook record`, or one recording in the
    /// `fixtures/ws/*.all.jsonl` format.
    pub recording: PathBuf,
    /// Pacing.
    #[serde(default = "default_pace")]
    pub pace: ReplayPace,
    /// Playback rate for [`ReplayPace::Recorded`] (2.0 = twice as fast).
    #[serde(default = "one_f64")]
    pub speed: f64,
    /// Directory of captured `/info` responses (`<name>.request.json` / `<name>.response.json`)
    /// that stand in for upstream. Defaults to the `info` directory next to the recording's
    /// directory (`fixtures/ws/x.jsonl` -> `fixtures/info`).
    #[serde(default)]
    pub info_fixtures: Option<PathBuf>,
}

fn default_pace() -> ReplayPace {
    ReplayPace::Recorded
}

fn one_f64() -> f64 {
    1.0
}

/// Everything `shadowbook serve` can be told.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Address to listen on. Localhost by default.
    pub listen: SocketAddr,
    /// Upstream HTTP base URL (`/info` is appended).
    pub upstream_http: String,
    /// Upstream websocket URL, including `/ws`.
    pub upstream_ws: String,
    /// USDC balance of a newly created paper account.
    pub starting_balance: Decimal,
    /// Create and fund a paper account the first time an unknown address signs an action.
    pub auto_create: bool,
    /// Create and fund a paper account the first time a user-scoped `/info` request
    /// (`clearinghouseState`, `openOrders`, `userFills`, ...) or user websocket subscription
    /// names an address that is neither an account nor a registered agent. Bots such as nofx
    /// read their balance before they sign anything and refuse to start on zero (issue #34).
    pub fund_on_read: bool,
    /// Preset for the latency model: where the bot would run if it traded on mainnet
    /// ([`LatencyProfile`]). `latency_ms` and `latency_jitter_ms` override its two numbers.
    pub latency_profile: LatencyProfile,
    /// Modelled order latency: a command (order, cancel, modify, any signed action) lands at the
    /// feed's latest exchange time plus this many milliseconds plus its jitter, and the HTTP
    /// reply is sent once the feed has moved past that time. `None` takes the profile's value.
    pub latency_ms: Option<u64>,
    /// Largest extra delay added to `latency_ms`, uniform in `[0, latency_jitter_ms]` and drawn
    /// from a hash of the request itself (the signed action's hash), never from a clock, so the
    /// same request always gets the same delay. `None` takes the profile's value.
    pub latency_jitter_ms: Option<u64>,
    /// Enforce mainnet's address-based action limit (trading-rules 13.2): `10000 + floor(cumVlm)`
    /// requests, more for cancels, one request every 10 s once exhausted.
    pub address_rate_limit: bool,
    /// Refuse `createSubAccount` until the master traded mainnet's $100,000 (docs, Trading →
    /// Sub-accounts). Off by default: a fresh paper account has no volume.
    pub sub_account_volume_requirement: bool,
    /// Refuse `scheduleCancel` until the account traded mainnet's $1,000,000 (`Cannot set
    /// scheduled cancel time until enough volume traded`). Off by default: a fresh paper account
    /// has no volume.
    pub schedule_cancel_volume_requirement: bool,
    /// Charge mainnet's 10000 USDC `createVault` fee (vault leader docs). Off by default: a
    /// fresh paper account would spend most of its balance on it.
    pub vault_create_fee: bool,
    /// In a replay, settle hourly funding computed from the replayed book for hours the
    /// recording has no settlement for (trading-rules 8.1). On by default; live runs mirror
    /// mainnet's settlements and never compute their own.
    pub replay_funding: bool,
    /// Close a bankrupt account's positions against opposite paper accounts (ADL) instead of
    /// giving them to the liquidator vault. Off by default, as mainnet's vault takes them.
    pub auto_deleverage: bool,
    /// Share of unexplained level shrinkage assumed to be ahead of a resting paper order.
    pub cancel_share: Decimal,
    /// Fraction of each level unavailable to large takers in the optional stress model.
    pub impact_share: Decimal,
    /// Reject orders whose builder was not approved with `approveBuilderFee` (mainnet behaviour).
    /// Off by default because nofx, ccxt and Hummingbot attach a builder unasked.
    pub strict_builder: bool,
    /// The chain assumed for an L1 signature when neither candidate signer is known. It is also
    /// the network the mirror presents as: a user-signed action whose `hyperliquidChain` names
    /// the other one is refused, as Hyperliquid does.
    pub default_source: DefaultSource,
    /// Where engine snapshots are kept. `None` disables persistence.
    pub data_dir: Option<PathBuf>,
    /// Seconds between periodic snapshots.
    pub snapshot_interval_secs: u64,
    /// Record every run with the Flight Recorder when a directory for it is known
    /// ([`ServerConfig::recording_dir`]).
    pub record: bool,
    /// Where sessions are recorded. Defaults to `<data_dir>/recordings`; with neither set,
    /// nothing is recorded.
    pub record_dir: Option<PathBuf>,
    /// Start a new segment file of the recording past this many MiB.
    pub record_segment_mb: u64,
    /// Seconds of exchange time between recording checkpoints (what seeking starts from).
    pub record_checkpoint_secs: u64,
    /// Replay a recording instead of connecting to mainnet.
    pub replay: Option<ReplayConfig>,
    /// Inclusive exchange-time start of the replayed range of a recording directory (epoch ms).
    pub replay_from_ms: Option<u64>,
    /// Exclusive exchange-time end of that range (epoch ms).
    pub replay_to_ms: Option<u64>,
    /// A coin with no upstream frame for this long is stale: orders in it are refused.
    pub stale_after_ms: u64,
    /// Most coins subscribed upstream at once (each costs five of the 1000 websocket
    /// subscriptions mainnet allows per IP). Past it, orders in further coins are refused and
    /// their `l2Book` requests are proxied instead of served from the feed.
    pub max_coins: usize,
    /// Keep a second upstream websocket subscribed to the same coins, so losing one connection
    /// costs no gap. Doubles the subscriptions used per coin (5 becomes 10).
    pub feed_standby: bool,
    /// Websocket URL of a Hyperliquid node's `order_book_server`. When set, market data comes
    /// from its `l4Book` channel and the engine counts the real orders ahead of each paper order
    /// instead of estimating them (see docs/accuracy.md, "Order-level data").
    pub feed_order_level_url: Option<String>,
    /// How long a request waits for a coin's first book or for the engine's answer.
    pub request_timeout_ms: u64,
    /// Close a websocket this long after the last pong or streamed frame (mainnet: 60 s).
    pub ws_idle_timeout_ms: u64,
    /// Interval of `allMids` websocket pushes (mainnet: about 12 s).
    pub ws_all_mids_interval_ms: u64,
    /// Interval of the periodic user-state pushes (`clearinghouseState`, `openOrders`,
    /// `webData3`, `spotState`; mainnet: about 5 s).
    pub ws_user_state_interval_ms: u64,
    /// Drop the connection without a frame on a bad market subscription, as mainnet does. Off by
    /// default: Shadowbook sends an `error` frame instead, which is easier to debug.
    pub ws_drop_on_bad_subscription: bool,
    /// Liquidate accounts whose equity falls below maintenance margin on a mark update.
    pub liquidations: bool,
    /// New accounts start as unified accounts (`userAbstraction` = `"unifiedAccount"`): one USDC
    /// balance for spot and perps, reported in `spotClearinghouseState`.
    pub unified_accounts: bool,
    /// Position notional above which a liquidation closes 20% at a time (mainnet: 100000 USDC).
    pub liquidation_partial_threshold: Decimal,
    /// Apply mainnet's REST IP rate limit (1200 weight per minute per IP, answered with `429`
    /// and the body `null`).
    pub ip_rate_limit: bool,
    /// Token for the admin API (`Authorization: Bearer <token>`). Without one, only loopback
    /// callers may use it.
    pub admin_token: Option<String>,
    /// Fault injection: refused requests, lost replies, dropped websockets ([`crate::chaos`]).
    pub chaos: crate::chaos::ChaosSettings,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 3001)),
            upstream_http: sb_feed::config::MAINNET_HTTP_URL.to_string(),
            upstream_ws: sb_feed::config::MAINNET_WS_URL.to_string(),
            starting_balance: Decimal::from(10_000),
            auto_create: true,
            fund_on_read: true,
            latency_profile: LatencyProfile::Default,
            latency_ms: None,
            latency_jitter_ms: None,
            address_rate_limit: true,
            sub_account_volume_requirement: false,
            schedule_cancel_volume_requirement: false,
            replay_funding: true,
            auto_deleverage: false,
            vault_create_fee: false,
            cancel_share: Decimal::new(5, 1),
            impact_share: Decimal::ZERO,
            strict_builder: false,
            default_source: DefaultSource::Testnet,
            data_dir: None,
            snapshot_interval_secs: 60,
            record: true,
            record_dir: None,
            record_segment_mb: 256,
            record_checkpoint_secs: 60,
            replay: None,
            replay_from_ms: None,
            replay_to_ms: None,
            stale_after_ms: 10_000,
            max_coins: 50,
            feed_standby: true,
            feed_order_level_url: None,
            request_timeout_ms: 15_000,
            ws_idle_timeout_ms: 60_000,
            ws_all_mids_interval_ms: 12_000,
            ws_user_state_interval_ms: 5_000,
            ws_drop_on_bad_subscription: false,
            liquidations: true,
            unified_accounts: false,
            liquidation_partial_threshold: Decimal::from(100_000),
            ip_rate_limit: true,
            admin_token: None,
            chaos: crate::chaos::ChaosSettings::default(),
        }
    }
}

impl ServerConfig {
    /// The latency model in effect: the profile's numbers with the explicit overrides applied.
    pub fn latency(&self) -> Latency {
        let p = self.latency_profile.latency();
        Latency {
            base_ms: self.latency_ms.unwrap_or(p.base_ms),
            jitter_ms: self.latency_jitter_ms.unwrap_or(p.jitter_ms),
        }
    }

    /// The directory sessions are recorded in: `record_dir`, else `<data_dir>/recordings`;
    /// `None` when `record` is off or neither is set.
    pub fn recording_dir(&self) -> Option<PathBuf> {
        if !self.record {
            return None;
        }
        self.record_dir
            .clone()
            .or_else(|| self.data_dir.as_ref().map(|d| d.join("recordings")))
    }
}

impl ServerConfig {
    /// Whether the strategy owns exchange time.
    pub fn strategy_clock(&self) -> bool {
        self.replay
            .as_ref()
            .is_some_and(|r| r.pace == ReplayPace::Strategy)
    }
}
