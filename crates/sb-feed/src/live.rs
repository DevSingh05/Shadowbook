//! The live feed: one websocket connection to upstream, driven by a single actor task.
//!
//! # Bad coins
//!
//! Upstream answers a market subscription for an unknown coin by dropping the whole connection
//! without a frame (docs/spec/websocket.md 8.2). Three things keep one bad name from taking the
//! other coins down more than once:
//!
//! 1. A coin that is not a perp in the loaded meta is first subscribed alone on a throwaway
//!    *probe* connection. Only if that connection delivers a book does the coin join the main
//!    connection.
//! 2. If the main connection drops within [`FeedConfig::suspect_window`] of subscribing a coin
//!    that has never produced a book, that coin is taken off the main connection and probed.
//! 3. A coin whose probe is dropped is rejected: `subscribe` returns
//!    [`FeedError::Rejected`], a `Gap` naming the coin is emitted, and the name is quarantined
//!    so a later request is probed again instead of trusted.
//!
//! # Standby connection
//!
//! With [`FeedConfig::standby`] a second actor keeps its own connection subscribed to every coin
//! the primary has produced a book for (so a bad name never reaches it). Both streams go
//! through a merger that drops what was already sent: books and bbos not newer than the last one
//! of their coin, trades by id, unchanged asset contexts and clocks that do not advance time. A
//! `Gap` from one connection is held back while the other has the coin's book in sync, so losing
//! one connection costs the engine nothing; losing both produces the gap a single connection
//! would. Each connection writes to its own link of the [`MarketCache`], and reads take the
//! link whose book is in sync.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use sb_core::{AssetMeta, MarketEvent};
use sb_types::info::Meta;
use sb_types::ws::{ClientMessage, L2Data, ServerMessage, Subscription};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::cache::MarketCache;
use crate::config::FeedConfig;
use crate::core::{CoreStats, FeedCore, Signal};
use crate::error::FeedError;
use crate::fast::{FastCtxs, LatestFrame};
use crate::funding::{self, Settlement};
use crate::meta::assets_from_all_metas;
use crate::rest::RestClient;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Reply = oneshot::Sender<Result<(), FeedError>>;

/// Probe attempts that fail before the connection is even up, before the coin is rejected.
const MAX_PROBE_FAILURES: u32 = 3;

/// Wall-clock milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A snapshot of what the feed has done so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedStats {
    /// Counters of the frame-to-event core.
    pub core: CoreStats,
    /// Whether this connection is up (see [`FeedHandle::connected`] for either).
    pub connected: bool,
    /// Successful connects of the main connection.
    pub connects: u64,
    /// Times the main connection was lost.
    pub disconnects: u64,
    /// Connect attempts that failed.
    pub connect_failures: u64,
    /// Heartbeat pings sent.
    pub pings: u64,
    /// Pongs received.
    pub pongs: u64,
    /// Probe connections opened.
    pub probes: u64,
    /// Book or coin resubscriptions sent.
    pub resubscribes: u64,
    /// Coins upstream rejected, in order.
    pub rejected: Vec<String>,
    /// The most recent upstream `error` frame or connection error.
    pub last_error: Option<String>,
    /// The standby connection's own counters, when [`FeedConfig::standby`] is on.
    pub standby: Option<Box<FeedStats>>,
    /// Gaps one connection reported that were held back because the other had the coin in sync.
    pub suppressed_gaps: u64,
    /// Events dropped because the other connection had already delivered them.
    pub duplicates_dropped: u64,
    /// Times the host was found to have been asleep (see [`FeedConfig::suspend_gap`]).
    pub suspends: u64,
}

#[derive(Debug, Default)]
struct Shared {
    stats: Mutex<FeedStats>,
    subscribed: Arc<Mutex<BTreeSet<String>>>,
}

enum Cmd {
    Subscribe {
        coin: String,
        reply: Option<Reply>,
    },
    Unsubscribe {
        coin: String,
        reply: Reply,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    /// Test hook: pretend the host slept this long before the next turn.
    SimulateSuspend(u64),
}

enum ProbeOutcome {
    Accepted,
    Rejected(String),
    Failed(String),
}

enum Internal {
    Connected(Result<Box<Ws>, String>),
    Probe {
        coin: String,
        outcome: ProbeOutcome,
    },
    /// Every perp dex's `meta`, and `spotMeta` (`None` when only that request failed).
    Meta(Result<MetaRound, String>),
}

/// One metadata refresh: perp metas, `spotMeta`, `outcomeMeta`, and the outcomes that settled
/// since the previous refresh with their settle fractions.
type MetaRound = (
    Vec<Meta>,
    Option<sb_types::info::SpotMeta>,
    Option<serde_json::Value>,
    Vec<(u64, Decimal)>,
);

/// The second connection's command channel and counters.
#[derive(Debug, Clone)]
struct Standby {
    cmds: mpsc::UnboundedSender<Cmd>,
    shared: Arc<Shared>,
    merge: Arc<Mutex<MergeStats>>,
    merger: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

/// The handle the server holds: subscribe and unsubscribe coins, read the cache and stats.
#[derive(Debug, Clone)]
pub struct FeedHandle {
    cmds: mpsc::UnboundedSender<Cmd>,
    cache: MarketCache,
    rest: RestClient,
    shared: Arc<Shared>,
    fast: FastCtxs,
    all_dexs_ctxs: LatestFrame,
    standby: Option<Standby>,
}

impl FeedHandle {
    /// The `allDexsAssetCtxs` relay; call [`LatestFrame::start`] before reading it.
    pub fn all_dexs_asset_ctxs(&self) -> &LatestFrame {
        &self.all_dexs_ctxs
    }

    /// The `fastAssetCtxs` relay; call [`FastCtxs::start`] before reading it.
    pub fn fast_asset_ctxs(&self) -> &FastCtxs {
        &self.fast
    }

    /// Subscribes a coin and waits until its first book snapshot has arrived (the cache can
    /// then answer for it). Returns at once for a coin that is already live. Fails with
    /// [`FeedError::Rejected`] when upstream drops the subscription (unknown coin).
    ///
    /// While upstream is unreachable this waits; wrap it in a timeout if that matters.
    pub async fn subscribe(&self, coin: &str) -> Result<(), FeedError> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Subscribe {
                coin: coin.to_string(),
                reply: Some(reply),
            })
            .map_err(|_| FeedError::Closed)?;
        rx.await.map_err(|_| FeedError::Closed)?
    }

    /// Requests a subscription without waiting for it to become live.
    pub fn request_subscribe(&self, coin: &str) -> Result<(), FeedError> {
        self.cmds
            .send(Cmd::Subscribe {
                coin: coin.to_string(),
                reply: None,
            })
            .map_err(|_| FeedError::Closed)
    }

    /// Unsubscribes a coin and drops its cache entry. Unknown coins are a no-op.
    pub async fn unsubscribe(&self, coin: &str) -> Result<(), FeedError> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Unsubscribe {
                coin: coin.to_string(),
                reply,
            })
            .map_err(|_| FeedError::Closed)?;
        let primary = rx.await.map_err(|_| FeedError::Closed)?;
        if let Some(standby) = &self.standby {
            let (reply, rx) = oneshot::channel();
            let cmd = Cmd::Unsubscribe {
                coin: coin.to_string(),
                reply,
            };
            if standby.cmds.send(cmd).is_ok() {
                let _ = rx.await;
            }
        }
        primary
    }

    /// Coins currently requested (live, connecting or being probed).
    pub fn subscribed(&self) -> Vec<String> {
        self.shared
            .subscribed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// The cache of latest upstream state.
    pub fn cache(&self) -> &MarketCache {
        &self.cache
    }

    /// The read-only `/info` client pointed at the same upstream.
    pub fn rest(&self) -> &RestClient {
        &self.rest
    }

    /// Whether any upstream connection is up: the primary, or the standby when there is one.
    pub fn connected(&self) -> bool {
        let up = |shared: &Shared| {
            shared
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .connected
        };
        up(&self.shared) || self.standby.as_ref().is_some_and(|s| up(&s.shared))
    }

    /// Counters and connection state of the primary connection, with the standby's counters
    /// in [`FeedStats::standby`] when there is one.
    pub fn stats(&self) -> FeedStats {
        let mut stats = self
            .shared
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(standby) = &self.standby {
            let other = standby
                .shared
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let merge = standby
                .merge
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            stats.suppressed_gaps = merge.suppressed_gaps;
            stats.duplicates_dropped = merge.duplicates_dropped;
            stats.core.gaps = merge.gaps;
            stats.standby = Some(Box::new(other));
        }
        stats
    }

    /// Test hook: makes every connection behave as if the host had just slept `ms`
    /// milliseconds (see [`FeedConfig::suspend_gap`]).
    #[doc(hidden)]
    pub fn simulate_suspend(&self, ms: u64) {
        let _ = self.cmds.send(Cmd::SimulateSuspend(ms));
        if let Some(standby) = &self.standby {
            let _ = standby.cmds.send(Cmd::SimulateSuspend(ms));
        }
    }

    /// Stops the feed. Queued events are flushed to the stream first.
    pub async fn shutdown(&self) {
        let mut senders = vec![&self.cmds];
        senders.extend(self.standby.as_ref().map(|s| &s.cmds));
        for cmds in senders {
            let (reply, rx) = oneshot::channel();
            if cmds.send(Cmd::Shutdown { reply }).is_ok() {
                let _ = rx.await;
            }
        }
        if let Some(standby) = &self.standby
            && let Some(merger) = standby.merger.lock().await.take()
        {
            let _ = merger.await;
        }
    }
}

/// The live feed.
pub struct Feed;

impl Feed {
    /// Starts the feed on the current tokio runtime. Returns the handle and the event stream.
    /// Nothing is subscribed until [`FeedHandle::subscribe`] is called. The feed stops when
    /// [`FeedHandle::shutdown`] is called, every handle is dropped, or the stream is dropped.
    pub fn spawn(cfg: FeedConfig) -> Result<(FeedHandle, mpsc::Receiver<MarketEvent>), FeedError> {
        let rest = RestClient::new(&cfg.http_url, &cfg.user_agent, cfg.http_timeout)?;
        let cache = MarketCache::new();
        let shared = Arc::new(Shared::default());
        let (cmd_tx, events) = start_actor(cfg.clone(), &rest, cache.clone(), shared.clone());
        let fast = FastCtxs::new(&cfg.ws_url, &cfg.user_agent, cfg.connect_timeout);
        let all_dexs_ctxs = LatestFrame::new(
            &cfg.ws_url,
            &cfg.user_agent,
            cfg.connect_timeout,
            Subscription::AllDexsAssetCtxs,
        );
        let (standby, events) = if cfg.standby {
            // The standby needs neither meta nor funding (the primary emits both) and only ever
            // gets coins the primary has already proven good, so it never probes.
            let standby_cfg = FeedConfig {
                load_meta: false,
                poll_funding: false,
                probe_unknown_coins: false,
                ..cfg.clone()
            };
            let standby_shared = Arc::new(Shared::default());
            let (standby_cmds, standby_events) = start_actor(
                standby_cfg,
                &rest,
                cache.with_link(1),
                standby_shared.clone(),
            );
            let (out_tx, out_rx) = mpsc::channel(cfg.event_buffer.max(1));
            let merge = Arc::new(Mutex::new(MergeStats::default()));
            let merger = tokio::spawn(run_merger(
                [events, standby_events],
                out_tx,
                standby_cmds.clone(),
                [shared.subscribed.clone(), standby_shared.subscribed.clone()],
                merge.clone(),
            ));
            let standby = Standby {
                cmds: standby_cmds,
                shared: standby_shared,
                merge,
                merger: Arc::new(tokio::sync::Mutex::new(Some(merger))),
            };
            (Some(standby), out_rx)
        } else {
            (None, events)
        };
        Ok((
            FeedHandle {
                cmds: cmd_tx,
                cache,
                rest,
                shared,
                fast,
                all_dexs_ctxs,
                standby,
            },
            events,
        ))
    }
}

/// Starts one connection's actor (and, as its config asks, the meta and funding pollers).
fn start_actor(
    cfg: FeedConfig,
    rest: &RestClient,
    cache: MarketCache,
    shared: Arc<Shared>,
) -> (mpsc::UnboundedSender<Cmd>, mpsc::Receiver<MarketEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (int_tx, int_rx) = mpsc::unbounded_channel();
    let (fund_tx, fund_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::channel(cfg.event_buffer.max(1));

    if cfg.load_meta {
        tokio::spawn(meta_task(
            rest.clone(),
            cfg.meta_refresh,
            cfg.known_outcomes.iter().copied().collect(),
            int_tx.clone(),
        ));
    }
    if cfg.poll_funding {
        tokio::spawn(funding::run(
            cfg.clone(),
            rest.clone(),
            cache.clone(),
            shared.subscribed.clone(),
            fund_tx,
        ));
    }
    let actor = Actor::new(
        cfg, cache, shared, event_tx, cmd_rx, int_tx, int_rx, fund_rx,
    );
    tokio::spawn(actor.run());
    (cmd_tx, event_rx)
}

impl Actor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: FeedConfig,
        cache: MarketCache,
        shared: Arc<Shared>,
        event_tx: mpsc::Sender<MarketEvent>,
        cmd_rx: mpsc::UnboundedReceiver<Cmd>,
        int_tx: mpsc::UnboundedSender<Internal>,
        int_rx: mpsc::UnboundedReceiver<Internal>,
        fund_rx: mpsc::UnboundedReceiver<Settlement>,
    ) -> Actor {
        let now = Instant::now();
        Actor {
            core: FeedCore::tracked_only(cfg.core.clone(), cache.clone()),
            meta: if cfg.load_meta {
                MetaState::Pending
            } else {
                MetaState::Unavailable
            },
            backoff: cfg.backoff_min,
            cfg,
            events: event_tx,
            cmds: cmd_rx,
            int_tx,
            int_rx,
            funding: fund_rx,
            coins: BTreeMap::new(),
            conn: None,
            connecting: false,
            next_connect: now,
            next_ping: now,
            awaiting_pong: None,
            probe_queue: VecDeque::new(),
            probe_running: false,
            next_probe: now,
            quarantine: HashSet::new(),
            last_assets: Vec::new(),
            shared,
            stopping: false,
            last_turn: (now, now_ms()),
            injected_sleep_ms: 0,
        }
    }
}

// --------------------------------------------------------------------------------------------
// Merging two connections
// --------------------------------------------------------------------------------------------

/// Counters of the merger.
#[derive(Debug, Clone, Default)]
struct MergeStats {
    suppressed_gaps: u64,
    duplicates_dropped: u64,
    /// `Gap` events that reached the engine.
    gaps: u64,
}

/// Trade ids remembered per coin by the merger.
const MERGE_SEEN_TRADES: usize = 4096;
/// How long a trade from a connection that has not yet met the merged trade stream waits for
/// the other connection to deliver it too (see [`MergeCoin::trades_joined`]).
const MERGE_TRADE_HOLD: Duration = Duration::from_secs(1);

type CtxKey = (Decimal, Decimal, Option<Decimal>, Decimal, Decimal);

#[derive(Default)]
struct MergeCoin {
    /// Time of the coin's last forwarded event.
    w: u64,
    book: Option<u64>,
    bbo: Option<u64>,
    /// Times of the last order-level snapshot and diff batch forwarded.
    order_book: Option<u64>,
    /// Time of the newest order diffs passed on, and the first oid of each event at that time
    /// (a block can yield two: its cancels, then the rest).
    order_diffs: Option<(u64, Vec<u64>)>,
    ctx: Option<CtxKey>,
    tids: HashSet<u64>,
    tid_order: VecDeque<u64>,
    /// Per connection: its book of the coin is in sync (a `Book` came after its last gap).
    synced: [bool; 2],
    /// Per connection: its trades of the coin are known to follow on from the merged stream.
    ///
    /// A connection that subscribes a coin caches the on-subscribe trades snapshot without
    /// replaying it, so its stream starts after trades the other connection may not have
    /// passed on yet. Forwarding its first trades at once could put a trade ahead of an older
    /// one (trade ids are hashes, so the merger cannot sort them). Until it delivers a trade
    /// that was already forwarded, its new trades are held while the other connection is
    /// joined, and go out when the other delivers them too, when the other loses its
    /// connection, or after [`MERGE_TRADE_HOLD`].
    trades_joined: [bool; 2],
    /// Per connection: trades held while it is not joined, with the time each is released.
    held: [VecDeque<(Instant, MarketEvent)>; 2],
}

/// Turns two connections' event streams into one, as if from a single connection that never
/// dropped while the other was in sync. Pure, so its rules are easy to follow; see the module
/// docs.
#[derive(Default)]
struct Merger {
    coins: BTreeMap<String, MergeCoin>,
    /// Latest time forwarded.
    last: u64,
    stats: MergeStats,
}

impl Merger {
    fn on_event(&mut self, lane: usize, now: Instant, event: MarketEvent) -> Vec<MarketEvent> {
        let mut out = match &event {
            MarketEvent::Trade { .. } => return self.on_trade(lane, now, event),
            MarketEvent::Gap { coin, .. } => self.leave_trades(lane, coin.clone()),
            _ => Vec::new(),
        };
        out.extend(self.on_state(lane, event));
        out
    }

    /// A connection's trade: forwarded once, by whichever connection delivers it first, unless
    /// that connection has not joined the merged trade stream yet (see
    /// [`MergeCoin::trades_joined`]).
    fn on_trade(&mut self, lane: usize, now: Instant, event: MarketEvent) -> Vec<MarketEvent> {
        let MarketEvent::Trade { coin, tid, .. } = &event else {
            return Vec::new();
        };
        let (coin, tid, other) = (coin.clone(), *tid, 1 - lane);
        let m = self.coins.entry(coin.clone()).or_default();
        if m.tids.contains(&tid) {
            // Already forwarded: from here on this connection's trades follow the merged ones.
            m.trades_joined[lane] = true;
            self.stats.duplicates_dropped += 1;
            // Trades it held before this one were never delivered by the other connection:
            // late, but a trade is never dropped.
            return self.release_held(lane, &coin);
        }
        if m.trades_joined[lane] || !m.trades_joined[other] {
            m.trades_joined[lane] = true;
            let mut out: Vec<MarketEvent> = self.accept_trade(event).into_iter().collect();
            // The other connection held this one too: it has caught up with the merged stream,
            // and what it held after this trade comes next.
            if self.coins.get(&coin).is_some_and(|m| {
                m.held[other]
                    .iter()
                    .any(|(_, e)| matches!(e, MarketEvent::Trade { tid: t, .. } if *t == tid))
            }) {
                out.extend(self.release_held(other, &coin));
            }
            return out;
        }
        m.held[lane].push_back((now + MERGE_TRADE_HOLD, event));
        Vec::new()
    }

    /// Forwards a trade not forwarded before, never earlier in time than the coin's last event.
    fn accept_trade(&mut self, mut event: MarketEvent) -> Option<MarketEvent> {
        let MarketEvent::Trade {
            coin, time_ms, tid, ..
        } = &mut event
        else {
            return None;
        };
        let m = self.coins.entry(coin.clone()).or_default();
        if !m.tids.insert(*tid) {
            self.stats.duplicates_dropped += 1;
            return None;
        }
        m.tid_order.push_back(*tid);
        if m.tid_order.len() > MERGE_SEEN_TRADES
            && let Some(old) = m.tid_order.pop_front()
        {
            m.tids.remove(&old);
        }
        *time_ms = (*time_ms).max(m.w);
        m.w = *time_ms;
        self.last = self.last.max(*time_ms);
        Some(event)
    }

    /// Forwards, in order, the trades a connection held, which joins it to the merged stream.
    fn release_held(&mut self, lane: usize, coin: &str) -> Vec<MarketEvent> {
        let Some(m) = self.coins.get_mut(coin) else {
            return Vec::new();
        };
        m.trades_joined[lane] = true;
        let held = std::mem::take(&mut m.held[lane]);
        held.into_iter()
            .filter_map(|(_, e)| self.accept_trade(e))
            .collect()
    }

    /// A connection reported a gap (for one coin, or all with `None`): its trades no longer
    /// follow on from the merged stream, and the other connection's held trades go out now.
    fn leave_trades(&mut self, lane: usize, coin: Option<String>) -> Vec<MarketEvent> {
        let coins: Vec<String> = match coin {
            Some(c) => vec![c],
            None => self.coins.keys().cloned().collect(),
        };
        let mut out = Vec::new();
        for coin in coins {
            let m = self.coins.entry(coin.clone()).or_default();
            m.trades_joined[lane] = false;
            if !m.held[1 - lane].is_empty() {
                out.extend(self.release_held(1 - lane, &coin));
            }
        }
        out
    }

    /// The connection is subscribing the coin afresh: its trades start after a snapshot it
    /// does not replay, so it has to join the merged stream again.
    fn rejoin_trades(&mut self, lane: usize, coin: &str) {
        let m = self.coins.entry(coin.to_string()).or_default();
        m.trades_joined[lane] = false;
        m.held[lane].clear();
    }

    /// Releases the held trades whose wait is over.
    fn poll(&mut self, now: Instant) -> Vec<MarketEvent> {
        let due: Vec<(usize, String)> = self
            .coins
            .iter()
            .flat_map(|(c, m)| {
                (0..2)
                    .filter(|&l| m.held[l].front().is_some_and(|(t, _)| *t <= now))
                    .map(move |l| (l, c.clone()))
            })
            .collect();
        due.into_iter()
            .flat_map(|(lane, coin)| self.release_held(lane, &coin))
            .collect()
    }

    /// When [`Merger::poll`] next has something to release.
    fn next_release(&self) -> Option<Instant> {
        self.coins
            .values()
            .flat_map(|m| m.held.iter().filter_map(|h| h.front().map(|(t, _)| *t)))
            .min()
    }

    fn on_state(&mut self, lane: usize, mut event: MarketEvent) -> Vec<MarketEvent> {
        let other = 1 - lane;
        let keep = match &mut event {
            MarketEvent::Book { coin, time_ms, .. } => {
                let m = self.coins.entry(coin.clone()).or_default();
                m.synced[lane] = true;
                let fresh = *time_ms >= m.w && m.book.is_none_or(|t| *time_ms > t);
                if fresh {
                    m.book = Some(*time_ms);
                    m.w = *time_ms;
                }
                fresh
            }
            MarketEvent::OrderBook { coin, time_ms, .. } => {
                let m = self.coins.entry(coin.clone()).or_default();
                let fresh = *time_ms >= m.w && m.order_book.is_none_or(|t| *time_ms > t);
                if fresh {
                    m.order_book = Some(*time_ms);
                    m.w = *time_ms;
                }
                fresh
            }
            MarketEvent::OrderDiffs {
                coin,
                time_ms,
                diffs,
            } => {
                let m = self.coins.entry(coin.clone()).or_default();
                let key = diffs.first().map_or(0, |d| d.oid);
                let fresh = *time_ms >= m.w
                    && m.order_diffs.as_ref().is_none_or(|(t, seen)| {
                        *time_ms > *t || (*time_ms == *t && !seen.contains(&key))
                    });
                if fresh {
                    match m.order_diffs.as_mut() {
                        Some((t, seen)) if *t == *time_ms => seen.push(key),
                        _ => m.order_diffs = Some((*time_ms, vec![key])),
                    }
                    m.w = *time_ms;
                }
                fresh
            }
            MarketEvent::Bbo { coin, time_ms, .. } => {
                let m = self.coins.entry(coin.clone()).or_default();
                let fresh = *time_ms >= m.w && m.bbo.is_none_or(|t| *time_ms > t);
                if fresh {
                    m.bbo = Some(*time_ms);
                    m.w = *time_ms;
                }
                fresh
            }
            MarketEvent::Trade { .. } => unreachable!("trades are merged by on_trade"),
            MarketEvent::AssetCtx {
                coin,
                time_ms,
                mark_px,
                oracle_px,
                mid_px,
                funding,
                open_interest,
            } => {
                let m = self.coins.entry(coin.clone()).or_default();
                let key = (*mark_px, *oracle_px, *mid_px, *funding, *open_interest);
                let fresh = m.ctx != Some(key);
                if fresh {
                    m.ctx = Some(key);
                    *time_ms = (*time_ms).max(m.w);
                    m.w = *time_ms;
                }
                fresh
            }
            MarketEvent::FundingSettlement { coin, time_ms, .. } => {
                let m = self.coins.entry(coin.clone()).or_default();
                *time_ms = (*time_ms).max(m.w);
                m.w = *time_ms;
                true
            }
            MarketEvent::Gap {
                coin: Some(coin),
                time_ms,
                ..
            } => {
                let m = self.coins.entry(coin.clone()).or_default();
                m.synced[lane] = false;
                if m.synced[other] {
                    self.stats.suppressed_gaps += 1;
                    return Vec::new();
                }
                *time_ms = (*time_ms).max(m.w);
                m.w = *time_ms;
                true
            }
            MarketEvent::Gap {
                coin: None,
                time_ms,
                reason,
            } => {
                for m in self.coins.values_mut() {
                    m.synced[lane] = false;
                }
                let uncovered: Vec<String> = self
                    .coins
                    .iter()
                    .filter(|(_, m)| !m.synced[other])
                    .map(|(c, _)| c.clone())
                    .collect();
                if uncovered.is_empty() && !self.coins.is_empty() {
                    self.stats.suppressed_gaps += 1;
                    return Vec::new();
                }
                if uncovered.len() < self.coins.len() {
                    // The other connection still feeds some coins: only the rest lose data.
                    let (time, reason) = (*time_ms, reason.clone());
                    return uncovered
                        .into_iter()
                        .map(|coin| {
                            let m = self.coins.entry(coin.clone()).or_default();
                            m.w = m.w.max(time);
                            self.last = self.last.max(m.w);
                            self.stats.gaps += 1;
                            MarketEvent::Gap {
                                coin: Some(coin),
                                time_ms: m.w,
                                reason: reason.clone(),
                            }
                        })
                        .collect();
                }
                *time_ms = (*time_ms).max(self.last);
                true
            }
            MarketEvent::Clock { time_ms } => *time_ms > self.last,
            MarketEvent::Meta { .. } | MarketEvent::OutcomeSettled { .. } => true,
        };
        if !keep {
            self.stats.duplicates_dropped += 1;
            return Vec::new();
        }
        if matches!(event, MarketEvent::Gap { .. }) {
            self.stats.gaps += 1;
        }
        self.last = self.last.max(event.time_ms());
        vec![event]
    }
}

async fn run_merger(
    lanes: [mpsc::Receiver<MarketEvent>; 2],
    out: mpsc::Sender<MarketEvent>,
    standby: mpsc::UnboundedSender<Cmd>,
    subscribed: [Arc<Mutex<BTreeSet<String>>>; 2],
    stats: Arc<Mutex<MergeStats>>,
) {
    let [mut a, mut b] = lanes;
    let (mut a_open, mut b_open) = (true, true);
    let mut merger = Merger::default();
    let has = |i: usize, coin: &str| {
        subscribed[i]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(coin)
    };
    while a_open || b_open {
        let release = merger.next_release();
        let (lane, event) = tokio::select! {
            e = a.recv(), if a_open => match e {
                Some(e) => (0, e),
                None => { a_open = false; continue; }
            },
            e = b.recv(), if b_open => match e {
                Some(e) => (1, e),
                None => { b_open = false; continue; }
            },
            _ = tokio::time::sleep_until(release.unwrap_or_else(Instant::now)), if release.is_some() => {
                let forward = merger.poll(Instant::now());
                *stats.lock().unwrap_or_else(|e| e.into_inner()) = merger.stats.clone();
                for e in forward {
                    if out.send(e).await.is_err() {
                        return;
                    }
                }
                continue;
            }
        };
        // The standby follows the coins the primary has shown upstream accepts.
        if lane == 0
            && let MarketEvent::Book { coin, .. } = &event
            && has(0, coin)
            && !has(1, coin)
        {
            merger.rejoin_trades(1, coin);
            let _ = standby.send(Cmd::Subscribe {
                coin: coin.clone(),
                reply: None,
            });
        }
        let forward = merger.on_event(lane, Instant::now(), event);
        *stats.lock().unwrap_or_else(|e| e.into_inner()) = merger.stats.clone();
        for e in forward {
            if out.send(e).await.is_err() {
                return; // nobody is listening; dropping the inputs stops both actors
            }
        }
    }
}

async fn meta_task(
    rest: RestClient,
    refresh: Duration,
    seed: BTreeSet<u64>,
    out: mpsc::UnboundedSender<Internal>,
) {
    // Outcomes seen in the last `outcomeMeta` (at first: the caller's seed): one that
    // disappears has settled. It stays in `unsettled` until `settledOutcome` answers with the
    // fraction, so a failed or early lookup is asked again next round instead of lost.
    let mut known: BTreeSet<u64> = seed;
    let mut unsettled: BTreeSet<u64> = BTreeSet::new();
    loop {
        let result = match rest.all_perp_metas().await {
            Ok(metas) => {
                // Spot pairs are tradable too; a failed `spotMeta` must not hide the perps.
                let spot = match rest.spot_meta().await {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::warn!(error = %e, "spotMeta load failed; spot pairs are not tradable");
                        None
                    }
                };
                // HIP-4 outcomes trade like spot tokens against USDC; optional as well.
                let outcomes = match rest.outcome_meta().await {
                    Ok(o) => Some(o),
                    Err(e) => {
                        tracing::warn!(error = %e, "outcomeMeta load failed; outcomes are not tradable");
                        None
                    }
                };
                let mut settled = Vec::new();
                if let Some(o) = &outcomes {
                    let now: BTreeSet<u64> = o["outcomes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|x| x["outcome"].as_u64())
                        .collect();
                    unsettled.extend(known.difference(&now).copied());
                    // One listed again (a stale snapshot seed) is not settled.
                    unsettled.retain(|o| !now.contains(o));
                    for gone in unsettled.clone() {
                        match rest.settled_outcome(gone).await {
                            Ok(Some(f)) => {
                                settled.push((gone, f));
                                unsettled.remove(&gone);
                            }
                            Ok(None) => {
                                tracing::debug!(outcome = gone, "outcome gone, no settlement yet")
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, outcome = gone, "settledOutcome failed")
                            }
                        }
                    }
                    known = now;
                }
                Ok((metas, spot, outcomes, settled))
            }
            Err(e) => Err(e.to_string()),
        };
        let wait = if result.is_ok() {
            refresh
        } else {
            refresh.min(Duration::from_secs(30))
        };
        if out.send(Internal::Meta(result)).is_err() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = out.closed() => return,
        }
    }
}

/// Opens a websocket to `url` with this User-Agent (shared with [`crate::fast`]).
pub(crate) async fn connect_ws(url: &str, user_agent: &str, limit: Duration) -> Result<Ws, String> {
    connect(url, user_agent, limit).await
}

async fn connect(url: &str, user_agent: &str, limit: Duration) -> Result<Ws, String> {
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    if let Ok(value) = HeaderValue::from_str(user_agent) {
        request.headers_mut().insert("User-Agent", value);
    }
    match tokio::time::timeout(limit, tokio_tungstenite::connect_async(request)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("connect timed out".to_string()),
    }
}

/// A subscription the feed sends: one of Hyperliquid's, or `l4Book`, which only a node's
/// `order_book_server` serves (and which the paper exchange's own API must not accept, so it is
/// not a [`Subscription`]).
enum Sub {
    Api(Subscription),
    L4Book(String),
}

impl From<Subscription> for Sub {
    fn from(s: Subscription) -> Self {
        Sub::Api(s)
    }
}

fn sub_text(method: &str, sub: Sub) -> String {
    match sub {
        Sub::Api(sub) => serde_json::to_string(&match method {
            "subscribe" => ClientMessage::Subscribe { subscription: sub },
            _ => ClientMessage::Unsubscribe { subscription: sub },
        })
        .unwrap_or_default(),
        Sub::L4Book(coin) => serde_json::json!({
            "method": method,
            "subscription": {"type": "l4Book", "coin": coin},
        })
        .to_string(),
    }
}

fn subscribe_text(sub: impl Into<Sub>) -> String {
    sub_text("subscribe", sub.into())
}

fn unsubscribe_text(sub: impl Into<Sub>) -> String {
    sub_text("unsubscribe", sub.into())
}

fn l2_sub(coin: &str) -> Subscription {
    Subscription::L2 {
        c: coin.to_string(),
        s: None,
        m: None,
    }
}

/// Subscribes `coin`'s `l2` channel alone on a fresh connection and reports whether a book
/// arrived or the server hung up.
async fn probe(cfg: &FeedConfig, coin: &str) -> ProbeOutcome {
    let mut ws = match connect(&cfg.ws_url, &cfg.user_agent, cfg.connect_timeout).await {
        Ok(ws) => ws,
        Err(e) => return ProbeOutcome::Failed(e),
    };
    if let Err(e) = ws.send(Message::text(subscribe_text(l2_sub(coin)))).await {
        return ProbeOutcome::Failed(e.to_string());
    }
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<ServerMessage>(text.as_str()) {
                        Ok(ServerMessage::L2(L2Data::Snapshot(book))) if book.coin == coin => {
                            return ProbeOutcome::Accepted;
                        }
                        Ok(ServerMessage::Error(e)) => {
                            return ProbeOutcome::Rejected(format!("upstream error: {e}"));
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return ProbeOutcome::Rejected("upstream dropped the connection".to_string());
                }
                Some(Err(e)) => {
                    return ProbeOutcome::Rejected(format!("upstream dropped the connection: {e}"));
                }
                Some(Ok(_)) => {}
            }
        }
    };
    let outcome = match tokio::time::timeout(cfg.probe_timeout, wait).await {
        Ok(outcome) => outcome,
        Err(_) => ProbeOutcome::Failed("no book within the probe timeout".to_string()),
    };
    let _ = ws.close(None).await;
    outcome
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetaState {
    /// The first load has not finished.
    Pending,
    Loaded,
    /// Loading is disabled or the first load failed.
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the first meta load to decide whether the coin is known.
    AwaitingMeta,
    /// Queued for, or on, a probe connection.
    Probing,
    /// Subscribed on the main connection (or will be when it is up).
    Active,
}

struct Entry {
    phase: Phase,
    /// A book snapshot arrived on the current connection.
    confirmed: bool,
    ever_confirmed: bool,
    sent_at: Option<Instant>,
    waiters: Vec<Reply>,
    probe_failures: u32,
}

struct Actor {
    cfg: FeedConfig,
    core: FeedCore,
    events: mpsc::Sender<MarketEvent>,
    cmds: mpsc::UnboundedReceiver<Cmd>,
    int_tx: mpsc::UnboundedSender<Internal>,
    int_rx: mpsc::UnboundedReceiver<Internal>,
    funding: mpsc::UnboundedReceiver<Settlement>,
    coins: BTreeMap<String, Entry>,
    conn: Option<Box<Ws>>,
    connecting: bool,
    next_connect: Instant,
    backoff: Duration,
    next_ping: Instant,
    awaiting_pong: Option<Instant>,
    meta: MetaState,
    probe_queue: VecDeque<String>,
    probe_running: bool,
    next_probe: Instant,
    quarantine: HashSet<String>,
    last_assets: Vec<AssetMeta>,
    shared: Arc<Shared>,
    stopping: bool,
    /// Monotonic and wall-clock time at the end of the last loop turn.
    last_turn: (Instant, u64),
    /// Extra sleep injected by [`Internal::SimulateSuspend`].
    injected_sleep_ms: u64,
}

async fn next_frame(
    conn: &mut Option<Box<Ws>>,
) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    match conn {
        Some(ws) => ws.next().await,
        None => std::future::pending().await,
    }
}

async fn next_settlement(rx: &mut mpsc::UnboundedReceiver<Settlement>) -> Settlement {
    match rx.recv().await {
        Some(s) => s,
        None => std::future::pending().await, // funding polling is disabled
    }
}

impl Actor {
    async fn run(mut self) {
        let mut tick = tokio::time::interval(self.cfg.tick.max(Duration::from_millis(1)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut done = None;
        while !self.stopping {
            tokio::select! {
                frame = next_frame(&mut self.conn) => {
                    // A frame read right after the host wakes belongs to a stream that missed
                    // everything while it slept: drop it with the connection.
                    if !self.check_suspend().await {
                        self.on_ws(frame).await;
                    }
                }
                cmd = self.cmds.recv() => match cmd {
                    Some(Cmd::Subscribe { coin, reply }) => self.on_subscribe(coin, reply).await,
                    Some(Cmd::Unsubscribe { coin, reply }) => {
                        self.on_unsubscribe(&coin).await;
                        let _ = reply.send(Ok(()));
                    }
                    Some(Cmd::SimulateSuspend(ms)) => self.injected_sleep_ms += ms,
                    Some(Cmd::Shutdown { reply }) => {
                        done = Some(reply);
                        self.stopping = true;
                    }
                    None => self.stopping = true,
                },
                Some(internal) = self.int_rx.recv() => self.on_internal(internal).await,
                s = next_settlement(&mut self.funding) => {
                    if self.coins.contains_key(&s.coin) {
                        self.core.on_funding(now_ms(), &s.coin, s.time_ms, s.rate, s.oracle_px);
                    }
                }
                _ = tick.tick() => {
                    self.check_suspend().await;
                    self.on_tick().await;
                }
            }
        }
        if let Some(mut ws) = self.conn.take() {
            let _ = ws.close(None).await;
        }
        let rest = self.core.flush();
        self.emit(rest).await;
        self.publish_stats();
        for (coin, entry) in std::mem::take(&mut self.coins) {
            for w in entry.waiters {
                let _ = w.send(Err(FeedError::Cancelled(coin.clone())));
            }
        }
        if let Some(reply) = done {
            let _ = reply.send(());
        }
    }

    async fn emit(&mut self, events: Vec<MarketEvent>) {
        for e in events {
            if self.events.send(e).await.is_err() {
                self.stopping = true; // nobody is listening any more
                return;
            }
        }
    }

    fn publish_stats(&self) {
        let mut s = self.shared.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.core = self.core.stats().clone();
        s.connected = self.conn.is_some();
    }

    fn stat(&self, f: impl FnOnce(&mut FeedStats)) {
        f(&mut self.shared.stats.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn subscriptions(&self, coin: &str) -> Vec<Sub> {
        let coin = coin.to_string();
        if self.cfg.order_level_url.is_some() {
            // The order-level book carries the trades and the aggregate book too.
            return vec![Sub::L4Book(coin)];
        }
        let mut subs = vec![
            l2_sub(&coin).into(),
            Subscription::Trades { coin: coin.clone() }.into(),
            Subscription::Bbo { coin: coin.clone() }.into(),
            Subscription::ActiveAssetCtx { coin: coin.clone() }.into(),
        ];
        if self.cfg.verify_with_l2book {
            subs.push(
                Subscription::L2Book {
                    coin,
                    n_sig_figs: None,
                    mantissa: None,
                    fast: false,
                }
                .into(),
            );
        }
        subs
    }

    /// The subscription that delivers the coin's book.
    fn book_sub(&self, coin: &str) -> Sub {
        match self.cfg.order_level_url {
            Some(_) => Sub::L4Book(coin.to_string()),
            None => l2_sub(coin).into(),
        }
    }

    /// Sends one text frame. On failure the connection is torn down and `false` returned.
    async fn send(&mut self, text: String) -> bool {
        let Some(ws) = self.conn.as_mut() else {
            return false;
        };
        match ws.send(Message::text(text)).await {
            Ok(()) => true,
            Err(e) => {
                self.drop_conn(&format!("send failed: {e}")).await;
                false
            }
        }
    }

    async fn send_subscriptions(&mut self, coin: &str) {
        self.core.add_coin(coin, now_ms());
        // Marked before the first frame goes out: if a later frame of the same coin is the one
        // that finds the connection gone (upstream drops it on the first frame for an unknown
        // coin), `drop_conn` runs inside `send` and must already see this coin as just sent, or
        // it is not suspected and the reconnect sends it again.
        if let Some(e) = self.coins.get_mut(coin) {
            e.sent_at = Some(Instant::now());
        }
        for sub in self.subscriptions(coin) {
            if !self.send(subscribe_text(sub)).await {
                return;
            }
        }
    }

    // ----------------------------------------------------------------------------------------
    // Websocket
    // ----------------------------------------------------------------------------------------

    async fn on_ws(
        &mut self,
        frame: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    ) {
        match frame {
            Some(Ok(Message::Text(text))) => {
                let signals = self.core.on_frame(now_ms(), text.as_str());
                for signal in signals {
                    self.on_signal(signal).await;
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let why = frame
                    .map(|f| format!("{} {}", f.code, f.reason))
                    .unwrap_or_default();
                self.drop_conn(&format!("connection closed by upstream ({})", why.trim()))
                    .await;
            }
            Some(Ok(_)) => {} // protocol ping/pong and binary frames carry nothing for us
            Some(Err(e)) => self.drop_conn(&format!("connection lost: {e}")).await,
            None => {
                self.drop_conn("connection dropped by upstream without a close frame")
                    .await
            }
        }
    }

    async fn on_signal(&mut self, signal: Signal) {
        match signal {
            Signal::Pong => {
                self.awaiting_pong = None;
                self.stat(|s| s.pongs += 1);
            }
            Signal::BookSnapshot { coin } => {
                self.backoff = self.cfg.backoff_min; // the connection is delivering data
                // Stats are otherwise published once per tick; a caller woken by this snapshot
                // must not read `connected: false` from before the connection came up.
                self.publish_stats();
                if let Some(e) = self.coins.get_mut(&coin) {
                    e.confirmed = true;
                    e.ever_confirmed = true;
                    for w in e.waiters.drain(..) {
                        let _ = w.send(Ok(()));
                    }
                }
            }
            Signal::ResyncBook { coin, reason } => {
                tracing::warn!(coin = %coin, reason = %reason, "resyncing book");
                self.stat(|s| s.resubscribes += 1);
                if self.send(unsubscribe_text(self.book_sub(&coin))).await {
                    self.send(subscribe_text(self.book_sub(&coin))).await;
                }
            }
            Signal::ResyncCoin { coin, reason } => {
                tracing::warn!(coin = %coin, reason = %reason, "resubscribing coin");
                self.stat(|s| s.resubscribes += 1);
                for sub in self.subscriptions(&coin) {
                    if !self.send(unsubscribe_text(sub)).await {
                        return;
                    }
                }
                for sub in self.subscriptions(&coin) {
                    if !self.send(subscribe_text(sub)).await {
                        return;
                    }
                }
            }
            Signal::UpstreamError(text) => {
                tracing::warn!(error = %text, "upstream error frame");
                self.stat(|s| s.last_error = Some(text));
            }
        }
    }

    /// Whether the host slept since the last turn (wall-clock time ran ahead of the monotonic
    /// clock, which stops during sleep on macOS and Linux). If so the connection is dropped,
    /// which emits a `Gap` and resyncs every coin on reconnect, and the reconnect is immediate.
    async fn check_suspend(&mut self) -> bool {
        let (mono, wall) = (Instant::now(), now_ms());
        let (last_mono, last_wall) = std::mem::replace(&mut self.last_turn, (mono, wall));
        let mono_ms = u64::try_from(mono.duration_since(last_mono).as_millis()).unwrap_or(u64::MAX);
        let slept = wall
            .saturating_sub(last_wall)
            .saturating_sub(mono_ms)
            .saturating_add(std::mem::take(&mut self.injected_sleep_ms));
        if u128::from(slept) < self.cfg.suspend_gap.as_millis() {
            return false;
        }
        tracing::warn!(slept_ms = slept, "host was asleep");
        self.stat(|s| s.suspends += 1);
        if self.conn.is_none() {
            return false;
        }
        self.drop_conn(&format!("host was asleep for {slept} ms"))
            .await;
        self.backoff = self.cfg.backoff_min;
        self.next_connect = Instant::now();
        true
    }

    async fn drop_conn(&mut self, reason: &str) {
        if self.conn.take().is_none() {
            return;
        }
        tracing::warn!(reason, "main connection lost");
        let now = Instant::now();
        let events = self.core.on_disconnected(now_ms(), reason);
        self.emit(events).await;
        let window = self.cfg.suspect_window;
        for (coin, e) in &mut self.coins {
            let suspect = e.phase == Phase::Active
                && !e.ever_confirmed
                && e.sent_at.is_some_and(|t| now.duration_since(t) <= window);
            if suspect {
                // It may be what killed the connection: keep it away from the others until a
                // probe has shown that upstream accepts it.
                e.phase = Phase::Probing;
                self.probe_queue.push_back(coin.clone());
            }
            e.confirmed = false;
            e.sent_at = None;
        }
        let suspects: Vec<String> = self.probe_queue.iter().cloned().collect();
        for coin in suspects {
            self.core.remove_coin(&coin);
        }
        self.awaiting_pong = None;
        self.next_connect = now + self.backoff;
        self.backoff = (self.backoff * 2).min(self.cfg.backoff_max);
        self.stat(|s| {
            s.disconnects += 1;
            s.last_error = Some(reason.to_string());
        });
    }

    // ----------------------------------------------------------------------------------------
    // Commands
    // ----------------------------------------------------------------------------------------

    fn classify(&self, coin: &str) -> Phase {
        if self.quarantine.contains(coin) {
            return Phase::Probing;
        }
        let known = self.last_assets.iter().any(|a| a.coin == coin);
        match self.meta {
            MetaState::Pending => Phase::AwaitingMeta,
            MetaState::Loaded if known => Phase::Active,
            _ if self.cfg.probe_unknown_coins => Phase::Probing,
            _ => Phase::Active,
        }
    }

    async fn on_subscribe(&mut self, coin: String, reply: Option<Reply>) {
        if let Some(e) = self.coins.get_mut(&coin) {
            match reply {
                Some(r) if e.confirmed => {
                    let _ = r.send(Ok(()));
                }
                Some(r) => e.waiters.push(r),
                None => {}
            }
            return;
        }
        let phase = self.classify(&coin);
        self.coins.insert(
            coin.clone(),
            Entry {
                phase,
                confirmed: false,
                ever_confirmed: false,
                sent_at: None,
                waiters: reply.into_iter().collect(),
                probe_failures: 0,
            },
        );
        self.shared
            .subscribed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(coin.clone());
        self.enter_phase(&coin, phase).await;
    }

    async fn enter_phase(&mut self, coin: &str, phase: Phase) {
        if let Some(e) = self.coins.get_mut(coin) {
            e.phase = phase;
        }
        match phase {
            Phase::AwaitingMeta => {}
            Phase::Probing => self.probe_queue.push_back(coin.to_string()),
            Phase::Active => {
                if self.conn.is_some() {
                    self.send_subscriptions(coin).await;
                }
            }
        }
    }

    async fn on_unsubscribe(&mut self, coin: &str) {
        let Some(entry) = self.coins.remove(coin) else {
            return;
        };
        for w in entry.waiters {
            let _ = w.send(Err(FeedError::Cancelled(coin.to_string())));
        }
        self.shared
            .subscribed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(coin);
        self.probe_queue.retain(|c| c != coin);
        if entry.phase == Phase::Active && entry.sent_at.is_some() {
            for sub in self.subscriptions(coin) {
                if !self.send(unsubscribe_text(sub)).await {
                    break;
                }
            }
        }
        self.core.remove_coin(coin);
    }

    async fn reject(&mut self, coin: &str, why: &str) {
        let Some(entry) = self.coins.remove(coin) else {
            return;
        };
        tracing::warn!(coin, why, "subscription rejected");
        for w in entry.waiters {
            let _ = w.send(Err(FeedError::Rejected(coin.to_string())));
        }
        self.shared
            .subscribed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(coin);
        self.quarantine.insert(coin.to_string());
        self.core.coin_gap(
            now_ms(),
            coin,
            &format!("subscription rejected, coin is not being fed: {why}"),
        );
        self.core.remove_coin(coin);
        self.stat(|s| s.rejected.push(coin.to_string()));
    }

    // ----------------------------------------------------------------------------------------
    // Background results
    // ----------------------------------------------------------------------------------------

    async fn on_internal(&mut self, internal: Internal) {
        match internal {
            Internal::Connected(Ok(ws)) => {
                self.connecting = false;
                self.conn = Some(ws);
                self.core.on_connected(now_ms());
                self.next_ping = Instant::now() + self.cfg.ping_interval;
                self.awaiting_pong = None;
                self.stat(|s| s.connects += 1);
                let active: Vec<String> = self
                    .coins
                    .iter()
                    .filter(|(_, e)| e.phase == Phase::Active)
                    .map(|(c, _)| c.clone())
                    .collect();
                for coin in active {
                    if self.conn.is_none() {
                        break;
                    }
                    self.send_subscriptions(&coin).await;
                }
            }
            Internal::Connected(Err(e)) => {
                self.connecting = false;
                tracing::warn!(error = %e, "connect failed");
                self.next_connect = Instant::now() + self.backoff;
                self.backoff = (self.backoff * 2).min(self.cfg.backoff_max);
                self.stat(|s| {
                    s.connect_failures += 1;
                    s.last_error = Some(e);
                });
            }
            Internal::Probe { coin, outcome } => {
                self.probe_running = false;
                self.next_probe = Instant::now() + self.cfg.probe_spacing;
                if !self
                    .coins
                    .get(&coin)
                    .is_some_and(|e| e.phase == Phase::Probing)
                {
                    return; // unsubscribed meanwhile
                }
                match outcome {
                    ProbeOutcome::Accepted => self.enter_phase(&coin, Phase::Active).await,
                    ProbeOutcome::Rejected(why) => self.reject(&coin, &why).await,
                    ProbeOutcome::Failed(why) => {
                        let failures = self.coins.get_mut(&coin).map_or(0, |e| {
                            e.probe_failures += 1;
                            e.probe_failures
                        });
                        if failures >= MAX_PROBE_FAILURES {
                            self.reject(&coin, &format!("probe failed {failures} times: {why}"))
                                .await;
                        } else {
                            self.probe_queue.push_back(coin);
                        }
                    }
                }
            }
            Internal::Meta(result) => {
                match result {
                    Ok((metas, spot, outcomes, settled)) => {
                        let mut assets = assets_from_all_metas(&metas);
                        if let Some(spot) = &spot {
                            assets.extend(crate::meta::assets_from_spot_meta(spot));
                            if let (Some(o), Some(usdc)) = (&outcomes, crate::meta::usdc(spot)) {
                                assets.extend(crate::meta::assets_from_outcome_meta(o, &usdc));
                            }
                        }
                        self.core.cache().set_meta(metas, assets.clone());
                        self.meta = MetaState::Loaded;
                        if assets != self.last_assets {
                            self.last_assets = assets.clone();
                            let event = self.core.meta_event(now_ms(), assets);
                            self.emit(vec![event]).await;
                        }
                        // After the meta that drops them: payouts do not need the asset.
                        let settlements: Vec<MarketEvent> = settled
                            .into_iter()
                            .map(|(outcome, settle_fraction)| MarketEvent::OutcomeSettled {
                                time_ms: now_ms(),
                                outcome,
                                settle_fraction,
                            })
                            .collect();
                        if !settlements.is_empty() {
                            self.emit(settlements).await;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "meta load failed");
                        if self.meta == MetaState::Pending {
                            self.meta = MetaState::Unavailable;
                        }
                        self.stat(|s| s.last_error = Some(format!("meta: {e}")));
                    }
                }
                let waiting: Vec<String> = self
                    .coins
                    .iter()
                    .filter(|(_, e)| e.phase == Phase::AwaitingMeta)
                    .map(|(c, _)| c.clone())
                    .collect();
                for coin in waiting {
                    let phase = self.classify(&coin);
                    self.enter_phase(&coin, phase).await;
                }
            }
        }
    }

    // ----------------------------------------------------------------------------------------
    // Timers
    // ----------------------------------------------------------------------------------------

    async fn on_tick(&mut self) {
        let now = Instant::now();
        let wall = now_ms();
        if self.conn.is_some() {
            for signal in self.core.check_stale(wall) {
                self.on_signal(signal).await;
            }
        }
        let events = self.core.poll(wall);
        self.emit(events).await;

        if self.conn.is_some() {
            if self
                .awaiting_pong
                .is_some_and(|t| now.duration_since(t) >= self.cfg.pong_timeout)
            {
                self.drop_conn("no pong within the timeout").await;
            } else if now >= self.next_ping {
                self.next_ping = now + self.cfg.ping_interval;
                let text = serde_json::to_string(&ClientMessage::Ping).unwrap_or_default();
                if self.send(text).await {
                    self.awaiting_pong.get_or_insert(now);
                    self.stat(|s| s.pings += 1);
                }
            }
        } else if !self.connecting
            && now >= self.next_connect
            && self.coins.values().any(|e| e.phase == Phase::Active)
        {
            self.connecting = true;
            let (cfg, out) = (self.cfg.clone(), self.int_tx.clone());
            tokio::spawn(async move {
                let url = cfg.order_level_url.as_deref().unwrap_or(&cfg.ws_url);
                let result = connect(url, &cfg.user_agent, cfg.connect_timeout)
                    .await
                    .map(Box::new);
                let _ = out.send(Internal::Connected(result));
            });
        }

        if !self.probe_running && now >= self.next_probe {
            while let Some(coin) = self.probe_queue.pop_front() {
                if !self
                    .coins
                    .get(&coin)
                    .is_some_and(|e| e.phase == Phase::Probing)
                {
                    continue;
                }
                self.probe_running = true;
                self.stat(|s| s.probes += 1);
                let (cfg, out) = (self.cfg.clone(), self.int_tx.clone());
                tokio::spawn(async move {
                    let outcome = probe(&cfg, &coin).await;
                    let _ = out.send(Internal::Probe { coin, outcome });
                });
                break;
            }
        }
        self.publish_stats();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(tid: u64) -> MarketEvent {
        MarketEvent::Trade {
            coin: "AAA".to_string(),
            time_ms: 1_000 + tid,
            px: Decimal::ONE,
            sz: Decimal::ONE,
            aggressor: sb_core::Side::Bid,
            tid,
            hash: String::new(),
        }
    }

    fn tids(events: &[MarketEvent]) -> Vec<u64> {
        events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Trade { tid, .. } => Some(*tid),
                _ => None,
            })
            .collect()
    }

    /// CI failure of `losing_both_connections_still_reports_the_gap`: the standby subscribed
    /// after trade 5, which it got in its cached (not replayed) trades snapshot, so its stream
    /// began at 7. Its 7 came out before the primary's 5 and the engine saw 3, 7, 5, 9.
    #[test]
    fn a_connection_joining_mid_stream_cannot_put_a_trade_ahead_of_an_older_one() {
        let mut m = Merger::default();
        let now = Instant::now();
        let mut out = m.on_event(0, now, trade(3));
        m.rejoin_trades(1, "AAA"); // the standby subscribes; 5 is in its snapshot
        out.extend(m.on_event(1, now, trade(7)));
        assert_eq!(tids(&out), [3], "the standby's first trade waits");
        out.extend(m.on_event(0, now, trade(5)));
        out.extend(m.on_event(0, now, trade(7)));
        // The standby has met the merged stream: its trades go out as they come.
        out.extend(m.on_event(1, now, trade(9)));
        out.extend(m.on_event(0, now, trade(9)));
        assert_eq!(tids(&out), [3, 5, 7, 9]);
        assert_eq!(m.next_release(), None);
    }

    #[test]
    fn held_trades_go_out_when_the_other_connection_drops_or_after_the_hold() {
        let mut m = Merger::default();
        let now = Instant::now();
        let mut out = m.on_event(0, now, trade(3));
        m.rejoin_trades(1, "AAA");
        out.extend(m.on_event(1, now, trade(7)));
        // The primary loses its connection before delivering 5 or 7: the standby's 7 goes out.
        out.extend(m.on_event(
            0,
            now,
            MarketEvent::Gap {
                coin: None,
                time_ms: 1_005,
                reason: "lost".to_string(),
            },
        ));
        assert_eq!(tids(&out), [3, 7]);

        // A primary that is up but never delivers what the standby holds: released on time.
        let mut m = Merger::default();
        let mut out = m.on_event(0, now, trade(3));
        m.rejoin_trades(1, "AAA");
        out.extend(m.on_event(1, now, trade(7)));
        out.extend(m.on_event(1, now, trade(9)));
        assert_eq!(m.next_release(), Some(now + MERGE_TRADE_HOLD));
        assert!(m.poll(now + MERGE_TRADE_HOLD / 2).is_empty());
        out.extend(m.poll(now + MERGE_TRADE_HOLD));
        assert_eq!(tids(&out), [3, 7, 9]);
        // Joined now: no more waiting.
        out.extend(m.on_event(1, now, trade(11)));
        assert_eq!(tids(&out), [3, 7, 9, 11]);
    }

    /// An actor whose main connection upstream has already hung up on, as it is the moment
    /// after upstream drops the connection on an unknown coin's first frame. Its event stream
    /// is returned so emitting does not stop the actor.
    async fn actor_on_a_dead_connection() -> (Actor, mpsc::Receiver<MarketEvent>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("ws://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            drop(ws); // no close frame
        });
        let mut ws = connect(&url, "test", Duration::from_secs(5))
            .await
            .expect("connect");
        server.await.expect("server");
        // The first write after the hang-up is answered with a reset; from then on every write
        // fails, without anything having been read.
        let _ = ws.send(Message::text("{}")).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (int_tx, int_rx) = mpsc::unbounded_channel();
        let (_fund_tx, fund_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel(1024);
        let cfg = FeedConfig {
            load_meta: false,
            poll_funding: false,
            probe_unknown_coins: false,
            ..FeedConfig::default()
        };
        let mut actor = Actor::new(
            cfg,
            MarketCache::new(),
            Arc::new(Shared::default()),
            event_tx,
            cmd_rx,
            int_tx,
            int_rx,
            fund_rx,
        );
        actor.conn = Some(Box::new(ws));
        (actor, event_rx)
    }

    /// CI failure of `bad_coin_on_the_main_connection_costs_one_reconnect_only`: the loss of the
    /// connection was found by a failed write between two of the bad coin's subscription frames,
    /// before its `sent_at` was set, so it was not suspected, the reconnect subscribed it again
    /// and upstream dropped the main connection a second time.
    #[tokio::test]
    async fn a_coin_whose_subscribe_finds_the_connection_gone_is_suspected() {
        let (mut actor, _events) = actor_on_a_dead_connection().await;
        actor.on_subscribe("NOTACOIN".to_string(), None).await;

        assert!(
            actor.conn.is_none(),
            "the failed write dropped the connection"
        );
        assert_eq!(actor.shared.stats.lock().expect("stats").disconnects, 1);
        let entry = &actor.coins["NOTACOIN"];
        assert!(
            entry.phase == Phase::Probing,
            "the coin goes to a probe, not back onto the reconnected main connection"
        );
        assert_eq!(actor.probe_queue, ["NOTACOIN"]);
    }
}
