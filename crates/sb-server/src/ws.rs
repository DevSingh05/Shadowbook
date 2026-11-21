//! `GET /ws`: subscriptions, heartbeat, the idle rule and `post` requests.
//!
//! Each connection is one task with one loop. Market channels are relayed from the feed cache
//! when the engine task reports that the cache changed; user channels are driven by engine
//! effects; periodic channels by a timer. `post` requests go to the same handlers as HTTP.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use sb_engine::Effect;
use sb_types::common::{Candle, CandleInterval, PerpAssetCtx};
use sb_types::ws::{
    ClientMessage, ServerMessage, Subscription, SubscriptionAck, SubscriptionMethod, UserEvent,
    WebData3, WebData3DexState, WebData3UserState, WsActiveAssetCtx, WsClearinghouseState,
    WsOpenOrders, WsSpotState, WsTrade, WsUserFills, WsUserFundings, WsUserNonFundingLedgerUpdates,
};
use sb_types::{InfoRequest, Num};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::format;
use crate::info;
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
}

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

/// Milliseconds of one candle of `interval`. Weeks and months use fixed-length buckets counted
/// from the epoch, which is an approximation of mainnet's calendar buckets.
fn interval_ms(interval: CandleInterval) -> u64 {
    const M: u64 = 60_000;
    match interval {
        CandleInterval::M1 => M,
        CandleInterval::M3 => 3 * M,
        CandleInterval::M5 => 5 * M,
        CandleInterval::M15 => 15 * M,
        CandleInterval::M30 => 30 * M,
        CandleInterval::H1 => 60 * M,
        CandleInterval::H2 => 120 * M,
        CandleInterval::H4 => 240 * M,
        CandleInterval::H8 => 480 * M,
        CandleInterval::H12 => 720 * M,
        CandleInterval::D1 => 1440 * M,
        CandleInterval::D3 => 3 * 1440 * M,
        CandleInterval::W1 => 7 * 1440 * M,
        CandleInterval::Mo1 => 30 * 1440 * M,
    }
}

/// Serves one websocket connection until it closes or goes idle.
pub async fn serve(socket: WebSocket, state: Shared) {
    let idle = Duration::from_millis(state.cfg.ws_idle_timeout_ms);
    let (mut sink, mut stream) = socket.split();
    let mut effects = state.rt.effects();
    let mut notes = state.rt.notes();
    let mut conn = Conn {
        state,
        subs: Vec::new(),
        deadline: Instant::now() + idle,
        out: Vec::new(),
    };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let before = conn.deadline;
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
            batch = effects.recv() => {
                match batch {
                    Ok(batch) => conn.on_effects(&batch, idle),
                    Err(RecvError::Lagged(n)) => tracing::warn!(missed = n, "websocket client lagged behind engine effects"),
                    Err(RecvError::Closed) => break,
                }
                Flow::Continue
            },
            note = notes.recv() => {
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
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(before)) => {
                let _ = sink
                    .send(Message::Close(Some(CloseFrame { code: 1000, reason: "Inactive".into() })))
                    .await;
                break;
            }
        };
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
        let now = Instant::now();
        let cache = self.state.market.cache().clone();
        let mut snapshot: Vec<String> = Vec::new();
        let kind = match &sub {
            Subscription::L2Book {
                coin,
                n_sig_figs,
                mantissa,
                fast,
            } => {
                // Aggregated books would need an upstream subscription per connection; only the
                // full-precision book the engine uses is served.
                if n_sig_figs.is_some()
                    || mantissa.is_some()
                    || self.state.market.ensure_coin(coin).await.is_err()
                {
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
            Subscription::Trades { coin } => {
                if self.state.market.ensure_coin(coin).await.is_err() {
                    return self.bad_subscription(&sub);
                }
                let mut trades = cache.recent_trades(coin);
                let last = trades.last().map(trade_key).unwrap_or((0, 0));
                let from = trades.len().saturating_sub(SNAPSHOT_ROWS);
                let trades = trades.split_off(from);
                snapshot.push(frame(&ServerMessage::Trades(trades)));
                Kind::Trades { last }
            }
            Subscription::Bbo { coin } => {
                if self.state.market.ensure_coin(coin).await.is_err() {
                    return self.bad_subscription(&sub);
                }
                Kind::Bbo {
                    last: String::new(),
                }
            }
            Subscription::Candle { coin, interval } => {
                if self.state.market.ensure_coin(coin).await.is_err() {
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
                if self.state.market.perp(coin).is_none() {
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
            Subscription::AllMids { .. } => Kind::Timed {
                due: now + Duration::from_millis(self.state.cfg.ws_all_mids_interval_ms),
            },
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
            // Channels Shadowbook does not serve: the `l2` diff stream, per-user trade limits,
            // TWAP state and the combined per-dex state.
            Subscription::L2 { .. }
            | Subscription::ActiveAssetData { .. }
            | Subscription::UserTwapSliceFills { .. }
            | Subscription::UserTwapHistory { .. }
            | Subscription::TwapStates { .. }
            | Subscription::AllDexsClearinghouseState { .. }
            | Subscription::FastAssetCtxs => {
                self.out
                    .push(frame(&ServerMessage::invalid_subscription(&sub)));
                return Flow::Continue;
            }
        };
        self.out.push(frame(&ServerMessage::SubscriptionResponse(
            SubscriptionAck {
                method: SubscriptionMethod::Subscribe,
                subscription: sub.clone(),
            },
        )));
        self.out.append(&mut snapshot);
        let immediate = matches!(&kind, Kind::Timed { due } if *due <= now);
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

    async fn initial_candle(&self, coin: &str, interval: CandleInterval) -> Option<Candle> {
        if self.state.market.is_replay() {
            return None;
        }
        let now = self.state.wall_ms();
        let start = now - now % interval_ms(interval);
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
                        update_candle(current, coin, *interval, t);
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
                (
                    Subscription::ClearinghouseState { user, .. }
                    | Subscription::OpenOrders { user, .. },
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
    }

    /// Sends every timed channel that is due and schedules its next push.
    async fn push_timed(&mut self, idle: Duration) {
        let now = Instant::now();
        let user_interval = Duration::from_millis(self.state.cfg.ws_user_state_interval_ms);
        let mids_interval = Duration::from_millis(self.state.cfg.ws_all_mids_interval_ms);
        let mut due_subs = Vec::new();
        for s in &mut self.subs {
            if let Kind::Timed { due } = &mut s.kind
                && *due <= now
            {
                *due = now
                    + match &s.sub {
                        Subscription::AllMids { .. } => mids_interval,
                        Subscription::ActiveAssetCtx { .. } => CTX_INTERVAL,
                        _ => user_interval,
                    };
                due_subs.push(s.sub.clone());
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
            Subscription::ActiveAssetCtx { coin } => {
                let ctx = asset_ctx(state, coin).await?;
                Some(frame(&ServerMessage::ActiveAssetCtx(WsActiveAssetCtx {
                    coin: coin.clone(),
                    ctx,
                })))
            }
            Subscription::ClearinghouseState { dex, user } => {
                let u = user.as_str().to_string();
                let first_dex = dex.is_empty();
                let cs = state
                    .rt
                    .view(move |e| {
                        if first_dex {
                            format::clearinghouse_state(&e.clearinghouse_state(&u))
                        } else {
                            format::empty_clearinghouse_state(e.now())
                        }
                    })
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
            Subscription::SpotState { user, .. } => {
                Some(frame(&ServerMessage::SpotState(WsSpotState {
                    user: user.as_str().to_string(),
                    spot_state: sb_types::common::SpotClearinghouseState {
                        balances: Vec::new(),
                        token_to_available_after_maintenance: None,
                    },
                })))
            }
            _ => None,
        }
    }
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
fn l2_frame(
    cache: &sb_feed::MarketCache,
    coin: &str,
    fast: bool,
) -> Option<sb_types::common::L2Book> {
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

fn update_candle(current: &mut Option<Candle>, coin: &str, interval: CandleInterval, t: &WsTrade) {
    let width = interval_ms(interval);
    let open_time = t.time - t.time % width;
    match current {
        Some(c) if c.open_time == open_time => {
            c.close = t.px;
            if t.px.get() > c.high.get() {
                c.high = t.px;
            }
            if t.px.get() < c.low.get() {
                c.low = t.px;
            }
            c.volume = Num(c.volume.get() + t.sz.get());
            c.trades += 1;
        }
        Some(c) if c.open_time > open_time => {}
        _ => {
            *current = Some(Candle {
                open_time,
                close_time: open_time + width - 1,
                coin: coin.to_string(),
                interval,
                open: t.px,
                close: t.px,
                high: t.px,
                low: t.px,
                volume: t.sz,
                trades: 1,
            });
        }
    }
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
