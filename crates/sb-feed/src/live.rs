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

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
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
    /// Whether the main connection is up.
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
}

#[derive(Debug, Default)]
struct Shared {
    stats: Mutex<FeedStats>,
    subscribed: Arc<Mutex<BTreeSet<String>>>,
}

enum Cmd {
    Subscribe { coin: String, reply: Option<Reply> },
    Unsubscribe { coin: String, reply: Reply },
    Shutdown { reply: oneshot::Sender<()> },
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
    Meta(Result<(Vec<Meta>, Option<sb_types::info::SpotMeta>), String>),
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
        rx.await.map_err(|_| FeedError::Closed)?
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

    /// Counters and connection state.
    pub fn stats(&self) -> FeedStats {
        self.shared
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stops the feed. Queued events are flushed to the stream first.
    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self.cmds.send(Cmd::Shutdown { reply }).is_ok() {
            let _ = rx.await;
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
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (int_tx, int_rx) = mpsc::unbounded_channel();
        let (fund_tx, fund_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel(cfg.event_buffer.max(1));

        if cfg.load_meta {
            tokio::spawn(meta_task(rest.clone(), cfg.meta_refresh, int_tx.clone()));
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
        let fast = FastCtxs::new(&cfg.ws_url, &cfg.user_agent, cfg.connect_timeout);
        let all_dexs_ctxs = LatestFrame::new(
            &cfg.ws_url,
            &cfg.user_agent,
            cfg.connect_timeout,
            Subscription::AllDexsAssetCtxs,
        );
        let now = Instant::now();
        let actor = Actor {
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
            shared: shared.clone(),
            stopping: false,
        };
        tokio::spawn(actor.run());
        Ok((
            FeedHandle {
                cmds: cmd_tx,
                cache,
                rest,
                shared,
                fast,
                all_dexs_ctxs,
            },
            event_rx,
        ))
    }
}

async fn meta_task(rest: RestClient, refresh: Duration, out: mpsc::UnboundedSender<Internal>) {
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
                Ok((metas, spot))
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

fn subscribe_text(sub: Subscription) -> String {
    serde_json::to_string(&ClientMessage::Subscribe { subscription: sub }).unwrap_or_default()
}

fn unsubscribe_text(sub: Subscription) -> String {
    serde_json::to_string(&ClientMessage::Unsubscribe { subscription: sub }).unwrap_or_default()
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
                frame = next_frame(&mut self.conn) => self.on_ws(frame).await,
                cmd = self.cmds.recv() => match cmd {
                    Some(Cmd::Subscribe { coin, reply }) => self.on_subscribe(coin, reply).await,
                    Some(Cmd::Unsubscribe { coin, reply }) => {
                        self.on_unsubscribe(&coin).await;
                        let _ = reply.send(Ok(()));
                    }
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
                _ = tick.tick() => self.on_tick().await,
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

    fn subscriptions(&self, coin: &str) -> Vec<Subscription> {
        let coin = coin.to_string();
        let mut subs = vec![
            l2_sub(&coin),
            Subscription::Trades { coin: coin.clone() },
            Subscription::Bbo { coin: coin.clone() },
            Subscription::ActiveAssetCtx { coin: coin.clone() },
        ];
        if self.cfg.verify_with_l2book {
            subs.push(Subscription::L2Book {
                coin,
                n_sig_figs: None,
                mantissa: None,
                fast: false,
            });
        }
        subs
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
        for sub in self.subscriptions(coin) {
            if !self.send(subscribe_text(sub)).await {
                return;
            }
        }
        if let Some(e) = self.coins.get_mut(coin) {
            e.sent_at = Some(Instant::now());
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
                if self.send(unsubscribe_text(l2_sub(&coin))).await {
                    self.send(subscribe_text(l2_sub(&coin))).await;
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
                    Ok((metas, spot)) => {
                        let mut assets = assets_from_all_metas(&metas);
                        if let Some(spot) = &spot {
                            assets.extend(crate::meta::assets_from_spot_meta(spot));
                        }
                        self.core.cache().set_meta(metas, assets.clone());
                        self.meta = MetaState::Loaded;
                        if assets != self.last_assets {
                            self.last_assets = assets.clone();
                            let event = self.core.meta_event(now_ms(), assets);
                            self.emit(vec![event]).await;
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
                let result = connect(&cfg.ws_url, &cfg.user_agent, cfg.connect_timeout)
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
