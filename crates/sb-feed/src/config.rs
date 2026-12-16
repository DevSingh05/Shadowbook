//! Feed configuration. Every tunable lives here, with the reasoning for its default.

use std::time::Duration;

/// Mainnet HTTP base URL.
pub const MAINNET_HTTP_URL: &str = "https://api.hyperliquid.xyz";
/// Mainnet websocket URL.
pub const MAINNET_WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
/// The generic User-Agent sent upstream. It names no user and no deployment.
pub const DEFAULT_USER_AGENT: &str = "sb-feed";

/// Settings of the frame-to-event core, shared by the live feed and replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreConfig {
    /// How long an event is held after its frame was received before it is released, so frames
    /// of the same coin that arrive slightly out of exchange-time order can be sorted (trades,
    /// then bbo, then book within one block time). This is the delay the feed adds on top of
    /// the ~0.3 s the public stream already lags. Frames of one block normally arrive within
    /// 0.2 ms of each other (`bbo` before `trades`), but the nine recordings in `fixtures/ws`
    /// (28 minutes) contain two network stalls that split a block's frames by 63 ms and 89 ms.
    /// 150 ms covers those with margin; a shorter hold trades ordering errors for latency.
    pub reorder_delay_ms: u64,
    /// Emit [`sb_core::MarketEvent::Clock`] when nothing was emitted for this long.
    pub clock_interval_ms: u64,
    /// Safety margin of the `Clock` time. No frame says "time passed and nothing happened", so
    /// a `Clock` is stamped `local time - largest recent lag - this margin`. If a frame older
    /// than an emitted `Clock` still arrives (a network stall longer than the margin), its
    /// events are re-stamped up to that `Clock` so time never runs backwards; a larger margin
    /// makes that rarer and timers later. The longest stall in the recordings added 550 ms.
    pub clock_margin_ms: u64,
    /// A subscribed coin with no frame on any channel for this long is declared stale and
    /// resubscribed. `activeAssetCtx` pushes about once a second even when unchanged, so a
    /// healthy coin is never silent this long.
    pub stale_after_ms: u64,
    /// A book resync that produced no snapshot after this long is requested again.
    pub resync_timeout_ms: u64,
    /// Trades kept per coin in the cache (the upstream snapshot holds 30).
    pub recent_trades: usize,
    /// Lag between exchange time and local receipt assumed before any frame has been seen.
    /// Only used to stamp `Clock` and `Meta` events while nothing is subscribed.
    pub assumed_lag_ms: u64,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            reorder_delay_ms: 150,
            clock_interval_ms: 200,
            clock_margin_ms: 600,
            stale_after_ms: 10_000,
            resync_timeout_ms: 5_000,
            recent_trades: 200,
            assumed_lag_ms: 500,
        }
    }
}

/// Settings of the live feed.
#[derive(Clone, Debug)]
pub struct FeedConfig {
    /// HTTP base URL; `/info` is appended.
    pub http_url: String,
    /// Websocket URL, including the `/ws` path.
    pub ws_url: String,
    /// User-Agent for HTTP and the websocket handshake.
    pub user_agent: String,
    /// Frame-to-event settings.
    pub core: CoreConfig,
    /// Interval between `{"method":"ping"}` frames. The server closes a connection 60 s after
    /// the last pong or streamed frame, so anything well under 60 s keeps it open.
    pub ping_interval: Duration,
    /// A ping not answered within this time means the connection is dead.
    pub pong_timeout: Duration,
    /// Limit on one HTTP request.
    pub http_timeout: Duration,
    /// Limit on the websocket handshake.
    pub connect_timeout: Duration,
    /// First reconnect delay; doubles on every failure up to `backoff_max`.
    pub backoff_min: Duration,
    /// Largest reconnect delay.
    pub backoff_max: Duration,
    /// How often the actor polls timers (event release, clock, stale check, ping).
    pub tick: Duration,
    /// Also subscribe to the default `l2Book` channel (a full snapshot every ~12 s) and use it
    /// to verify the diff-maintained book and refresh per-level order counts.
    pub verify_with_l2book: bool,
    /// Load `allPerpMetas` and emit `Meta`. Disable for tests without an HTTP upstream.
    pub load_meta: bool,
    /// How often meta is reloaded. A `Meta` event is emitted only when it changed.
    pub meta_refresh: Duration,
    /// Poll `fundingHistory` after each hour and emit `FundingSettlement`.
    pub poll_funding: bool,
    /// UNVERIFIED best guess: `fundingHistory` has no oracle price, so the feed uses the oracle
    /// price in the asset context it holds this long after the top of the hour (the stream runs
    /// ~0.3 s late and contexts push every ~1 s).
    pub funding_oracle_capture_delay: Duration,
    /// Wait after the hour before the first `fundingHistory` request.
    pub funding_poll_delay: Duration,
    /// Pause between `fundingHistory` requests (each costs 20 of the 1200 weight per minute
    /// that REST shares per IP).
    pub funding_request_spacing: Duration,
    /// How many times a coin's settlement is asked for before the hour is given up.
    pub funding_attempts: u32,
    /// Subscribe a coin that is not a known perp (not in the loaded meta, or meta unavailable)
    /// on a throwaway probe connection first, so that a bad name cannot drop the main one.
    pub probe_unknown_coins: bool,
    /// A connection that drops within this time of a subscribe for a coin that has never
    /// produced a book puts that coin on probation (see the crate docs on bad coins).
    pub suspect_window: Duration,
    /// Limit on one probe connection.
    pub probe_timeout: Duration,
    /// Pause between probe connections (upstream allows 30 new connections a minute).
    pub probe_spacing: Duration,
    /// Capacity of the event channel. The actor waits when it is full.
    pub event_buffer: usize,
    /// Keep a second, warm connection subscribed to the same coins. Duplicate events are
    /// dropped, and losing one connection produces no `Gap` while the other has the coin in
    /// sync. Doubles the websocket subscriptions used (mainnet allows 1000 per IP).
    pub standby: bool,
    /// Websocket URL of a node's `hyperliquid-dex/order_book_server`. When set, the market-data
    /// connection(s) go there and subscribe `l4Book` per coin, so the engine counts real queues
    /// (issue #48). That server has no asset contexts, so marks fall back to the mid. Probes and
    /// the other public channels keep using `ws_url`.
    pub order_level_url: Option<String>,
    /// When wall-clock time runs this far ahead of the monotonic clock between two turns of the
    /// actor's loop, the host was asleep (a laptop lid closed): the connection is dropped and
    /// every coin resynced, so the missed stretch is a `Gap` rather than silently skipped.
    pub suspend_gap: Duration,
    /// HIP-4 outcomes the caller still lists or holds shares of (a server restarted from a
    /// snapshot). Any of them missing from the first `outcomeMeta` settled while the caller was
    /// down, and its `OutcomeSettled` is emitted like one seen to vanish.
    pub known_outcomes: Vec<u64>,
}

impl Default for FeedConfig {
    fn default() -> Self {
        Self {
            http_url: MAINNET_HTTP_URL.to_string(),
            ws_url: MAINNET_WS_URL.to_string(),
            user_agent: DEFAULT_USER_AGENT.to_string(),
            core: CoreConfig::default(),
            ping_interval: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(10),
            http_timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(10),
            backoff_min: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
            tick: Duration::from_millis(10),
            verify_with_l2book: true,
            load_meta: true,
            meta_refresh: Duration::from_secs(300),
            poll_funding: true,
            funding_oracle_capture_delay: Duration::from_secs(1),
            funding_poll_delay: Duration::from_secs(3),
            funding_request_spacing: Duration::from_millis(1500),
            funding_attempts: 5,
            probe_unknown_coins: true,
            suspect_window: Duration::from_secs(3),
            suspend_gap: Duration::from_secs(2),
            probe_timeout: Duration::from_secs(5),
            probe_spacing: Duration::from_secs(2),
            event_buffer: 16_384,
            standby: false,
            order_level_url: None,
            known_outcomes: Vec::new(),
        }
    }
}
