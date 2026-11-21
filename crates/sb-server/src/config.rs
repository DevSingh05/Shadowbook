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

/// How a replay is paced.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayPace {
    /// As recorded (times `speed`).
    Recorded,
    /// As fast as the engine consumes it.
    Fast,
}

/// Run against a recording instead of mainnet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayConfig {
    /// A recording in the `fixtures/ws/*.all.jsonl` format.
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
    /// Modelled order latency: a command lands at the feed's latest exchange time plus this many
    /// milliseconds, and the HTTP reply is sent once the feed has moved past that time. 200 ms is
    /// roughly what a request to mainnet costs between arriving at an API server and being
    /// included in a block; the reply additionally waits for the public feed (about 0.3 s behind
    /// the chain plus the feed's 150 ms reorder hold).
    pub latency_ms: u64,
    /// Share of unexplained level shrinkage assumed to be ahead of a resting paper order.
    pub cancel_share: Decimal,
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
    /// A coin with no upstream frame for this long is stale: orders in it are refused.
    pub stale_after_ms: u64,
    /// Most coins subscribed upstream at once (each costs five of the 1000 websocket
    /// subscriptions mainnet allows per IP). Past it, orders in further coins are refused and
    /// their `l2Book` requests are proxied instead of served from the feed.
    pub max_coins: usize,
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
    /// Position notional above which a liquidation closes 20% at a time (mainnet: 100000 USDC).
    pub liquidation_partial_threshold: Decimal,
    /// Apply mainnet's REST IP rate limit (1200 weight per minute per IP, answered with `429`
    /// and the body `null`).
    pub ip_rate_limit: bool,
    /// Token for the admin API (`Authorization: Bearer <token>`). Without one, only loopback
    /// callers may use it.
    pub admin_token: Option<String>,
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
            latency_ms: 200,
            cancel_share: Decimal::new(5, 1),
            strict_builder: false,
            default_source: DefaultSource::Testnet,
            data_dir: None,
            snapshot_interval_secs: 60,
            record: true,
            record_dir: None,
            record_segment_mb: 256,
            record_checkpoint_secs: 60,
            replay: None,
            stale_after_ms: 10_000,
            max_coins: 50,
            request_timeout_ms: 15_000,
            ws_idle_timeout_ms: 60_000,
            ws_all_mids_interval_ms: 12_000,
            ws_user_state_interval_ms: 5_000,
            ws_drop_on_bad_subscription: false,
            liquidations: true,
            liquidation_partial_threshold: Decimal::from(100_000),
            ip_rate_limit: true,
            admin_token: None,
        }
    }
}

impl ServerConfig {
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
