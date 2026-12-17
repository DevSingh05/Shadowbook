//! The frame-to-event logic shared by the live feed and replay.
//!
//! [`FeedCore`] does no I/O and never reads a clock: the caller passes the local receive time of
//! every frame and of every poll (wall-clock ms when live, the recorded `recv_ms` in replay), so
//! the same input always produces the same events.
//!
//! # Ordering and the delay it costs
//!
//! Frames of one coin arrive on three channels and are not guaranteed to arrive in exchange-time
//! order. Every event is therefore held for [`CoreConfig::reorder_delay_ms`] (150 ms by default)
//! after its frame was received and released in `(time, kind)` order, where kind is trades, then
//! bbo, then book. That hold is the only delay the feed adds.
//!
//! An event that still arrives after a later one of the same coin was released cannot be
//! delivered in order. A stale `Bbo` or `Book` is dropped (a newer state is already out); a
//! trade is never dropped but re-stamped with the coin's last emitted time. Both are counted in
//! [`CoreStats`].

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashSet, VecDeque};

use rust_decimal::Decimal;
use sb_core::l4::Applied;
use sb_core::{AssetMeta, BookOrder, L4Book, Level, MarketEvent, OrderChange, OrderDiff, Side};
use sb_types::common::L2Book;
use sb_types::ws::{
    L2Data, L2Diff, L4Data, L4Snapshot, L4Updates, RawBookDiff, ServerMessage, Subscription,
    SubscriptionMethod, WsBbo, WsTrade,
};

use crate::book::BookState;
use crate::cache::MarketCache;
use crate::config::CoreConfig;

/// Trades in the on-subscribe snapshot of the `trades` channel.
pub const TRADES_SNAPSHOT_LEN: usize = 30;
/// `(time, tid)` keys remembered per coin for de-duplication and reconnect backfill.
const SEEN_TRADES: usize = 4096;
/// Earlier book states kept per coin to verify `l2Book` frames that arrive late.
const BOOK_HISTORY: usize = 4;
/// `l2Book` frames that may wait for their diff.
const MAX_PENDING_VERIFY: usize = 4;
/// Width of one bucket of the two-bucket lag window, ms.
const LAG_BUCKET_MS: u64 = 60_000;

const RANK_TRADE: u8 = 0;
const RANK_BBO: u8 = 1;
const RANK_BOOK: u8 = 2;
const RANK_GAP: u8 = 3;
const RANK_CTX: u8 = 4;
const RANK_FUNDING: u8 = 5;

/// Something the caller has to act on or may want to know after a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// The coin's book can no longer be trusted. Resubscribe its `l2` channel to get a fresh
    /// snapshot. A `Gap` event has been queued.
    ResyncBook {
        /// Coin to resync.
        coin: String,
        /// What went wrong.
        reason: String,
    },
    /// The coin went silent. Resubscribe all its channels. A `Gap` event has been queued.
    ResyncCoin {
        /// Coin to resync.
        coin: String,
        /// What went wrong.
        reason: String,
    },
    /// A book snapshot arrived: the coin is live.
    BookSnapshot {
        /// Coin that is now in sync.
        coin: String,
    },
    /// The server answered a ping.
    Pong,
    /// The server sent an `error` frame (the connection stays open).
    UpstreamError(String),
}

/// Counters describing what the core has seen and done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoreStats {
    /// Frames handed in.
    pub frames: u64,
    /// Frames that did not parse as a known server message.
    pub unparsed_frames: u64,
    /// Events released.
    pub events: u64,
    /// `Book` events released.
    pub books: u64,
    /// `Bbo` events released.
    pub bbos: u64,
    /// `Trade` events released.
    pub trades: u64,
    /// `AssetCtx` events released.
    pub ctxs: u64,
    /// `Clock` events emitted.
    pub clocks: u64,
    /// `Gap` events emitted.
    pub gaps: u64,
    /// Non-state events (trades, contexts, funding, gaps) that arrived after a later event of
    /// their coin and were re-stamped with the coin's last emitted time.
    pub late_retimed: u64,
    /// `Bbo`/`Book` events dropped because a later event of the coin was already out.
    pub late_states_dropped: u64,
    /// Events released with the same time as, but an earlier kind than, the coin's previous
    /// event (a trade after the bbo of its block): the frame arrived later than the hold.
    pub kind_inversions: u64,
    /// Events re-stamped up to the time of an earlier `Clock`.
    pub clock_retimed: u64,
    /// Diffs not newer than the book they would apply to.
    pub stale_diffs_dropped: u64,
    /// Diffs ignored while waiting for a snapshot.
    pub diffs_while_awaiting: u64,
    /// Books declared broken (bad diff or divergence from `l2Book`).
    pub book_resyncs: u64,
    /// `l2Book` frames that matched the diff-maintained book.
    pub verifications_ok: u64,
    /// `l2Book` frames that did not match.
    pub verifications_failed: u64,
    /// `l2Book` frames that could not be compared (no state for their time).
    pub verifications_skipped: u64,
    /// Trades recovered from the snapshot after a reconnect.
    pub backfilled_trades: u64,
    /// Streamed trades seen twice.
    pub duplicate_trades: u64,
    /// Coins declared stale.
    pub stale_coins: u64,
    /// `error` frames from upstream.
    pub upstream_errors: u64,
    /// Order-level diffs about an order the snapshot did not have (or with no side known).
    pub l4_unknown_orders: u64,
}

struct Held {
    time: u64,
    rank: u8,
    seq: u64,
    due: u64,
    /// Re-stamp instead of dropping when late (book snapshots after a resync).
    keep_if_late: bool,
    event: MarketEvent,
}

impl Held {
    fn key(&self) -> (u64, u8, u64) {
        (self.time, self.rank, self.seq)
    }
}
impl PartialEq for Held {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl Eq for Held {}
impl PartialOrd for Held {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Held {
    /// Reversed, so the `BinaryHeap` pops the smallest key first.
    fn cmp(&self, other: &Self) -> Ordering {
        other.key().cmp(&self.key())
    }
}

/// Exactly the three reachable states of docs/formal/FeedBookSync.tla.
/// Only a resync can adopt a tick-aligned full l2Book frame. After a
/// disconnect the on-subscribe frame has unknown alignment.
#[derive(Default)]
enum BookSync {
    #[default]
    NoBook,
    Synced(BookState),
    Resyncing {
        since_ms: u64,
    },
}

enum BookAction {
    Snapshot(BookState),
    Diverged(u64),
    ResyncTimeout(u64),
    Disconnected,
    Stale,
}

#[derive(Default)]
struct CoinState {
    sync: BookSync,
    history: VecDeque<BookState>,
    pending_verify: Vec<L2Book>,
    /// The next `trades` frame is the on-subscribe snapshot.
    trades_snapshot_pending: bool,
    /// A trades snapshot was seen before, so the next one is a reconnect backfill.
    had_trades_snapshot: bool,
    seen: HashSet<(u64, u64)>,
    seen_order: VecDeque<(u64, u64)>,
    last_trade_time: u64,
    max_seen_time: u64,
    last_frame_local_ms: u64,
    /// The order-level book, when the coin is fed by `l4Book` frames.
    l4: Option<L4Book>,
}

impl CoinState {
    fn new(now_ms: u64) -> Self {
        Self {
            trades_snapshot_pending: true,
            last_frame_local_ms: now_ms,
            ..Self::default()
        }
    }

    fn mark_seen(&mut self, key: (u64, u64)) -> bool {
        if !self.seen.insert(key) {
            return false;
        }
        self.seen_order.push_back(key);
        if self.seen_order.len() > SEEN_TRADES
            && let Some(old) = self.seen_order.pop_front()
        {
            self.seen.remove(&old);
        }
        true
    }

    fn transition(&mut self, action: BookAction) {
        use BookAction::*;
        self.sync = match action {
            Snapshot(book) => BookSync::Synced(book),
            Diverged(since_ms) if matches!(self.sync, BookSync::Synced(_)) => {
                BookSync::Resyncing { since_ms }
            }
            ResyncTimeout(since_ms) if matches!(self.sync, BookSync::Resyncing { .. }) => {
                BookSync::Resyncing { since_ms }
            }
            Disconnected | Stale => BookSync::NoBook,
            Diverged(_) | ResyncTimeout(_) => return,
        };
        self.history.clear();
        self.pending_verify.clear();
    }
}

fn level(l: &sb_types::common::Level) -> Level {
    Level {
        px: l.px.get(),
        sz: l.sz.get(),
        n: l.n,
    }
}

fn set_time(event: &mut MarketEvent, t: u64) {
    match event {
        MarketEvent::Meta { time_ms, .. }
        | MarketEvent::Book { time_ms, .. }
        | MarketEvent::Bbo { time_ms, .. }
        | MarketEvent::Trade { time_ms, .. }
        | MarketEvent::AssetCtx { time_ms, .. }
        | MarketEvent::FundingSettlement { time_ms, .. }
        | MarketEvent::Gap { time_ms, .. }
        | MarketEvent::OrderBook { time_ms, .. }
        | MarketEvent::OrderDiffs { time_ms, .. }
        | MarketEvent::OutcomeSettled { time_ms, .. }
        | MarketEvent::Clock { time_ms } => *time_ms = t,
    }
}

/// The deterministic heart of the feed: frames in, ordered [`MarketEvent`]s out.
pub struct FeedCore {
    cfg: CoreConfig,
    cache: MarketCache,
    coins: BTreeMap<String, CoinState>,
    /// Frames for coins that were not announced with [`FeedCore::add_coin`] are ignored.
    tracked_only: bool,
    heap: BinaryHeap<Held>,
    seq: u64,
    /// Per coin: time and kind rank of the last released event.
    watermarks: BTreeMap<String, (u64, u8)>,
    clock_floor: u64,
    global_last: u64,
    global_max_seen: u64,
    last_emit_local_ms: Option<u64>,
    lag_bucket_start: u64,
    lag_cur: Option<i64>,
    lag_prev: Option<i64>,
    stats: CoreStats,
}

impl FeedCore {
    /// A core that starts tracking a coin the first time a frame names it (replay).
    pub fn new(cfg: CoreConfig, cache: MarketCache) -> Self {
        Self {
            cfg,
            cache,
            coins: BTreeMap::new(),
            tracked_only: false,
            heap: BinaryHeap::new(),
            seq: 0,
            watermarks: BTreeMap::new(),
            clock_floor: 0,
            global_last: 0,
            global_max_seen: 0,
            last_emit_local_ms: None,
            lag_bucket_start: 0,
            lag_cur: None,
            lag_prev: None,
            stats: CoreStats::default(),
        }
    }

    /// A core that ignores frames of coins not announced with [`FeedCore::add_coin`], so
    /// frames still in flight after an unsubscribe cannot revive a coin (live).
    pub fn tracked_only(cfg: CoreConfig, cache: MarketCache) -> Self {
        Self {
            tracked_only: true,
            ..Self::new(cfg, cache)
        }
    }

    /// The cache this core writes to.
    pub fn cache(&self) -> &MarketCache {
        &self.cache
    }

    /// Counters so far.
    pub fn stats(&self) -> &CoreStats {
        &self.stats
    }

    /// Coins currently tracked.
    pub fn coins(&self) -> Vec<String> {
        self.coins.keys().cloned().collect()
    }

    /// Whether the coin's book is in sync with upstream.
    pub fn is_in_sync(&self, coin: &str) -> bool {
        self.coins
            .get(coin)
            .is_some_and(|c| matches!(c.sync, BookSync::Synced(_)))
    }

    /// Starts tracking a coin (call when its subscriptions are sent).
    pub fn add_coin(&mut self, coin: &str, now_ms: u64) {
        match self.coins.get_mut(coin) {
            Some(st) => st.last_frame_local_ms = now_ms,
            None => {
                self.coins.insert(coin.to_string(), CoinState::new(now_ms));
            }
        }
    }

    /// Stops tracking a coin and drops its cache entry. Events already queued still come out.
    pub fn remove_coin(&mut self, coin: &str) {
        self.coins.remove(coin);
        self.cache.remove(coin);
    }

    // ----------------------------------------------------------------------------------------
    // Input
    // ----------------------------------------------------------------------------------------

    /// Handles one text frame received at local time `now_ms`.
    pub fn on_frame(&mut self, now_ms: u64, text: &str) -> Vec<Signal> {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) => self.on_value(now_ms, v),
            Err(_) => {
                self.stats.frames += 1;
                self.stats.unparsed_frames += 1;
                Vec::new()
            }
        }
    }

    /// Handles one frame already parsed as JSON (replay reads frames this way).
    pub fn on_value(&mut self, now_ms: u64, frame: serde_json::Value) -> Vec<Signal> {
        let is_l2 = frame.get("channel").and_then(|c| c.as_str()) == Some("l2");
        match serde_json::from_value::<ServerMessage>(frame) {
            Ok(msg) => self.on_message(now_ms, msg),
            Err(e) => {
                self.stats.frames += 1;
                self.stats.unparsed_frames += 1;
                if is_l2 {
                    // A diff we cannot read may belong to any coin (a compressed frame names
                    // its coin only inside the payload), so every book is suspect.
                    self.resync_all_books(now_ms, &format!("unreadable l2 frame: {e}"))
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// Handles one typed server message received at local time `now_ms`.
    pub fn on_message(&mut self, now_ms: u64, msg: ServerMessage) -> Vec<Signal> {
        self.stats.frames += 1;
        self.roll_lag_window(now_ms);
        let mut signals = Vec::new();
        match msg {
            ServerMessage::SubscriptionResponse(ack) => {
                if ack.method == SubscriptionMethod::Subscribe
                    && let Subscription::Trades { coin } = &ack.subscription
                    && let Some(st) = self.coins.get_mut(coin)
                {
                    st.trades_snapshot_pending = true;
                }
            }
            ServerMessage::L2(L2Data::Snapshot(book)) => {
                self.on_snapshot(now_ms, book, &mut signals)
            }
            ServerMessage::L2(L2Data::Update(diff)) => self.on_diff(now_ms, &diff, &mut signals),
            ServerMessage::L2(L2Data::Compressed(c)) => {
                match sb_types::compress::decode::<L2Diff>(&c) {
                    Ok(diff) => self.on_diff(now_ms, &diff, &mut signals),
                    Err(e) => {
                        signals = self.resync_all_books(
                            now_ms,
                            &format!("undecodable compressed l2 diff: {e}"),
                        )
                    }
                }
            }
            ServerMessage::L2Book(book) => self.on_l2_book(now_ms, book, &mut signals),
            ServerMessage::L4Book(L4Data::Snapshot(snap)) => {
                self.on_l4_snapshot(now_ms, snap, &mut signals)
            }
            ServerMessage::L4Book(L4Data::Updates(upd)) => self.on_l4_updates(now_ms, upd),
            ServerMessage::Trades(trades) => self.on_trades(now_ms, trades),
            ServerMessage::Bbo(bbo) => self.on_bbo(now_ms, bbo),
            ServerMessage::ActiveAssetCtx(ctx) => {
                if self.touch(&ctx.coin, now_ms, None) {
                    let c = &ctx.ctx;
                    let time = match self.coins.get(&ctx.coin).map(|s| s.max_seen_time) {
                        Some(t) if t > 0 => t,
                        _ => self.global_max_seen,
                    };
                    let event = MarketEvent::AssetCtx {
                        coin: ctx.coin.clone(),
                        time_ms: time,
                        mark_px: c.mark_px.get(),
                        oracle_px: c.oracle_px.get(),
                        mid_px: c.mid_px.map(|m| m.get()),
                        funding: c.funding.get(),
                        open_interest: c.open_interest.get(),
                    };
                    self.cache.update(&ctx.coin, |e| {
                        e.ctx = Some(ctx.ctx.clone());
                        e.updated_local_ms = now_ms;
                    });
                    if time > 0 {
                        self.push(now_ms, time, RANK_CTX, false, event);
                    }
                }
            }
            ServerMessage::ActiveSpotAssetCtx(ctx) => {
                // Spot has no oracle price, so there is no `AssetCtx` event; the frame still
                // proves the coin is alive. Mainnet pushes it about every second, while a quiet
                // spot or outcome book can go 20 s without a book, bbo or trade frame, so it
                // keeps the cached coin fresh: otherwise orders on it are refused as stale.
                if self.touch(&ctx.coin, now_ms, None) {
                    self.cache
                        .update(&ctx.coin, |e| e.updated_local_ms = now_ms);
                }
            }
            ServerMessage::Pong => signals.push(Signal::Pong),
            ServerMessage::Error(text) => {
                self.stats.upstream_errors += 1;
                signals.push(Signal::UpstreamError(text));
            }
            _ => {}
        }
        signals
    }

    /// Queues an hourly funding settlement. It is released at once; if later events of the coin
    /// are already out, its time is raised to the coin's last emitted time.
    pub fn on_funding(
        &mut self,
        now_ms: u64,
        coin: &str,
        time_ms: u64,
        rate: Decimal,
        oracle_px: Decimal,
    ) {
        let event = MarketEvent::FundingSettlement {
            coin: coin.to_string(),
            time_ms,
            rate,
            oracle_px,
        };
        self.push_due(now_ms, time_ms, RANK_FUNDING, false, event);
    }

    /// Builds the `Meta` event for a (re)loaded universe, stamped with the latest emitted time.
    pub fn meta_event(&mut self, now_ms: u64, assets: Vec<AssetMeta>) -> MarketEvent {
        let time_ms = if self.global_last > 0 {
            self.global_last
        } else {
            self.exchange_now(now_ms)
        };
        self.global_last = self.global_last.max(time_ms);
        self.stats.events += 1;
        MarketEvent::Meta { time_ms, assets }
    }

    /// Queues a `Gap` for one coin, stamped with the latest exchange time seen for it.
    pub fn coin_gap(&mut self, now_ms: u64, coin: &str, reason: &str) {
        let time = self
            .coins
            .get(coin)
            .map(|s| s.max_seen_time)
            .unwrap_or(0)
            .max(self.global_last);
        let event = MarketEvent::Gap {
            coin: Some(coin.to_string()),
            time_ms: time,
            reason: reason.to_string(),
        };
        self.push_due(now_ms, time, RANK_GAP, false, event);
    }

    /// The connection is up; restart the stale timers.
    pub fn on_connected(&mut self, now_ms: u64) {
        for st in self.coins.values_mut() {
            st.last_frame_local_ms = now_ms;
        }
    }

    /// The connection was lost. Flushes everything queued, marks every book out of sync, and
    /// returns the flushed events followed by a `Gap` for all coins.
    pub fn on_disconnected(&mut self, now_ms: u64, reason: &str) -> Vec<MarketEvent> {
        let mut out = self.flush();
        for st in self.coins.values_mut() {
            st.transition(BookAction::Disconnected);
            st.trades_snapshot_pending = true;
            st.last_frame_local_ms = now_ms;
        }
        self.cache.update_all(|c| {
            c.book = None;
            c.bbo = None;
        });
        self.lag_cur = None;
        self.lag_prev = None;
        let time_ms = if self.global_last > 0 {
            self.global_last
        } else {
            self.exchange_now(now_ms)
        };
        self.global_last = time_ms;
        self.stats.gaps += 1;
        self.stats.events += 1;
        out.push(MarketEvent::Gap {
            coin: None,
            time_ms,
            reason: reason.to_string(),
        });
        self.last_emit_local_ms = Some(now_ms);
        out
    }

    // ----------------------------------------------------------------------------------------
    // Output
    // ----------------------------------------------------------------------------------------

    /// Releases the events that are due at local time `now_ms`, in order. Emits a `Clock` when
    /// nothing has come out for [`CoreConfig::clock_interval_ms`].
    pub fn poll(&mut self, now_ms: u64) -> Vec<MarketEvent> {
        let mut out = Vec::new();
        while self.heap.peek().is_some_and(|h| h.due <= now_ms) {
            if let Some(held) = self.heap.pop() {
                self.release(held, &mut out);
            }
        }
        let last = *self.last_emit_local_ms.get_or_insert(now_ms);
        if !out.is_empty() {
            self.last_emit_local_ms = Some(now_ms);
        } else if now_ms.saturating_sub(last) >= self.cfg.clock_interval_ms {
            // Never run the clock past an event that is still waiting to be released.
            let mut t = self.exchange_now(now_ms);
            if let Some(head) = self.heap.peek() {
                t = t.min(head.time);
            }
            if t > self.global_last {
                self.clock_floor = t;
                self.global_last = t;
                self.stats.clocks += 1;
                self.stats.events += 1;
                out.push(MarketEvent::Clock { time_ms: t });
            }
            self.last_emit_local_ms = Some(now_ms);
        }
        out
    }

    /// The next local time at which [`FeedCore::poll`] would do something: the release of the
    /// first queued event or the next `Clock`. `None` before the first poll with nothing queued.
    pub fn next_wakeup(&self) -> Option<u64> {
        let clock = self
            .last_emit_local_ms
            .map(|t| t.saturating_add(self.cfg.clock_interval_ms.max(1)));
        let due = self.heap.peek().map(|h| h.due);
        match (clock, due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Releases everything queued regardless of the hold (end of a recording, disconnect).
    pub fn flush(&mut self) -> Vec<MarketEvent> {
        let mut out = Vec::new();
        while let Some(held) = self.heap.pop() {
            self.release(held, &mut out);
        }
        out
    }

    /// Finds coins with no frame for [`CoreConfig::stale_after_ms`] and book resyncs that got
    /// no snapshot. Only meaningful while connected.
    pub fn check_stale(&mut self, now_ms: u64) -> Vec<Signal> {
        let mut signals = Vec::new();
        let mut stale = Vec::new();
        for (coin, st) in &mut self.coins {
            let silent = now_ms.saturating_sub(st.last_frame_local_ms);
            if silent >= self.cfg.stale_after_ms {
                st.transition(BookAction::Stale);
                st.last_frame_local_ms = now_ms;
                stale.push((coin.clone(), silent));
            } else if let BookSync::Resyncing { since_ms: since } = st.sync
                && now_ms.saturating_sub(since) >= self.cfg.resync_timeout_ms
            {
                st.transition(BookAction::ResyncTimeout(now_ms));
                signals.push(Signal::ResyncBook {
                    coin: coin.clone(),
                    reason: "no snapshot after the last resync request".to_string(),
                });
            }
        }
        for (coin, silent) in stale {
            self.stats.stale_coins += 1;
            self.cache.update(&coin, |c| {
                c.book = None;
                c.bbo = None;
            });
            let reason = format!("stale stream: no data for {silent} ms");
            self.coin_gap(now_ms, &coin, &reason);
            signals.push(Signal::ResyncCoin { coin, reason });
        }
        signals
    }

    // ----------------------------------------------------------------------------------------
    // Channels
    // ----------------------------------------------------------------------------------------

    fn on_snapshot(&mut self, now_ms: u64, mut book: L2Book, signals: &mut Vec<Signal>) {
        if !self.touch(&book.coin, now_ms, Some(book.time)) {
            return;
        }
        book.fast = false;
        let state = BookState::from_snapshot(&book);
        let Some(st) = self.coins.get_mut(&book.coin) else {
            return;
        };
        st.transition(BookAction::Snapshot(state.clone()));
        self.cache.update(&book.coin, |c| {
            c.book = Some(book.clone());
            c.updated_local_ms = now_ms;
        });
        signals.push(Signal::BookSnapshot {
            coin: book.coin.clone(),
        });
        self.push_book(now_ms, &state, true);
    }

    fn on_diff(&mut self, now_ms: u64, diff: &L2Diff, signals: &mut Vec<Signal>) {
        if !self.touch_lag(&diff.c, now_ms, Some(diff.t), true) {
            return;
        }
        let Some(st) = self.coins.get_mut(&diff.c) else {
            return;
        };
        let BookSync::Synced(book) = &mut st.sync else {
            self.stats.diffs_while_awaiting += 1;
            return;
        };
        if diff.t <= book.time {
            self.stats.stale_diffs_dropped += 1;
            return;
        }
        // `l2Book` frames of ticks that had no diff describe the book as it still is.
        let mut diverged = None;
        let mut ok = 0;
        let pending = std::mem::take(&mut st.pending_verify);
        for frame in pending {
            if frame.time >= diff.t {
                st.pending_verify.push(frame);
            } else if book.matches(&frame, depth_of(&frame)) {
                ok += 1;
            } else {
                diverged = Some(frame.time);
            }
        }
        let before = book.clone();
        let applied = book.apply(diff);
        let failure = match (diverged, applied) {
            (Some(t), _) => Some(format!("book diverged from the l2Book frame at {t}")),
            (None, Err(e)) => Some(format!("l2 diff at {} did not apply: {e}", diff.t)),
            (None, Ok(())) => {
                let mut failure = None;
                let pending = std::mem::take(&mut st.pending_verify);
                for frame in pending {
                    if frame.time > diff.t {
                        st.pending_verify.push(frame);
                    } else if book.matches(&frame, depth_of(&frame)) {
                        ok += 1;
                        if !frame.fast {
                            book.adopt_counts(&frame);
                        }
                    } else {
                        failure = Some(format!(
                            "book diverged from the l2Book frame at {}",
                            frame.time
                        ));
                    }
                }
                failure
            }
        };
        self.stats.verifications_ok += ok;
        if let Some(reason) = failure {
            self.stats.verifications_failed += u64::from(!reason.starts_with("l2 diff"));
            signals.push(self.resync_book(now_ms, &diff.c, diff.t, reason));
            return;
        }
        st.history.push_back(before);
        if st.history.len() > BOOK_HISTORY {
            st.history.pop_front();
        }
        let state = book.clone();
        self.cache.update(&diff.c, |c| {
            c.book = Some(state.to_l2_book());
            c.updated_local_ms = now_ms;
        });
        self.push_book(now_ms, &state, false);
    }

    fn on_l2_book(&mut self, now_ms: u64, frame: L2Book, signals: &mut Vec<Signal>) {
        if frame.spread.is_some() {
            return; // an aggregated book says nothing about the full-precision one
        }
        if !self.touch(&frame.coin, now_ms, Some(frame.time)) {
            return;
        }
        if !frame.fast {
            self.cache
                .update(&frame.coin, |c| c.l2_book_frame = Some(frame.clone()));
        }
        let Some(st) = self.coins.get_mut(&frame.coin) else {
            return;
        };
        let depth = depth_of(&frame);
        let BookSync::Synced(book) = &mut st.sync else {
            if matches!(st.sync, BookSync::Resyncing { .. }) && !frame.fast {
                self.on_snapshot(now_ms, frame, signals);
            }
            return;
        };
        let verdict = match frame.time.cmp(&book.time) {
            Ordering::Equal => {
                let same = book.matches(&frame, depth);
                if same && !frame.fast {
                    book.adopt_counts(&frame);
                    let state = book.clone();
                    self.cache
                        .update(&frame.coin, |c| c.book = Some(state.to_l2_book()));
                }
                Some(same)
            }
            Ordering::Greater => {
                // Its diff may still be in flight. Frames of earlier ticks that are still
                // waiting had no diff (it would have arrived by now), so the book as it stands
                // is what they describe.
                let waiting = std::mem::take(&mut st.pending_verify);
                let mut verdict = None;
                for old in waiting {
                    if old.time >= frame.time {
                        st.pending_verify.push(old);
                    } else if book.matches(&old, depth_of(&old)) {
                        self.stats.verifications_ok += 1;
                    } else {
                        verdict = Some(false);
                    }
                }
                if st.pending_verify.len() >= MAX_PENDING_VERIFY {
                    st.pending_verify.remove(0);
                    self.stats.verifications_skipped += 1;
                }
                st.pending_verify.push(frame.clone());
                verdict
            }
            Ordering::Less => match st.history.iter().rev().find(|h| h.time <= frame.time) {
                Some(old) => Some(old.matches(&frame, depth)),
                None => {
                    self.stats.verifications_skipped += 1;
                    None
                }
            },
        };
        match verdict {
            Some(true) => self.stats.verifications_ok += 1,
            Some(false) => {
                self.stats.verifications_failed += 1;
                let reason = format!("book diverged from the l2Book frame at {}", frame.time);
                signals.push(self.resync_book(now_ms, &frame.coin, frame.time, reason));
            }
            None => {}
        }
    }

    /// The first `l4Book` frame: the whole order-level book. Emits it as `OrderBook`, and its
    /// aggregate as `Book`, and marks the coin in sync.
    fn on_l4_snapshot(&mut self, now_ms: u64, snap: L4Snapshot, signals: &mut Vec<Signal>) {
        if !self.touch(&snap.coin, now_ms, Some(snap.time)) {
            return;
        }
        let side = |orders: &[sb_types::ws::L4Order]| -> Vec<BookOrder> {
            orders
                .iter()
                .map(|o| BookOrder {
                    oid: o.oid,
                    px: o.limit_px.get(),
                    sz: o.sz.get(),
                })
                .collect()
        };
        let (bids, asks) = (side(&snap.levels[0]), side(&snap.levels[1]));
        let book = L4Book::from_orders(&bids, &asks);
        let state = l4_state(&snap.coin, snap.time, &book);
        let Some(st) = self.coins.get_mut(&snap.coin) else {
            return;
        };
        st.transition(BookAction::Snapshot(state.clone()));
        st.l4 = Some(book);
        self.cache.update(&snap.coin, |c| {
            c.book = Some(state.to_l2_book());
            c.updated_local_ms = now_ms;
        });
        signals.push(Signal::BookSnapshot {
            coin: snap.coin.clone(),
        });
        let event = MarketEvent::OrderBook {
            coin: snap.coin,
            time_ms: snap.time,
            bids,
            asks,
        };
        self.push(now_ms, state.time, RANK_BOOK, true, event);
        self.push_book(now_ms, &state, true);
    }

    /// One block of `l4Book` changes. Hyperliquid runs a block's cancels before any action that
    /// sends a GTC or IOC order (docs: hypercore/order-book), so cancels of orders resting before
    /// the block go out first, then the trades its fills make, top of book, the remaining
    /// diffs, and the aggregate book.
    fn on_l4_updates(&mut self, now_ms: u64, upd: L4Updates) {
        let Some(coin) = upd.book_diffs.first().map(|d| d.coin.clone()) else {
            return; // a block with no book change for this coin
        };
        if !self.touch_lag(&coin, now_ms, Some(upd.time), true) {
            return;
        }
        let Some(st) = self.coins.get_mut(&coin) else {
            return;
        };
        let Some(book) = st.l4.as_mut() else {
            self.stats.diffs_while_awaiting += 1;
            return;
        };
        let statuses: BTreeMap<u64, (&str, Option<Side>)> = upd
            .order_statuses
            .iter()
            .map(|s| (s.order.oid, (s.status.as_str(), s.order.side)))
            .collect();
        let mut cancels = Vec::new();
        let mut diffs = Vec::with_capacity(upd.book_diffs.len());
        let mut trades = Vec::new();
        let resting_before: std::collections::BTreeSet<u64> = upd
            .book_diffs
            .iter()
            .filter(|d| book.order(d.oid).is_some())
            .map(|d| d.oid)
            .collect();
        let mut unknown = 0;
        for (i, d) in upd.book_diffs.iter().enumerate() {
            let status = statuses.get(&d.oid);
            let side = d
                .side
                .or_else(|| status.and_then(|s| s.1))
                .or_else(|| book.order(d.oid).map(|o| o.0));
            let Some(side) = side else {
                unknown += 1;
                continue;
            };
            let change = match &d.raw_book_diff {
                RawBookDiff::New { sz, insert_before } => OrderChange::New {
                    sz: sz.get(),
                    insert_before: *insert_before,
                },
                // Most updates shrink an order without a trade; a partial fill comes with a
                // `filled` status for the order in the same block.
                RawBookDiff::Update { new_sz, .. } => OrderChange::Reduce {
                    new_sz: new_sz.get(),
                    filled: status.is_some_and(|s| s.0 == "filled"),
                },
                RawBookDiff::Remove => OrderChange::Reduce {
                    new_sz: Decimal::ZERO,
                    filled: status.is_some_and(|s| s.0 == "filled"),
                },
            };
            let diff = OrderDiff {
                oid: d.oid,
                side,
                px: d.px.get(),
                change,
            };
            match book.apply(&diff) {
                Applied::UnknownOrder => unknown += 1,
                Applied::Changed { removed } => {
                    if matches!(diff.change, OrderChange::Reduce { filled: true, .. })
                        && removed > Decimal::ZERO
                    {
                        // A maker fill is one trade print; ids only need to be unique per coin.
                        trades.push(MarketEvent::Trade {
                            coin: coin.clone(),
                            time_ms: upd.time,
                            px: diff.px,
                            sz: removed,
                            aggressor: side.opposite(),
                            tid: upd.height.saturating_mul(100_000).saturating_add(i as u64),
                            hash: format!("0x{:064x}", upd.height),
                        });
                    }
                }
            }
            let cancel = matches!(diff.change, OrderChange::Reduce { new_sz, filled: false } if new_sz.is_zero())
                && resting_before.contains(&diff.oid);
            if cancel {
                cancels.push(diff)
            } else {
                diffs.push(diff)
            }
        }
        let state = l4_state(&coin, upd.time, book);
        st.transition(BookAction::Snapshot(state.clone()));
        self.stats.l4_unknown_orders += unknown;
        let bbo = MarketEvent::Bbo {
            coin: coin.clone(),
            time_ms: upd.time,
            bid: state.bids.first().cloned(),
            ask: state.asks.first().cloned(),
        };
        self.cache.update(&coin, |c| {
            c.book = Some(state.to_l2_book());
            c.updated_local_ms = now_ms;
        });
        if !cancels.is_empty() {
            let event = MarketEvent::OrderDiffs {
                coin: coin.clone(),
                time_ms: upd.time,
                diffs: cancels,
            };
            self.push(now_ms, upd.time, RANK_TRADE, false, event);
        }
        for t in trades {
            self.push(now_ms, upd.time, RANK_TRADE, false, t);
        }
        self.push(now_ms, upd.time, RANK_BBO, false, bbo);
        let event = MarketEvent::OrderDiffs {
            coin,
            time_ms: upd.time,
            diffs,
        };
        self.push(now_ms, upd.time, RANK_BOOK, false, event);
        self.push_book(now_ms, &state, false);
    }

    fn on_trades(&mut self, now_ms: u64, trades: Vec<WsTrade>) {
        let Some(first) = trades.first() else { return };
        let coin = first.coin.clone();
        let newest = trades.iter().map(|t| t.time).max();
        let streamed = self
            .coins
            .get(&coin)
            .is_some_and(|s| !s.trades_snapshot_pending);
        if !self.touch_lag(&coin, now_ms, newest, streamed) {
            return;
        }
        let Some(st) = self.coins.get_mut(&coin) else {
            return;
        };
        let snapshot = std::mem::take(&mut st.trades_snapshot_pending);
        let backfill = snapshot && st.had_trades_snapshot;
        let last_before = st.last_trade_time;
        let mut fresh = Vec::new();
        for t in &trades {
            if st.mark_seen((t.time, t.tid)) {
                st.last_trade_time = st.last_trade_time.max(t.time);
                fresh.push(t.clone());
            } else if !snapshot {
                self.stats.duplicate_trades += 1;
            }
        }
        if snapshot {
            st.had_trades_snapshot = true;
        }
        let keep = self.cfg.recent_trades;
        self.cache.update(&coin, |c| {
            c.trades.extend(fresh.iter().cloned());
            while c.trades.len() > keep {
                c.trades.pop_front();
            }
            c.updated_local_ms = now_ms;
        });
        if snapshot && !backfill {
            return; // history from before we subscribed: cached, not replayed to the engine
        }
        if backfill {
            self.stats.backfilled_trades += fresh.len() as u64;
            if fresh.len() == trades.len() && trades.len() >= TRADES_SNAPSHOT_LEN {
                // No overlap with what we had: the 30-trade window did not reach back far enough.
                let reason = format!(
                    "trades between {last_before} and {} may be missing: the {TRADES_SNAPSHOT_LEN}-trade backfill window did not reach the last trade seen",
                    first.time
                );
                let event = MarketEvent::Gap {
                    coin: Some(coin.clone()),
                    time_ms: first.time,
                    reason,
                };
                self.push(now_ms, first.time, RANK_TRADE, false, event);
            }
        }
        for t in fresh {
            let event = MarketEvent::Trade {
                coin: coin.clone(),
                time_ms: t.time,
                px: t.px.get(),
                sz: t.sz.get(),
                aggressor: t.side,
                tid: t.tid,
                hash: t.hash,
            };
            self.push(now_ms, t.time, RANK_TRADE, false, event);
        }
    }

    fn on_bbo(&mut self, now_ms: u64, bbo: WsBbo) {
        if !self.touch_lag(&bbo.coin, now_ms, Some(bbo.time), true) {
            return;
        }
        let event = MarketEvent::Bbo {
            coin: bbo.coin.clone(),
            time_ms: bbo.time,
            bid: bbo.bbo[0].as_ref().map(level),
            ask: bbo.bbo[1].as_ref().map(level),
        };
        let time = bbo.time;
        self.cache.update(&bbo.coin.clone(), |c| {
            c.bbo = Some(bbo);
            c.updated_local_ms = now_ms;
        });
        self.push(now_ms, time, RANK_BBO, false, event);
    }

    // ----------------------------------------------------------------------------------------
    // Helpers
    // ----------------------------------------------------------------------------------------

    /// Records that a frame for `coin` arrived. Returns false when the coin is not tracked and
    /// the frame must be ignored.
    fn touch(&mut self, coin: &str, now_ms: u64, exchange_ms: Option<u64>) -> bool {
        self.touch_lag(coin, now_ms, exchange_ms, false)
    }

    /// As [`Self::touch`]; `streamed` marks a frame whose time is the block it was pushed for
    /// (not an on-subscribe snapshot of older state), so it can be used to measure lag.
    fn touch_lag(
        &mut self,
        coin: &str,
        now_ms: u64,
        exchange_ms: Option<u64>,
        streamed: bool,
    ) -> bool {
        if !self.coins.contains_key(coin) {
            if self.tracked_only {
                return false;
            }
            self.coins.insert(coin.to_string(), CoinState::new(now_ms));
        }
        if let Some(st) = self.coins.get_mut(coin) {
            st.last_frame_local_ms = now_ms;
            if let Some(t) = exchange_ms {
                st.max_seen_time = st.max_seen_time.max(t);
            }
        }
        if let Some(t) = exchange_ms {
            self.global_max_seen = self.global_max_seen.max(t);
        }
        if let Some(t) = exchange_ms.filter(|_| streamed) {
            let lag = i64::try_from(now_ms)
                .unwrap_or(i64::MAX)
                .saturating_sub(i64::try_from(t).unwrap_or(i64::MAX));
            self.lag_cur = Some(self.lag_cur.map_or(lag, |l| l.max(lag)));
        }
        true
    }

    fn roll_lag_window(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.lag_bucket_start) >= LAG_BUCKET_MS {
            self.lag_bucket_start = now_ms;
            if self.lag_cur.is_some() {
                self.lag_prev = self.lag_cur.take();
            }
        }
    }

    /// An estimated lower bound on the exchange time of any frame that could still arrive: local
    /// time minus the largest lag seen in the last one to two minutes minus the clock margin.
    fn exchange_now(&self, now_ms: u64) -> u64 {
        let lag = match (self.lag_cur, self.lag_prev) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => i64::try_from(self.cfg.assumed_lag_ms).unwrap_or(i64::MAX),
        };
        let lag = lag.saturating_add(i64::try_from(self.cfg.clock_margin_ms).unwrap_or(i64::MAX));
        let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
        u64::try_from(now.saturating_sub(lag)).unwrap_or(0)
    }

    fn push(&mut self, now_ms: u64, time: u64, rank: u8, keep_if_late: bool, event: MarketEvent) {
        let due = now_ms.saturating_add(self.cfg.reorder_delay_ms);
        self.seq += 1;
        self.heap.push(Held {
            time,
            rank,
            seq: self.seq,
            due,
            keep_if_late,
            event,
        });
    }

    fn push_due(
        &mut self,
        now_ms: u64,
        time: u64,
        rank: u8,
        keep_if_late: bool,
        event: MarketEvent,
    ) {
        self.seq += 1;
        self.heap.push(Held {
            time,
            rank,
            seq: self.seq,
            due: now_ms,
            keep_if_late,
            event,
        });
    }

    fn push_book(&mut self, now_ms: u64, book: &BookState, keep_if_late: bool) {
        let event = MarketEvent::Book {
            coin: book.coin.clone(),
            time_ms: book.time,
            bids: book.bids.clone(),
            asks: book.asks.clone(),
        };
        self.push(now_ms, book.time, RANK_BOOK, keep_if_late, event);
    }

    fn resync_book(&mut self, now_ms: u64, coin: &str, time: u64, reason: String) -> Signal {
        if let Some(st) = self.coins.get_mut(coin) {
            st.transition(BookAction::Diverged(now_ms));
        }
        self.cache.update(coin, |c| c.book = None);
        self.stats.book_resyncs += 1;
        let event = MarketEvent::Gap {
            coin: Some(coin.to_string()),
            time_ms: time,
            reason: reason.clone(),
        };
        self.push(now_ms, time, RANK_GAP, false, event);
        Signal::ResyncBook {
            coin: coin.to_string(),
            reason,
        }
    }

    fn resync_all_books(&mut self, now_ms: u64, reason: &str) -> Vec<Signal> {
        let coins: Vec<(String, u64)> = self
            .coins
            .iter()
            .filter(|(_, s)| matches!(s.sync, BookSync::Synced(_)))
            .map(|(c, s)| (c.clone(), s.max_seen_time))
            .collect();
        coins
            .into_iter()
            .map(|(coin, t)| self.resync_book(now_ms, &coin, t, reason.to_string()))
            .collect()
    }

    fn release(&mut self, held: Held, out: &mut Vec<MarketEvent>) {
        let mut event = held.event;
        let mut t = event.time_ms();
        if let Some(coin) = event.coin().map(str::to_string) {
            let (w, last_rank) = self.watermarks.get(&coin).copied().unwrap_or((0, 0));
            let mut rank = held.rank;
            if t < self.clock_floor {
                // Older than a `Clock` already emitted: several blocks may collapse onto the
                // clock time, so kind order within that stamp no longer means anything.
                self.stats.clock_retimed += 1;
                t = self.clock_floor;
                rank = RANK_BOOK.max(rank);
            } else if t == w && rank < last_rank && last_rank <= RANK_BOOK {
                self.stats.kind_inversions += 1;
            }
            if t < w {
                let is_state = matches!(event, MarketEvent::Book { .. } | MarketEvent::Bbo { .. });
                if is_state && !held.keep_if_late {
                    self.stats.late_states_dropped += 1;
                    return;
                }
                self.stats.late_retimed += 1;
                t = w;
            }
            self.watermarks.insert(coin, (t, rank));
        }
        set_time(&mut event, t);
        self.global_last = self.global_last.max(t);
        self.stats.events += 1;
        match &event {
            MarketEvent::Book { .. } => self.stats.books += 1,
            MarketEvent::Bbo { .. } => self.stats.bbos += 1,
            MarketEvent::Trade { .. } => self.stats.trades += 1,
            MarketEvent::AssetCtx { .. } => self.stats.ctxs += 1,
            MarketEvent::Gap { .. } => self.stats.gaps += 1,
            _ => {}
        }
        out.push(event);
    }
}

/// The visible (20-level) book of an order-level book.
fn l4_state(coin: &str, time: u64, book: &L4Book) -> BookState {
    BookState {
        coin: coin.to_string(),
        time,
        bids: book.levels(Side::Bid, crate::book::MAX_LEVELS),
        asks: book.levels(Side::Ask, crate::book::MAX_LEVELS),
    }
}

fn depth_of(frame: &L2Book) -> usize {
    if frame.fast {
        5
    } else {
        crate::book::MAX_LEVELS
    }
}
