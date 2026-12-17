//! `GET /ws`: subscriptions, heartbeat, the idle rule and `post` requests.
//!
//! Each connection is one task with one loop. Market channels are relayed from the feed cache
//! when the engine task reports that the cache changed; user channels are driven by engine
//! effects; periodic channels by a timer. `post` requests go to the same handlers as HTTP.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use sb_engine::Effect;
use sb_types::common::{Candle, CandleInterval, L2Book, Leverage, PerpAssetCtx};
use sb_types::ws::{
    ClientMessage, L2Data, L2Diff, L2DiffLevel, ServerMessage, Subscription, SubscriptionAck,
    SubscriptionMethod, UserEvent, WebData3, WebData3DexState, WebData3UserState, WsActiveAssetCtx,
    WsActiveAssetData, WsClearinghouseState, WsOpenOrders, WsSpotState, WsTrade, WsUserFills,
    WsUserFundings, WsUserNonFundingLedgerUpdates,
};
use sb_types::{InfoRequest, Num};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::candles;
use crate::fanout::{ConnEvent, Route};
use crate::format;
use crate::info;
use crate::market::MarketError;
use crate::runtime::{EffectBatch, MarketNote};
use crate::state::Shared;

/// Trades in the on-subscribe snapshot of `trades`, and fills in that of `userFills`.
const SNAPSHOT_ROWS: usize = 30;
/// Rows in the on-subscribe snapshot of `userFundings`.
const FUNDING_SNAPSHOT_ROWS: usize = 100;
/// Interval of `activeAssetCtx` pushes.
const CTX_INTERVAL: Duration = Duration::from_secs(1);
/// Fallback interval of `l2Book` pushes when the feed has no slow-channel frames to relay.
const L2BOOK_INTERVAL: Duration = Duration::from_millis(12_300);
/// Poll interval of aggregated `fast` and `l2` books (mainnet pushes about every 0.54 s; one
/// poll a second keeps the upstream weight at 120 per minute however many clients subscribe).
const AGGREGATED_FAST_INTERVAL: Duration = Duration::from_secs(1);

enum Kind {
    /// No per-subscription state: pure event channels.
    Plain,
    L2Book {
        last_time: u64,
        last_push: Instant,
    },
    Trades {
        last: (u64, u64),
    },
    Bbo {
        last: String,
    },
    Candle {
        last: (u64, u64),
        current: Option<Candle>,
    },
    /// Pushed on a timer (and early when `due` is pulled forward by an effect).
    Timed {
        due: Instant,
    },
    /// An aggregated book (`nSigFigs`/`mantissa`), polled from upstream's `l2Book` (the feed
    /// keeps only the full-precision book). `l2` sends diffs, else full `l2Book` frames.
    Polled {
        request: Value,
        every: Duration,
        due: Instant,
        last: Option<L2Book>,
        fast: bool,
        l2: bool,
    },
    /// The full-precision `l2` channel: the feed's book, as diffs against the last one sent.
    L2 {
        last: Option<L2Book>,
    },
    /// `userHistoricalOrders`: orders whose status changed since the last push.
    History {
        changed: Vec<u64>,
    },
    /// `fastAssetCtxs`: the full map once, then each second the fields that changed since what
    /// this subscription was last sent.
    Fast {
        due: Instant,
        sent: Option<std::collections::HashMap<String, sb_feed::fast::Fields>>,
    },
    /// A channel relayed verbatim from upstream (`allDexsAssetCtxs`): each new upstream frame
    /// once. `seq` is the sequence number of the last one sent (0: none yet).
    Relay {
        seq: u64,
    },
}

/// Push interval of `fastAssetCtxs` (mainnet: about 1 s).
const FAST_ASSET_CTXS_INTERVAL: Duration = Duration::from_secs(1);
/// Retry interval while the relay waits for its first upstream snapshot.
const FAST_ASSET_CTXS_RETRY: Duration = Duration::from_millis(100);

/// Push interval of `assetCtxs` (mainnet: a few seconds) and `spotAssetCtxs` (about 10 s). Each
/// push re-reads upstream's `metaAndAssetCtxs` / `spotMetaAndAssetCtxs` (weight 20, shared by all
/// connections through the upstream memo), so slower is cheaper on the IP's weight budget.
const ASSET_CTXS_INTERVAL: Duration = Duration::from_secs(5);
const SPOT_ASSET_CTXS_INTERVAL: Duration = Duration::from_secs(10);

struct Sub {
    sub: Subscription,
    key: String,
    kind: Kind,
}

enum Flow {
    Continue,
    /// Close the TCP connection without a frame (mainnet's behaviour on a bad subscription).
    Drop,
}

struct Conn {
    state: Shared,
    /// Engine effects of the accounts the subscriptions name.
    route: Route,
    subs: Vec<Sub>,
    deadline: Instant,
    out: Vec<String>,
}

fn frame(msg: &ServerMessage) -> String {
    serde_json::to_string(msg).unwrap_or_default()
}

fn trade_key(t: &WsTrade) -> (u64, u64) {
    (t.time, t.tid)
}

/// The account whose engine effects a subscription is pushed from, for the subscriptions
/// [`Conn::on_effects`] handles (keep the two in step).
fn effects_account(sub: &Subscription) -> Option<&str> {
    match sub {
        Subscription::OrderUpdates { user }
        | Subscription::UserFills { user, .. }
        | Subscription::UserEvents { user }
        | Subscription::UserFundings { user }
        | Subscription::UserTwapSliceFills { user }
        | Subscription::UserTwapHistory { user }
        | Subscription::TwapStates { user, .. }
        | Subscription::UserHistoricalOrders { user }
        | Subscription::ClearinghouseState { user, .. }
        | Subscription::AllDexsClearinghouseState { user }
        | Subscription::OpenOrders { user, .. }
        | Subscription::ActiveAssetData { user, .. } => Some(user.as_str()),
        _ => None,
    }
}

/// A broadcast receiver as a stream that keeps its pending `recv` across `select!` turns.
///
/// Every connection waits on the market notes broadcast, which keeps its waiters behind one
/// lock. A `recv()` future created and dropped each turn of the loop links and unlinks a
/// waiter under that lock whenever another branch wins; with thousands of connections that
/// lock, not the work, set the pace (docs/performance.md). Held in a stream, the pending
/// `recv` stays registered.
fn receiver_stream<T: Clone + Send + 'static>(
    rx: broadcast::Receiver<T>,
) -> impl futures_util::Stream<Item = Result<T, RecvError>> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await;
        Some((item, rx))
    })
}

/// Serves one websocket connection until it closes or goes idle.
pub async fn serve(socket: WebSocket, state: Shared) {
    let idle = Duration::from_millis(state.cfg.ws_idle_timeout_ms);
    let (mut sink, mut stream) = socket.split();
    // Engine effects come only for the accounts this connection's subscriptions name.
    let route = state.rt.router().connect();
    let notes = receiver_stream(state.rt.notes());
    tokio::pin!(notes);
    let mut conn = Conn {
        state,
        route,
        subs: Vec::new(),
        deadline: Instant::now() + idle,
        out: Vec::new(),
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Fault injection: a drop time for this connection, and the "drop everything" signal.
    let drop_at = conn
        .state
        .chaos
        .ws_lifetime()
        .map(|d| tokio::time::Instant::now() + d);
    let chaos_drop = tokio::time::sleep_until(drop_at.unwrap_or_else(tokio::time::Instant::now));
    // Armed at the idle deadline seen last; a streamed frame only moves `conn.deadline`, and the
    // timer is re-armed when it fires early, not on every frame.
    let idle_timer = tokio::time::sleep_until(tokio::time::Instant::from_std(conn.deadline));
    tokio::pin!(chaos_drop, idle_timer);
    loop {
        let flow = tokio::select! {
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(text))) => conn.on_text(text.as_str(), idle).await,
                Some(Ok(Message::Binary(_))) => {
                    conn.out.push(frame(&ServerMessage::parse_error("<binary frame>")));
                    Flow::Continue
                }
                // Protocol pings are answered by the websocket layer and do not count as activity.
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => Flow::Continue,
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
            },
            event = conn.route.rx.recv() => match event {
                Some(ConnEvent::Effects(batch)) => {
                    conn.on_effects(&batch, idle);
                    Flow::Continue
                }
                Some(ConnEvent::Drop) => {
                    conn.state.chaos.note_ws_drop();
                    return;
                }
                None => break,
            },
            Some(note) = notes.next() => {
                match note {
                    Ok(note) => conn.on_note(&note, idle),
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
                Flow::Continue
            },
            _ = tick.tick() => {
                conn.on_tick(idle).await;
                Flow::Continue
            },
            _ = &mut chaos_drop, if drop_at.is_some() => {
                conn.state.chaos.note_ws_drop();
                return;
            }
            _ = &mut idle_timer => {
                if Instant::now() < conn.deadline {
                    idle_timer
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(conn.deadline));
                    Flow::Continue
                } else {
                    let _ = sink
                        .send(Message::Close(Some(CloseFrame { code: 1000, reason: "Inactive".into() })))
                        .await;
                    break;
                }
            }
        };
        let accounts = conn.followed_accounts();
        conn.route.follow(accounts);
        for text in conn.out.drain(..) {
            if sink.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
        if matches!(flow, Flow::Drop) {
            return;
        }
    }
}

impl Conn {
    /// The accounts whose engine effects [`Conn::on_effects`] uses: those its subscriptions name.
    fn followed_accounts(&self) -> BTreeSet<String> {
        self.subs
            .iter()
            .filter_map(|s| effects_account(&s.sub))
            .map(str::to_string)
            .collect()
    }

    /// Queues a streamed frame: these (and pongs) are what keeps a connection alive.
    fn stream(&mut self, text: String, idle: Duration) {
        self.out.push(text);
        self.deadline = Instant::now() + idle;
    }

    async fn on_text(&mut self, text: &str, idle: Duration) -> Flow {
        let parse_error = || frame(&ServerMessage::parse_error(text));
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            self.out.push(parse_error());
            return Flow::Continue;
        };
        if value.get("method").and_then(Value::as_str) == Some("post") {
            if self.state.chaos.stray_error_frame() {
                // The frame mainnet sends for a malformed `{"type":"allMids"}` request, arriving
                // inside this post's ack window as in ccxt issue 31549.
                self.out
                    .push(frame(&ServerMessage::parse_error(r#"{"type":"allMids"}"#)));
            }
            match self.post(&value).await {
                Some(reply) => self.out.push(reply),
                None => self.out.push(parse_error()),
            }
            return Flow::Continue;
        }
        match serde_json::from_value::<ClientMessage>(value) {
            Ok(ClientMessage::Ping) => {
                self.stream(frame(&ServerMessage::Pong), idle);
                Flow::Continue
            }
            Ok(ClientMessage::Subscribe { subscription }) => self.subscribe(subscription).await,
            Ok(ClientMessage::Unsubscribe { subscription }) => {
                let key = subscription.normalized_json();
                let before = self.subs.len();
                self.subs.retain(|s| s.key != key);
                if self.subs.len() == before {
                    self.out
                        .push(frame(&ServerMessage::already_unsubscribed(&subscription)));
                } else {
                    self.out.push(frame(&ServerMessage::SubscriptionResponse(
                        SubscriptionAck {
                            method: SubscriptionMethod::Unsubscribe,
                            subscription,
                        },
                    )));
                }
                Flow::Continue
            }
            Ok(ClientMessage::Post { .. }) | Err(_) => {
                self.out.push(parse_error());
                Flow::Continue
            }
        }
    }

    /// A `post` request. `None` means the request is malformed (parse error frame, no `post`
    /// response).
    async fn post(&mut self, value: &Value) -> Option<String> {
        let id = value.get("id")?.as_u64()?;
        let request = value.get("request")?;
        let payload = request.get("payload")?;
        let wrap = |kind: &str, payload: &str| {
            format!(
                r#"{{"channel":"post","data":{{"id":{id},"response":{{"type":"{kind}","payload":{payload}}}}}}}"#
            )
        };
        let status_text = |status: u16| {
            let reason = axum::http::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("Error");
            Value::String(format!("{status} {reason}")).to_string()
        };
        match request.get("type")?.as_str()? {
            "info" => {
                let ty = Value::String(payload.get("type")?.as_str()?.to_string()).to_string();
                let reply = info::handle(&self.state, payload.clone()).await;
                match reply.status {
                    200 => {
                        let body = String::from_utf8_lossy(&reply.body);
                        Some(wrap("info", &format!(r#"{{"type":{ty},"data":{body}}}"#)))
                    }
                    422 => None,
                    status => Some(wrap("error", &status_text(status))),
                }
            }
            "action" => {
                let reply = crate::exchange::handle(&self.state, payload.clone()).await;
                match reply.status {
                    200 => Some(wrap("action", &String::from_utf8_lossy(&reply.body))),
                    status => Some(wrap("error", &status_text(status))),
                }
            }
            // Shadowbook's own: attach a note to the Flight Recorder (`POST /shadowbook/annotate`).
            "annotate" => match crate::admin::annotate(&self.state, payload).await {
                Ok(v) => Some(wrap("annotate", &v.to_string())),
                Err((_, message)) => Some(wrap("error", &Value::String(message).to_string())),
            },
            _ => None,
        }
    }

    fn bad_subscription(&mut self, sub: &Subscription) -> Flow {
        if self.state.cfg.ws_drop_on_bad_subscription {
            return Flow::Drop;
        }
        self.out
            .push(frame(&ServerMessage::invalid_subscription(sub)));
        Flow::Continue
    }

    async fn subscribe(&mut self, sub: Subscription) -> Flow {
        let key = sub.normalized_json();
        if self.subs.iter().any(|s| s.key == key) {
            self.out
                .push(frame(&ServerMessage::already_subscribed(&sub)));
            return Flow::Continue;
        }
        // Follow the account before reading the snapshot, so an effect landing in between waits
        // in the queue instead of being missed. A failed subscribe is unfollowed after the turn.
        if let Some(account) = effects_account(&sub) {
            let mut accounts = self.followed_accounts();
            accounts.insert(account.to_string());
            self.route.follow(accounts);
        }
        let now = Instant::now();
        let cache = self.state.market.cache().clone();
        let mut snapshot: Vec<String> = Vec::new();
        let kind = match &sub {
            Subscription::L2Book {
                coin,
                n_sig_figs,
                mantissa,
                fast,
            } if n_sig_figs.is_some() || mantissa.is_some() => {
                let Some(request) = aggregated_request(coin, *n_sig_figs, *mantissa) else {
                    return self.bad_subscription(&sub);
                };
                let every = if *fast {
                    AGGREGATED_FAST_INTERVAL
                } else {
                    L2BOOK_INTERVAL
                };
                let Some(book) = self.poll_book(&request, every, *fast).await else {
                    return self.bad_subscription(&sub);
                };
                snapshot.push(frame(&ServerMessage::L2Book(book.clone())));
                Kind::Polled {
                    request,
                    every,
                    due: now + every,
                    last: Some(book),
                    fast: *fast,
                    l2: false,
                }
            }
            Subscription::L2Book { coin, fast, .. } => {
                if refused(self.state.market.ensure_coin(coin).await) {
                    return self.bad_subscription(&sub);
                }
                let mut last_time = 0;
                if let Some(book) = l2_frame(&cache, coin, *fast) {
                    last_time = book.time;
                    snapshot.push(frame(&ServerMessage::L2Book(book)));
                }
                Kind::L2Book {
                    last_time,
                    last_push: now,
                }
            }
            Subscription::L2 { c, s, m } if s.is_some() || m.is_some() => {
                let Some(request) = aggregated_request(c, *s, *m) else {
                    return self.bad_subscription(&sub);
                };
                let Some(book) = self
                    .poll_book(&request, AGGREGATED_FAST_INTERVAL, false)
                    .await
                else {
                    return self.bad_subscription(&sub);
                };
                snapshot.push(frame(&ServerMessage::L2(L2Data::Snapshot(book.clone()))));
                Kind::Polled {
                    request,
                    every: AGGREGATED_FAST_INTERVAL,
                    due: now + AGGREGATED_FAST_INTERVAL,
                    last: Some(book),
                    fast: false,
                    l2: true,
                }
            }
            Subscription::L2 { c, .. } => {
                if refused(self.state.market.ensure_coin(c).await) {
                    return self.bad_subscription(&sub);
                }
                let book = cache.coin(c).and_then(|x| x.book).map(|mut b| {
                    info::fill_order_counts(&mut b);
                    b.coin.clone_from(c);
                    b
                });
                if let Some(b) = &book {
                    snapshot.push(frame(&ServerMessage::L2(L2Data::Snapshot(b.clone()))));
                }
                Kind::L2 { last: book }
            }
            Subscription::ActiveAssetData { user, coin } => {
                if self.state.market.perp(coin).is_none() {
                    self.out
                        .push(frame(&ServerMessage::invalid_subscription(&sub)));
                    return Flow::Continue;
                }
                self.seen(user.as_str()).await;
                let _ = self.state.market.ensure_coin(coin).await;
                Kind::Timed { due: now }
            }
            Subscription::Trades { coin } => {
                if refused(self.state.market.ensure_coin(coin).await) {
                    return self.bad_subscription(&sub);
                }
                let mut trades = cache.recent_trades(coin);
                if trades.is_empty() {
                    // Nothing has printed since the coin was subscribed: seed the snapshot from
                    // upstream's `recentTrades` (issue #38).
                    trades = self.upstream_trades(coin).await;
                }
                let last = trades.last().map(trade_key).unwrap_or((0, 0));
                let from = trades.len().saturating_sub(SNAPSHOT_ROWS);
                let trades = trades.split_off(from);
                snapshot.push(frame(&ServerMessage::Trades(trades)));
                Kind::Trades { last }
            }
            Subscription::Bbo { coin } => {
                if refused(self.state.market.ensure_coin(coin).await) {
                    return self.bad_subscription(&sub);
                }
                Kind::Bbo {
                    last: String::new(),
                }
            }
            Subscription::Candle { coin, interval } => {
                if refused(self.state.market.ensure_coin(coin).await) {
                    return self.bad_subscription(&sub);
                }
                let last = cache
                    .recent_trades(coin)
                    .last()
                    .map(trade_key)
                    .unwrap_or((0, 0));
                Kind::Candle {
                    last,
                    current: self.initial_candle(coin, *interval).await,
                }
            }
            Subscription::ActiveAssetCtx { coin } => {
                // Perps and spot pairs; spot is answered on `activeSpotAssetCtx`.
                if self.state.market.asset(coin).is_none() {
                    // Mainnet answers this one with an error frame too.
                    self.out
                        .push(frame(&ServerMessage::invalid_subscription(&sub)));
                    return Flow::Continue;
                }
                // Subscribing the coin upstream is what makes its context flow; a failure only
                // means the context stays at the last known value.
                let _ = self.state.market.ensure_coin(coin).await;
                Kind::Timed { due: now }
            }
            Subscription::AllMids { .. } => {
                // Mainnet pushes allMids on one shared clock, not per subscription: the first
                // frame comes at the next tick, 0 to 12 s after subscribing (measured).
                let every = self.state.cfg.ws_all_mids_interval_ms.max(1);
                let wait = every - self.state.wall_ms() % every;
                Kind::Timed {
                    due: now + Duration::from_millis(wait),
                }
            }
            Subscription::ClearinghouseState { dex, user } => {
                if !self.state.market.dex_known(Some(dex)) {
                    return self.bad_subscription(&sub);
                }
                self.seen(user.as_str()).await;
                Kind::Timed { due: now }
            }
            Subscription::OpenOrders { user, .. }
            | Subscription::WebData3 { user }
            | Subscription::SpotState { user, .. } => {
                self.seen(user.as_str()).await;
                Kind::Timed { due: now }
            }
            Subscription::UserFills { user, .. } => {
                self.seen(user.as_str()).await;
                let u = user.as_str().to_string();
                let mut fills = self
                    .state
                    .rt
                    .view(move |e| e.fills(&u, SNAPSHOT_ROWS))
                    .await
                    .unwrap_or_default();
                fills.reverse();
                snapshot.push(frame(&ServerMessage::UserFills(WsUserFills {
                    is_snapshot: true,
                    user: user.as_str().to_string(),
                    fills: fills.iter().map(format::fill).collect(),
                })));
                Kind::Plain
            }
            Subscription::UserFundings { user } => {
                self.seen(user.as_str()).await;
                let u = user.as_str().to_string();
                let rows = self
                    .state
                    .rt
                    .view(move |e| e.funding_history(&u, 0, None, usize::MAX))
                    .await
                    .unwrap_or_default();
                let from = rows.len().saturating_sub(FUNDING_SNAPSHOT_ROWS);
                snapshot.push(frame(&ServerMessage::UserFundings(WsUserFundings {
                    is_snapshot: true,
                    user: user.as_str().to_string(),
                    fundings: rows[from..].iter().map(format::ws_funding).collect(),
                })));
                Kind::Plain
            }
            Subscription::UserNonFundingLedgerUpdates { user } => {
                self.seen(user.as_str()).await;
                snapshot.push(frame(&ServerMessage::UserNonFundingLedgerUpdates(
                    WsUserNonFundingLedgerUpdates {
                        is_snapshot: true,
                        user: user.as_str().to_string(),
                        non_funding_ledger_updates: Vec::new(),
                    },
                )));
                Kind::Plain
            }
            Subscription::OrderUpdates { user }
            | Subscription::UserEvents { user }
            | Subscription::Notification { user } => {
                self.seen(user.as_str()).await;
                Kind::Plain
            }
            // TWAP channels: a snapshot of the engine's TWAPs, then the rows `on_effects` streams.
            Subscription::UserTwapSliceFills { user } => {
                self.seen(user.as_str()).await;
                let u = user.as_str().to_string();
                let mut fills = self
                    .state
                    .rt
                    .view(move |e| {
                        e.account(&u)
                            .map(|a| format::twap_slice_fills(a, SNAPSHOT_ROWS))
                            .unwrap_or_default()
                    })
                    .await
                    .unwrap_or_default();
                // Newest rows, oldest first, like the `userFills` snapshot.
                fills.reverse();
                snapshot.push(
                    json!({"channel": "userTwapSliceFills", "data": {"isSnapshot": true, "user": user.as_str(), "twapSliceFills": fills}})
                        .to_string(),
                );
                Kind::Plain
            }
            Subscription::UserTwapHistory { user } => {
                self.seen(user.as_str()).await;
                let u = user.as_str().to_string();
                let history = self
                    .state
                    .rt
                    .view(move |e| {
                        e.account(&u)
                            .map(|a| format::twap_history(&u, a))
                            .unwrap_or_default()
                    })
                    .await
                    .unwrap_or_default();
                snapshot.push(
                    json!({"channel": "userTwapHistory", "data": {"isSnapshot": true, "user": user.as_str(), "history": history}})
                        .to_string(),
                );
                Kind::Plain
            }
            Subscription::TwapStates { dex, user } => {
                if !self.state.market.dex_known(Some(dex)) {
                    return self.bad_subscription(&sub);
                }
                self.seen(user.as_str()).await;
                Kind::Timed { due: now }
            }
            Subscription::AllDexsClearinghouseState { user } => {
                self.seen(user.as_str()).await;
                Kind::Timed { due: now }
            }
            Subscription::AssetCtxs { dex } => {
                if !self.state.market.dex_known(Some(dex)) {
                    return self.bad_subscription(&sub);
                }
                Kind::Timed { due: now }
            }
            Subscription::SpotAssetCtxs => Kind::Timed { due: now },
            Subscription::UserHistoricalOrders { user } => {
                self.seen(user.as_str()).await;
                let u = user.as_str().to_string();
                let rows = self
                    .state
                    .rt
                    .view(move |e| {
                        e.historical_orders(&u, SNAPSHOT_ROWS)
                            .iter()
                            .map(|o| format::order_with_status(e, o))
                            .collect::<Vec<_>>()
                    })
                    .await
                    .unwrap_or_default();
                snapshot.push(
                    json!({"channel": "userHistoricalOrders", "data": {"isSnapshot": true, "user": user.as_str(), "orderHistory": rows}})
                        .to_string(),
                );
                Kind::History {
                    changed: Vec::new(),
                }
            }
            Subscription::FastAssetCtxs => {
                let fast = self.state.market.fast_asset_ctxs();
                if !fast.can_connect() && fast.snapshot().is_none() {
                    // A replay has no upstream to relay.
                    self.out
                        .push(frame(&ServerMessage::invalid_subscription(&sub)));
                    return Flow::Continue;
                }
                fast.start();
                Kind::Fast {
                    due: now,
                    sent: None,
                }
            }
            Subscription::AllDexsAssetCtxs => {
                let relay = self.state.market.all_dexs_asset_ctxs();
                if !relay.can_connect() && relay.latest().is_none() {
                    self.out
                        .push(frame(&ServerMessage::invalid_subscription(&sub)));
                    return Flow::Continue;
                }
                relay.start();
                // Mainnet's first frame is the current state; send the latest one now if there
                // is one, else the first that arrives.
                let seq = match relay.latest() {
                    Some((seq, text)) => {
                        snapshot.push(text.to_string());
                        seq
                    }
                    None => 0,
                };
                Kind::Relay { seq }
            }
            // Live: acknowledged and quiet. Mainnet acknowledged it and sent nothing for 90 s
            // (2026-12-16), so its update frames have not been seen to mirror. New and settled
            // outcomes reach the engine through `outcomeMeta` polling instead. A replay has no
            // upstream and refuses it, as for the relayed channels.
            Subscription::OutcomeMetaUpdates => {
                if !self.state.market.fast_asset_ctxs().can_connect() {
                    self.out
                        .push(frame(&ServerMessage::invalid_subscription(&sub)));
                    return Flow::Continue;
                }
                Kind::Plain
            }
        };
        self.out.push(frame(&ServerMessage::SubscriptionResponse(
            SubscriptionAck {
                method: SubscriptionMethod::Subscribe,
                subscription: sub.clone(),
            },
        )));
        self.out.append(&mut snapshot);
        let immediate =
            matches!(&kind, Kind::Timed { due } | Kind::Fast { due, .. } if *due <= now);
        self.subs.push(Sub { sub, key, kind });
        if immediate {
            // The on-subscribe snapshot of a timed channel; snapshots do not count as activity.
            let deadline = self.deadline;
            self.push_timed(Duration::ZERO).await;
            self.deadline = deadline;
        }
        Flow::Continue
    }

    async fn seen(&self, user: &str) {
        self.state.note_user(user).await;
    }

    /// Upstream's most recent trades of `coin`, oldest first. Empty when upstream has none or
    /// cannot be reached.
    async fn upstream_trades(&self, coin: &str) -> Vec<WsTrade> {
        let request = json!({"type": "recentTrades", "coin": coin});
        let up = self
            .state
            .market
            .upstream(&request, Duration::from_secs(1))
            .await;
        if up.status != 200 {
            return Vec::new();
        }
        let mut trades: Vec<WsTrade> = serde_json::from_slice(&up.body).unwrap_or_default();
        trades.sort_by_key(trade_key);
        trades
    }

    /// One aggregated book from upstream, cached for `ttl` across connections.
    async fn poll_book(&self, request: &Value, ttl: Duration, fast: bool) -> Option<L2Book> {
        let up = self.state.market.upstream(request, ttl).await;
        if up.status != 200 {
            return None;
        }
        let mut book: L2Book = serde_json::from_slice(&up.body).ok()?;
        // The `/info` answer carries `spread`; the documented websocket frames do not (whether
        // aggregated frames do is unverified).
        book.spread = None;
        if fast {
            for side in &mut book.levels {
                side.truncate(5);
            }
        }
        book.fast = fast;
        Some(book)
    }

    /// Pushes the polled aggregated books that are due.
    async fn push_polled(&mut self, idle: Duration) {
        let now = Instant::now();
        let mut due = Vec::new();
        for (i, s) in self.subs.iter_mut().enumerate() {
            if let Kind::Polled {
                request,
                every,
                due: at,
                fast,
                ..
            } = &mut s.kind
                && *at <= now
            {
                *at = now + *every;
                due.push((i, request.clone(), *every, *fast));
            }
        }
        for (i, request, every, fast) in due {
            let Some(book) = self.poll_book(&request, every, fast).await else {
                continue;
            };
            let Some(Sub {
                kind: Kind::Polled { last, l2, .. },
                ..
            }) = self.subs.get_mut(i)
            else {
                continue;
            };
            let text = if *l2 {
                last.as_ref()
                    .and_then(|prev| book_diff(prev, &book))
                    .map(|diff| frame(&ServerMessage::L2(L2Data::Update(diff))))
            } else if last.as_ref().is_none_or(|prev| prev.time != book.time) {
                Some(frame(&ServerMessage::L2Book(book.clone())))
            } else {
                None
            };
            *last = Some(book);
            if let Some(text) = text {
                self.stream(text, idle);
            }
        }
    }

    async fn initial_candle(&self, coin: &str, interval: CandleInterval) -> Option<Candle> {
        if self.state.market.is_replay() {
            return None;
        }
        let now = self.state.wall_ms();
        let start = now - now % candles::interval_ms(interval);
        let request = json!({"type": "candleSnapshot", "req": {
            "coin": coin, "interval": interval, "startTime": start, "endTime": now}});
        let up = self.state.market.upstream(&request, Duration::ZERO).await;
        serde_json::from_slice::<Vec<Candle>>(&up.body)
            .ok()?
            .into_iter()
            .next_back()
    }

    fn on_note(&mut self, note: &MarketNote, idle: Duration) {
        let cache = self.state.market.cache().clone();
        let mut frames = Vec::new();
        for s in &mut self.subs {
            match (&s.sub, &mut s.kind, note) {
                (
                    Subscription::L2Book { coin, fast, .. },
                    Kind::L2Book {
                        last_time,
                        last_push,
                    },
                    MarketNote::Book(c),
                ) if c == coin => {
                    let Some(book) = l2_frame(&cache, coin, *fast) else {
                        continue;
                    };
                    // The slow channel relays upstream's own ~12 s frames; when the feed keeps
                    // none, the current book is sent at that cadence instead.
                    let relayed = cache.coin(coin).is_some_and(|x| x.l2_book_frame.is_some());
                    let due = *fast || relayed || last_push.elapsed() >= L2BOOK_INTERVAL;
                    if due && book.time != *last_time {
                        *last_time = book.time;
                        *last_push = Instant::now();
                        frames.push(frame(&ServerMessage::L2Book(book)));
                    }
                }
                (Subscription::L2 { c: coin, .. }, Kind::L2 { last }, MarketNote::Book(c))
                    if c == coin =>
                {
                    let Some(mut book) = cache.coin(coin).and_then(|x| x.book) else {
                        continue;
                    };
                    book.coin.clone_from(coin);
                    match last.as_ref() {
                        Some(prev) => {
                            if let Some(diff) = book_diff(prev, &book) {
                                frames.push(frame(&ServerMessage::L2(L2Data::Update(diff))));
                            }
                        }
                        None => {
                            let mut first = book.clone();
                            info::fill_order_counts(&mut first);
                            frames.push(frame(&ServerMessage::L2(L2Data::Snapshot(first))));
                        }
                    }
                    *last = Some(book);
                }
                (Subscription::Bbo { coin }, Kind::Bbo { last }, MarketNote::Bbo(c))
                    if c == coin =>
                {
                    if let Some(bbo) = cache.bbo(coin) {
                        let text = frame(&ServerMessage::Bbo(bbo));
                        if text != *last {
                            last.clone_from(&text);
                            frames.push(text);
                        }
                    }
                }
                (Subscription::Trades { coin }, Kind::Trades { last }, MarketNote::Trade(c))
                    if c == coin =>
                {
                    let trades = new_trades(&cache.recent_trades(coin), last);
                    if !trades.is_empty() {
                        frames.push(frame(&ServerMessage::Trades(trades)));
                    }
                }
                (
                    Subscription::Candle { coin, interval },
                    Kind::Candle { last, current },
                    MarketNote::Trade(c),
                ) if c == coin => {
                    let trades = new_trades(&cache.recent_trades(coin), last);
                    if trades.is_empty() {
                        continue;
                    }
                    for t in &trades {
                        candles::update_candle(current, coin, *interval, t);
                    }
                    if let Some(candle) = current {
                        frames.push(frame(&ServerMessage::Candle(candle.clone())));
                    }
                }
                _ => {}
            }
        }
        for f in frames {
            self.stream(f, idle);
        }
    }

    fn on_effects(&mut self, batch: &Arc<EffectBatch>, idle: Duration) {
        let mut frames = Vec::new();
        for s in &mut self.subs {
            match (&s.sub, &mut s.kind) {
                (Subscription::OrderUpdates { user }, _) => {
                    let updates: Vec<_> = batch
                        .effects
                        .iter()
                        .filter_map(|e| match e {
                            Effect::OrderUpdate { order } if order.account == user.as_str() => {
                                Some(format::order_update(order))
                            }
                            _ => None,
                        })
                        .collect();
                    if !updates.is_empty() {
                        frames.push(frame(&ServerMessage::OrderUpdates(updates)));
                    }
                }
                (Subscription::UserFills { user, .. }, _) => {
                    let fills = fills_of(batch, user.as_str());
                    if !fills.is_empty() {
                        frames.push(frame(&ServerMessage::UserFills(WsUserFills {
                            is_snapshot: false,
                            user: user.as_str().to_string(),
                            fills,
                        })));
                    }
                }
                (Subscription::UserEvents { user }, _) => {
                    let fills = fills_of(batch, user.as_str());
                    if !fills.is_empty() {
                        frames.push(frame(&ServerMessage::User(UserEvent::Fills(fills))));
                    }
                    let cancels = non_user_cancels(batch, user.as_str());
                    if !cancels.is_empty() {
                        frames.push(frame(&ServerMessage::User(UserEvent::NonUserCancel(
                            cancels,
                        ))));
                    }
                    for e in &batch.effects {
                        match e {
                            Effect::Funding { account, payment } if account == user.as_str() => {
                                frames.push(frame(&ServerMessage::User(UserEvent::Funding(
                                    format::ws_funding(payment),
                                ))));
                            }
                            Effect::Liquidation { account, event } if account == user.as_str() => {
                                frames.push(frame(&ServerMessage::User(UserEvent::Liquidation(
                                    format::ws_liquidation(event),
                                ))));
                            }
                            _ => {}
                        }
                    }
                }
                (Subscription::UserFundings { user }, _) => {
                    let fundings: Vec<_> = batch
                        .effects
                        .iter()
                        .filter_map(|e| match e {
                            Effect::Funding { account, payment } if account == user.as_str() => {
                                Some(format::ws_funding(payment))
                            }
                            _ => None,
                        })
                        .collect();
                    if !fundings.is_empty() {
                        frames.push(frame(&ServerMessage::UserFundings(WsUserFundings {
                            is_snapshot: false,
                            user: user.as_str().to_string(),
                            fundings,
                        })));
                    }
                }
                (Subscription::UserTwapSliceFills { user }, _) => {
                    let fills: Vec<Value> = batch
                        .effects
                        .iter()
                        .filter_map(|e| match e {
                            Effect::Fill { account, fill } if account == user.as_str() => fill
                                .twap_id
                                .map(|id| json!({"fill": format::fill(fill), "twapId": id})),
                            _ => None,
                        })
                        .collect();
                    if !fills.is_empty() {
                        frames.push(
                            json!({"channel": "userTwapSliceFills", "data": {"user": user.as_str(), "twapSliceFills": fills}})
                                .to_string(),
                        );
                    }
                }
                (Subscription::UserTwapHistory { user }, _) => {
                    let history: Vec<Value> = batch
                        .effects
                        .iter()
                        .filter_map(|e| match e {
                            Effect::TwapUpdate { account, twap } if account == user.as_str() => {
                                Some(match format::twap_ended_row(user.as_str(), twap) {
                                    Some((_, row)) => row,
                                    None => format::twap_activated_row(user.as_str(), twap),
                                })
                            }
                            _ => None,
                        })
                        .collect();
                    if !history.is_empty() {
                        frames.push(
                            json!({"channel": "userTwapHistory", "data": {"user": user.as_str(), "history": history}})
                                .to_string(),
                        );
                    }
                }
                (Subscription::TwapStates { user, .. }, Kind::Timed { due }) => {
                    // Pushed on a TWAP starting, stopping or filling a slice, and on its timer.
                    let touched = batch.effects.iter().any(|e| match e {
                        Effect::TwapUpdate { account, .. } => account == user.as_str(),
                        Effect::Fill { account, fill } => {
                            account == user.as_str() && fill.twap_id.is_some()
                        }
                        _ => false,
                    });
                    if touched {
                        *due = Instant::now();
                    }
                }
                (Subscription::UserHistoricalOrders { user }, Kind::History { changed }) => {
                    for e in &batch.effects {
                        if let Effect::OrderUpdate { order } = e
                            && order.account == user.as_str()
                            && !changed.contains(&order.oid)
                        {
                            changed.push(order.oid);
                        }
                    }
                }
                (
                    Subscription::ClearinghouseState { user, .. }
                    | Subscription::AllDexsClearinghouseState { user }
                    | Subscription::OpenOrders { user, .. }
                    | Subscription::ActiveAssetData { user, .. },
                    Kind::Timed { due },
                ) => {
                    // State channels are pushed on change as well as on their timer.
                    let touched = batch.effects.iter().any(|e| match e {
                        Effect::OrderUpdate { order } => order.account == user.as_str(),
                        Effect::Fill { account, .. }
                        | Effect::Funding { account, .. }
                        | Effect::Liquidation { account, .. } => account == user.as_str(),
                        _ => false,
                    });
                    if touched {
                        *due = Instant::now();
                    }
                }
                _ => {}
            }
        }
        for f in frames {
            self.stream(f, idle);
        }
    }

    async fn on_tick(&mut self, idle: Duration) {
        self.push_timed(idle).await;
        self.push_polled(idle).await;
        self.push_history(idle).await;
    }

    /// Sends the `userHistoricalOrders` rows of orders whose status changed.
    async fn push_history(&mut self, idle: Duration) {
        let mut work = Vec::new();
        for s in &mut self.subs {
            if let (Subscription::UserHistoricalOrders { user }, Kind::History { changed }) =
                (&s.sub, &mut s.kind)
                && !changed.is_empty()
            {
                work.push((user.as_str().to_string(), std::mem::take(changed)));
            }
        }
        for (user, oids) in work {
            let u = user.clone();
            let rows = self
                .state
                .rt
                .view(move |e| {
                    oids.iter()
                        .filter_map(|oid| {
                            e.order_status(&u, &sb_engine::OrderRef::Oid(*oid))
                                .map(|o| format::order_with_status(e, &o))
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
            if !rows.is_empty() {
                let text = json!({"channel": "userHistoricalOrders", "data": {"user": user, "orderHistory": rows}})
                    .to_string();
                self.stream(text, idle);
            }
        }
    }

    /// Sends every timed channel that is due and schedules its next push.
    async fn push_timed(&mut self, idle: Duration) {
        let now = Instant::now();
        let user_interval = Duration::from_millis(self.state.cfg.ws_user_state_interval_ms);
        // The next tick of the shared allMids clock (see `subscribe`).
        let every = self.state.cfg.ws_all_mids_interval_ms.max(1);
        let mut wait = every - self.state.wall_ms() % every;
        if wait < every / 2 {
            // Pushed a hair before the tick by the wall clock: skip to the one after, not 1 ms on.
            wait += every;
        }
        let mids_interval = Duration::from_millis(wait);
        let mut due_subs = Vec::new();
        let fast = self.state.market.fast_asset_ctxs().clone();
        let mut fast_frames = Vec::new();
        let all_dexs = self.state.market.all_dexs_asset_ctxs().latest();
        for s in &mut self.subs {
            if let Kind::Relay { seq } = &mut s.kind
                && let Some((latest, text)) = &all_dexs
                && *latest > *seq
            {
                *seq = *latest;
                fast_frames.push(text.to_string());
            }
            if let Kind::Fast { due, sent } = &mut s.kind
                && *due <= now
            {
                let Some(map) = fast.snapshot() else {
                    *due = now + FAST_ASSET_CTXS_RETRY;
                    continue;
                };
                *due = now + FAST_ASSET_CTXS_INTERVAL;
                let payload = match sent {
                    None => {
                        let full = sb_types::compress::encode(&map).ok();
                        *sent = Some(map);
                        full
                    }
                    Some(prev) => {
                        let changed = sb_feed::fast::diff(prev, &map);
                        if changed.is_empty() {
                            None
                        } else {
                            sb_types::compress::encode(&changed).ok()
                        }
                    }
                };
                if let Some(p) = payload {
                    fast_frames.push(frame(&ServerMessage::FastAssetCtxs(p)));
                }
            }
            if let Kind::Timed { due } = &mut s.kind
                && *due <= now
            {
                *due = now
                    + match &s.sub {
                        Subscription::AllMids { .. } => mids_interval,
                        Subscription::ActiveAssetCtx { .. } => CTX_INTERVAL,
                        Subscription::AssetCtxs { .. } => ASSET_CTXS_INTERVAL,
                        Subscription::SpotAssetCtxs => SPOT_ASSET_CTXS_INTERVAL,
                        _ => user_interval,
                    };
                due_subs.push(s.sub.clone());
            }
        }
        for text in fast_frames {
            if idle.is_zero() {
                self.out.push(text);
            } else {
                self.stream(text, idle);
            }
        }
        for sub in due_subs {
            if let Some(text) = self.timed_frame(&sub).await {
                if idle.is_zero() {
                    self.out.push(text);
                } else {
                    self.stream(text, idle);
                }
            }
        }
    }

    async fn timed_frame(&self, sub: &Subscription) -> Option<String> {
        let state = &self.state;
        match sub {
            Subscription::AllMids { dex } => {
                let request = InfoRequest::AllMids { dex: dex.clone() };
                let reply = info::handle(state, serde_json::to_value(&request).ok()?).await;
                if reply.status != 200 || reply.body.as_ref() == b"null" {
                    // An unknown dex is acked and then never sends data.
                    return None;
                }
                let body = String::from_utf8_lossy(&reply.body);
                let dex_key = match dex {
                    Some(d) => format!("\"dex\":{},", Value::String(d.clone())),
                    None => String::new(),
                };
                Some(format!(
                    r#"{{"channel":"allMids","data":{{{dex_key}"mids":{body}}}}}"#
                ))
            }
            Subscription::ActiveAssetCtx { coin } if state.market.asset(coin)?.is_spot() => {
                // spotMetaAndAssetCtxs weighs 20: re-read every second it alone would spend the
                // IP's whole 1200/min budget. The slow fields come from a read at most
                // SPOT_ASSET_CTXS_INTERVAL old; the mid, the field that moves, from the live book.
                let request = json!({"type": "spotMetaAndAssetCtxs"});
                let up = state
                    .market
                    .upstream(&request, SPOT_ASSET_CTXS_INTERVAL)
                    .await;
                let (_, ctxs): sb_types::info::SpotMetaAndAssetCtxs =
                    serde_json::from_slice(&up.body).ok()?;
                // Not aligned with the universe: join on the coin (`info.md` 4.9).
                let mut ctx = ctxs.into_iter().find(|c| c.coin == *coin)?;
                if let Some(mid) = state.market.cache().mid(coin) {
                    ctx.mid_px = Some(Num(mid.normalize()));
                }
                Some(frame(&ServerMessage::ActiveSpotAssetCtx(
                    sb_types::ws::WsActiveSpotAssetCtx {
                        coin: coin.clone(),
                        ctx,
                    },
                )))
            }
            Subscription::ActiveAssetCtx { coin } => {
                let ctx = asset_ctx(state, coin).await?;
                Some(frame(&ServerMessage::ActiveAssetCtx(WsActiveAssetCtx {
                    coin: coin.clone(),
                    ctx,
                })))
            }
            Subscription::ClearinghouseState { dex, user } => {
                let (u, d) = (user.as_str().to_string(), dex.clone());
                let cs = state
                    .rt
                    .view(move |e| format::clearinghouse_state(&e.clearinghouse_state_in(&u, &d)))
                    .await
                    .ok()?;
                Some(frame(&ServerMessage::ClearinghouseState(Box::new(
                    WsClearinghouseState {
                        dex: dex.clone(),
                        user: user.as_str().to_string(),
                        clearinghouse_state: cs,
                    },
                ))))
            }
            Subscription::OpenOrders { dex, user } => {
                let u = user.as_str().to_string();
                let d = dex.clone();
                let orders = state
                    .rt
                    .view(move |e| {
                        e.open_orders(&u)
                            .iter()
                            .filter(|o| match d.as_str() {
                                "ALL_DEXS" => true,
                                "" => !o.coin.contains(':'),
                                d => o.coin.split_once(':').is_some_and(|(p, _)| p == d),
                            })
                            .map(|o| format::frontend_order_in(e, o))
                            .collect::<Vec<_>>()
                    })
                    .await
                    .ok()?;
                Some(frame(&ServerMessage::OpenOrders(WsOpenOrders {
                    dex: dex.clone(),
                    user: user.as_str().to_string(),
                    orders,
                })))
            }
            Subscription::ActiveAssetData { user, coin } => {
                let sz_decimals = state.market.perp(coin)?.sz_decimals;
                let (u, c) = (user.as_str().to_string(), coin.clone());
                let data = state
                    .rt
                    .view(move |e| active_asset_data(e, &u, &c, sz_decimals))
                    .await
                    .ok()??;
                Some(frame(&ServerMessage::ActiveAssetData(data)))
            }
            Subscription::WebData3 { user } => {
                let dexes = state.market.cache().metas().len().max(1);
                Some(frame(&ServerMessage::WebData3(WebData3 {
                    user_state: WebData3UserState {
                        agent_address: None,
                        agent_valid_until: None,
                        cum_ledger: Num(Decimal::ZERO),
                        server_time: state.wall_ms(),
                        is_vault: false,
                        user: user.as_str().to_string(),
                    },
                    perp_dex_states: (0..dexes)
                        .map(|_| WebData3DexState {
                            total_vault_equity: Num(Decimal::ZERO),
                            perps_at_open_interest_cap: Vec::new(),
                            leading_vaults: Vec::new(),
                        })
                        .collect(),
                })))
            }
            Subscription::TwapStates { dex, user } => {
                let (u, d) = (user.as_str().to_string(), dex.clone());
                let states = state
                    .rt
                    .view(move |e| {
                        e.account(&u)
                            .map(|a| format::twap_states(&u, a, &d))
                            .unwrap_or_default()
                    })
                    .await
                    .ok()?;
                Some(
                    json!({"channel": "twapStates", "data": {"dex": dex, "user": user.as_str(), "states": states}})
                        .to_string(),
                )
            }
            Subscription::AllDexsClearinghouseState { user } => {
                // The first dex, then builder dexes alphabetically, as mainnet lists them.
                let mut names = state.market.dex_names();
                names.sort();
                let mut dexes = vec![String::new()];
                dexes.extend(names);
                let u = user.as_str().to_string();
                let states = state
                    .rt
                    .view(move |e| {
                        dexes
                            .into_iter()
                            .map(|d| {
                                let cs =
                                    format::clearinghouse_state(&e.clearinghouse_state_in(&u, &d));
                                (d, cs)
                            })
                            .collect::<Vec<_>>()
                    })
                    .await
                    .ok()?;
                Some(
                    json!({"channel": "allDexsClearinghouseState", "data": {"user": user.as_str(), "clearinghouseStates": states}})
                        .to_string(),
                )
            }
            Subscription::AssetCtxs { dex } => {
                let mut request = json!({"type": "metaAndAssetCtxs"});
                if !dex.is_empty() {
                    request["dex"] = json!(dex);
                }
                let up = state.market.upstream(&request, ASSET_CTXS_INTERVAL).await;
                if up.status != 200 {
                    return None;
                }
                let (_, ctxs): (Value, Value) = serde_json::from_slice(&up.body).ok()?;
                Some(
                    json!({"channel": "assetCtxs", "data": {"dex": dex, "ctxs": ctxs}}).to_string(),
                )
            }
            Subscription::SpotAssetCtxs => {
                let request = json!({"type": "spotMetaAndAssetCtxs"});
                let up = state
                    .market
                    .upstream(&request, SPOT_ASSET_CTXS_INTERVAL)
                    .await;
                if up.status != 200 {
                    return None;
                }
                let (_, ctxs): (Value, Value) = serde_json::from_slice(&up.body).ok()?;
                Some(json!({"channel": "spotAssetCtxs", "data": ctxs}).to_string())
            }
            Subscription::SpotState { user, .. } => {
                let u = user.as_str().to_string();
                let spot_state = state
                    .rt
                    .view(move |e| format::spot_clearinghouse_state(e, &u))
                    .await
                    .ok()?;
                Some(frame(&ServerMessage::SpotState(WsSpotState {
                    user: user.as_str().to_string(),
                    spot_state,
                })))
            }
            _ => None,
        }
    }
}

/// The `nonUserCancel` entries of a batch for `user`: orders the system canceled
/// (`policy::non_user_cancel`), in effect order (websocket.md 5.15).
fn non_user_cancels(batch: &EffectBatch, user: &str) -> Vec<sb_types::ws::NonUserCancel> {
    batch
        .effects
        .iter()
        .filter_map(|e| match e {
            Effect::OrderUpdate { order }
                if order.account == user && sb_engine::policy::non_user_cancel(order.status) =>
            {
                Some(format::non_user_cancel(order))
            }
            _ => None,
        })
        .collect()
}

fn fills_of(batch: &EffectBatch, user: &str) -> Vec<sb_types::common::Fill> {
    batch
        .effects
        .iter()
        .filter_map(|e| match e {
            Effect::Fill { account, fill } if account == user => Some(format::fill(fill)),
            _ => None,
        })
        .collect()
}

/// The `l2Book` frame for a coin: upstream's own slow-channel frame when the feed keeps one
/// (20 levels with order counts), else the diff-maintained book; five levels when `fast`.
fn l2_frame(cache: &sb_feed::MarketCache, coin: &str, fast: bool) -> Option<L2Book> {
    let c = cache.coin(coin)?;
    let mut book = if fast {
        c.book?
    } else {
        c.l2_book_frame.or(c.book)?
    };
    info::fill_order_counts(&mut book);
    if fast {
        for side in &mut book.levels {
            side.truncate(5);
        }
    }
    book.fast = fast;
    Some(book)
}

/// The trades after `last` in the cache's list (oldest first), advancing `last`.
fn new_trades(all: &[WsTrade], last: &mut (u64, u64)) -> Vec<WsTrade> {
    let start = match all.iter().rposition(|t| trade_key(t) == *last) {
        Some(i) => i + 1,
        None => all
            .iter()
            .position(|t| t.time > last.0)
            .unwrap_or(all.len()),
    };
    let fresh = all[start..].to_vec();
    if let Some(t) = fresh.last() {
        *last = trade_key(t);
    }
    fresh
}

/// The perp context of a coin: the feed's latest, else the coin's row of `metaAndAssetCtxs`
/// (the only source in a replay, whose recordings carry no context frames).
async fn asset_ctx(state: &Shared, coin: &str) -> Option<PerpAssetCtx> {
    if let Some(ctx) = state.market.cache().ctx(coin) {
        return Some(ctx);
    }
    let dex = coin.split_once(':').map(|(d, _)| d);
    let request = match dex {
        Some(d) => json!({"type": "metaAndAssetCtxs", "dex": d}),
        None => json!({"type": "metaAndAssetCtxs"}),
    };
    let up = state
        .market
        .upstream(&request, Duration::from_secs(1))
        .await;
    let (meta, ctxs): sb_types::info::MetaAndAssetCtxs = serde_json::from_slice(&up.body).ok()?;
    let index = meta.universe.iter().position(|a| a.name == coin)?;
    ctxs.into_iter().nth(index)
}

/// The upstream `l2Book` request for an aggregated book, `None` for parameters mainnet refuses
/// (`nSigFigs` 2-5, `mantissa` 2 or 5 and only with `nSigFigs: 5`; 1 is the default).
fn aggregated_request(coin: &str, n_sig_figs: Option<u8>, mantissa: Option<u8>) -> Option<Value> {
    let mantissa = mantissa.filter(|m| *m != 1);
    match (n_sig_figs, mantissa) {
        (Some(5), Some(m @ (2 | 5))) => {
            Some(json!({"type": "l2Book", "coin": coin, "nSigFigs": 5, "mantissa": m}))
        }
        (Some(n @ 2..=5), None) => Some(json!({"type": "l2Book", "coin": coin, "nSigFigs": n})),
        _ => None,
    }
}

/// The `l2` diff from `prev` to `next` (`websocket.md` 5.3): per side, the indexes of `prev`
/// levels whose price is gone, then every `next` level that is new or resized. `None` when
/// nothing changed.
fn book_diff(prev: &L2Book, next: &L2Book) -> Option<L2Diff> {
    let mut l: [Vec<L2DiffLevel>; 2] = [Vec::new(), Vec::new()];
    let mut r: [Vec<u32>; 2] = [Vec::new(), Vec::new()];
    for side in 0..2 {
        let (old, new) = (&prev.levels[side], &next.levels[side]);
        for (i, level) in old.iter().enumerate() {
            if !new.iter().any(|n| n.px == level.px) {
                r[side].push(u32::try_from(i).unwrap_or(u32::MAX));
            }
        }
        for level in new {
            if !old.iter().any(|o| o.px == level.px && o.sz == level.sz) {
                l[side].push(L2DiffLevel {
                    p: level.px,
                    s: level.sz,
                });
            }
        }
    }
    if l.iter().all(Vec::is_empty) && r.iter().all(Vec::is_empty) {
        return None;
    }
    Some(L2Diff {
        c: next.coin.clone(),
        t: next.time,
        l,
        r,
    })
}

/// `activeAssetData` for one user and perp. `availableToTrade` is the free margin (account
/// value less margin in use) on both sides; `maxTradeSzs` is that margin times the coin's
/// leverage at the mark price, rounded down to the size decimals, plus the position on the side
/// that reduces it. Mainnet's exact formula (margin tiers, the closing side) is not measured.
pub(crate) fn active_asset_data(
    e: &sb_engine::Engine,
    user: &str,
    coin: &str,
    sz_decimals: u32,
) -> Option<WsActiveAssetData> {
    let mark = e.reference_px(coin)?;
    let leverage = e.leverage_of(user, coin);
    let cs = e.clearinghouse_state(user);
    let free =
        (cs.margin_summary.account_value - cs.margin_summary.total_margin_used).max(Decimal::ZERO);
    let szi = e
        .account(user)
        .and_then(|a| a.positions.get(coin))
        .map_or(Decimal::ZERO, |p| p.szi);
    let opening = if mark.is_zero() {
        Decimal::ZERO
    } else {
        free * Decimal::from(leverage) / mark
    };
    let round = |d: Decimal| {
        d.round_dp_with_strategy(sz_decimals, rust_decimal::RoundingStrategy::ToZero)
            .normalize()
    };
    let buy = round(opening + (-szi).max(Decimal::ZERO));
    let sell = round(opening + szi.max(Decimal::ZERO));
    let leverage = if e.is_isolated(user, coin) {
        Leverage::Isolated {
            value: leverage,
            raw_usd: Num(e
                .account(user)
                .and_then(|a| a.positions.get(coin))
                .map_or(Decimal::ZERO, |p| p.iso_raw_usd)),
        }
    } else {
        Leverage::Cross { value: leverage }
    };
    let free = Num(free.round_dp(6).normalize());
    Some(WsActiveAssetData {
        user: user.to_string(),
        coin: coin.to_string(),
        leverage,
        max_trade_szs: [Num(buy), Num(sell)],
        available_to_trade: [free, free],
        mark_px: Num(mark.normalize()),
    })
}

/// Whether a market subscription is refused with an error frame: the coin is unknown, or no
/// more coins can be followed. A known coin whose book is late or old is still subscribed; its
/// frames start once the book is current (as on mainnet, where a quiet book can be silent).
fn refused(r: Result<(), MarketError>) -> bool {
    matches!(
        r,
        Err(MarketError::UnknownCoin(_) | MarketError::Unavailable { .. })
    )
}
