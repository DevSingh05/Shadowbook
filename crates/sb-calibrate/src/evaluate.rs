//! `evaluate`: replay a recording and score Shadowbook's queue estimator against real makers.
//!
//! The estimator is `sb_engine::QueueState` itself, fed exactly as `sb_engine::Engine` feeds it
//! (`Engine::sample_book`, `Engine::sample_bbo`, `Engine::on_trade`, the `Gap` handler), with the
//! book kept by `sb_engine::Market` and the market events produced from the recording by
//! `sb_feed::replay`, the same path `shadowbook serve --replay` uses. Each real order gets its own
//! estimator (no paper-vs-paper priority) and fills are not rounded to lots.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::Context;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sb_core::{L4Book, Level, MarketEvent, Side, TimeMs};
use sb_engine::market::better;
use sb_engine::{Market, QueueParams, QueueState};
use sb_feed::config::CoreConfig;
use sb_feed::replay::Replay;
use serde_json::{Value, json};

use crate::metrics::{self, Case, Outcome, Prediction, Score};

const VISIBLE_LEVELS: usize = 20;

/// One real resting maker order.
#[derive(Clone, Debug)]
pub struct RealOrder {
    pub oid: u64,
    pub side: Side,
    pub px: Decimal,
    pub orig_sz: Decimal,
    /// Placement time (`order.timestamp`).
    pub t0: TimeMs,
    /// End of the real lifetime: cancel, full fill, or the end of the recording.
    pub end: TimeMs,
    /// Maker fills inside the lifetime, `(time, sz)`.
    pub fills: Vec<(TimeMs, Decimal)>,
    /// Wallet, known only when the order has a fill (`orderUpdates` frames do not name it).
    pub maker: Option<String>,
}

impl RealOrder {
    /// Size of the real order still resting in the book state after block `t`: from its
    /// placement block until the block that cancelled or completed it.
    pub fn resting_at(&self, t: TimeMs) -> Decimal {
        if t < self.t0 || t >= self.end {
            return Decimal::ZERO;
        }
        let filled: Decimal = self.fills.iter().filter(|f| f.0 <= t).map(|f| f.1).sum();
        (self.orig_sz - filled).max(Decimal::ZERO)
    }

    /// A displayed level size as the paper twin would see it: the real order itself is in the
    /// public book at the twin's queue position, but a paper order never is, so its own resting
    /// size is taken out of every sample of its price. Without this the clamp (rule 4) can
    /// never bring the estimate below the order's own size.
    pub fn without_self(&self, displayed: Option<Decimal>, t: TimeMs) -> Option<Decimal> {
        displayed.map(|d| (d - self.resting_at(t)).max(Decimal::ZERO))
    }

    /// The order count at the price as the paper twin would see it: one fewer while the real
    /// order rests there.
    pub fn without_self_n(&self, n: Option<u32>, t: TimeMs) -> Option<u32> {
        let own = u32::from(self.resting_at(t) > Decimal::ZERO);
        n.map(|n| n.saturating_sub(own))
    }

    /// A `(size, count)` sample of the price with the real order taken out.
    fn sample(&self, shown: Option<(Decimal, u32)>, t: TimeMs) -> (Option<Decimal>, Option<u32>) {
        (
            self.without_self(shown.map(|l| l.0), t),
            self.without_self_n(shown.map(|l| l.1), t),
        )
    }

    fn outcome(&self) -> Outcome {
        Outcome {
            filled_sz: self
                .fills
                .iter()
                .map(|f| f.1)
                .sum::<Decimal>()
                .to_f64()
                .unwrap_or(0.0),
            first_fill: self.fills.first().map(|f| f.0),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct LoadStats {
    pub coin: String,
    pub first_recv_ms: u64,
    pub last_recv_ms: u64,
    pub makers: usize,
    pub trades: usize,
    pub book_events: usize,
    pub bbo_events: usize,
    pub gaps: usize,
    pub order_updates: usize,
    pub fill_rows: usize,
    pub opened: usize,
    pub excl_not_fresh: usize,
    pub excl_crossed: usize,
    pub excl_modified: usize,
    pub excl_no_book: usize,
    pub excl_inconsistent: usize,
    pub still_open_at_end: usize,
    pub included: usize,
}

fn dec(v: &Value) -> Option<Decimal> {
    Decimal::from_str(v.as_str()?).ok()
}

fn side_of(v: &Value) -> Option<Side> {
    match v.as_str()? {
        "B" => Some(Side::Bid),
        "A" => Some(Side::Ask),
        _ => None,
    }
}

struct Open {
    side: Side,
    px: Decimal,
    orig_sz: Decimal,
    t0: TimeMs,
    terminal: Option<(TimeMs, String)>,
    modified: bool,
    fresh: bool,
}

/// Reads the user frames of a recording and the market events `sb_feed::replay` makes of it.
pub fn load(path: &Path) -> anyhow::Result<(Vec<MarketEvent>, Vec<RealOrder>, LoadStats)> {
    let mut st = LoadStats::default();
    let mut opens: BTreeMap<u64, Open> = BTreeMap::new();
    let mut fills: HashMap<u64, Vec<(TimeMs, Decimal, bool)>> = HashMap::new();
    let mut makers: HashMap<u64, String> = HashMap::new();
    let reader = BufReader::new(File::open(path).with_context(|| path.display().to_string())?);
    for line in reader.lines() {
        let line = line?;
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let recv = v["recv_ms"].as_f64().unwrap_or(0.0) as u64;
        if st.first_recv_ms == 0 {
            st.first_recv_ms = recv;
        }
        st.last_recv_ms = st.last_recv_ms.max(recv);
        let msg = &v["msg"];
        match msg["channel"].as_str().unwrap_or("") {
            "sbCalibrate" => {
                st.coin = msg["data"]["coin"].as_str().unwrap_or("").to_string();
                st.makers = msg["data"]["makers"].as_array().map_or(0, Vec::len);
            }
            "orderUpdates" => {
                for u in msg["data"].as_array().into_iter().flatten() {
                    st.order_updates += 1;
                    let o = &u["order"];
                    let (Some(oid), Some(status)) = (o["oid"].as_u64(), u["status"].as_str())
                    else {
                        continue;
                    };
                    let ts = u["statusTimestamp"].as_u64().unwrap_or(0);
                    match opens.get_mut(&oid) {
                        None if status == "open" => {
                            let (Some(side), Some(px), Some(sz), Some(orig), Some(t0)) = (
                                side_of(&o["side"]),
                                dec(&o["limitPx"]),
                                dec(&o["sz"]),
                                dec(&o["origSz"]),
                                o["timestamp"].as_u64(),
                            ) else {
                                continue;
                            };
                            opens.insert(
                                oid,
                                Open {
                                    side,
                                    px,
                                    orig_sz: orig,
                                    t0,
                                    terminal: None,
                                    modified: false,
                                    fresh: sz == orig,
                                },
                            );
                        }
                        None => {}
                        Some(op) if op.terminal.is_none() => {
                            if status == "open" {
                                if dec(&o["limitPx"]) != Some(op.px) {
                                    op.modified = true;
                                }
                            } else {
                                op.terminal = Some((ts, status.to_string()));
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
            "userFills" => {
                for f in msg["data"]["fills"].as_array().into_iter().flatten() {
                    st.fill_rows += 1;
                    if let (Some(oid), Some(t), Some(sz)) =
                        (f["oid"].as_u64(), f["time"].as_u64(), dec(&f["sz"]))
                    {
                        let crossed = f["crossed"].as_bool().unwrap_or(false);
                        fills.entry(oid).or_default().push((t, sz, crossed));
                        if let Some(u) = msg["data"]["user"].as_str() {
                            makers.insert(oid, u.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut events = Vec::new();
    for ev in Replay::open(path, CoreConfig::default())? {
        let ev = ev?;
        match &ev {
            MarketEvent::Book { coin, .. } => {
                st.book_events += 1;
                if st.coin.is_empty() {
                    st.coin = coin.clone();
                }
            }
            MarketEvent::Bbo { .. } => st.bbo_events += 1,
            MarketEvent::Trade { .. } => st.trades += 1,
            MarketEvent::Gap { .. } => st.gaps += 1,
            _ => continue,
        }
        events.push(ev);
    }
    let first_book = events
        .iter()
        .find(|e| matches!(e, MarketEvent::Book { .. }))
        .map(MarketEvent::time_ms);
    let rec_end = events.last().map_or(0, MarketEvent::time_ms);

    let mut orders = Vec::new();
    for (oid, op) in opens {
        st.opened += 1;
        let mut fs = fills.remove(&oid).unwrap_or_default();
        fs.sort_by_key(|f| f.0);
        if !op.fresh {
            st.excl_not_fresh += 1;
            continue;
        }
        if fs.iter().any(|f| f.2) {
            st.excl_crossed += 1;
            continue;
        }
        if op.modified {
            st.excl_modified += 1;
            continue;
        }
        if first_book.is_none_or(|b| op.t0 <= b) || op.t0 >= rec_end {
            st.excl_no_book += 1;
            continue;
        }
        let mut end = op.terminal.as_ref().map_or(rec_end, |t| t.0).min(rec_end);
        if op.terminal.is_none() {
            st.still_open_at_end += 1;
        }
        let mut acc = Decimal::ZERO;
        let mut kept = Vec::new();
        for (t, sz, _) in fs.into_iter().filter(|f| f.0 >= op.t0) {
            if t > end {
                break;
            }
            acc += sz;
            kept.push((t, sz));
            if acc >= op.orig_sz {
                end = t;
                break;
            }
        }
        if matches!(&op.terminal, Some((_, s)) if s == "filled") && acc < op.orig_sz {
            st.excl_inconsistent += 1;
            continue;
        }
        orders.push(RealOrder {
            oid,
            side: op.side,
            px: op.px,
            orig_sz: op.orig_sz,
            t0: op.t0,
            end,
            fills: kept,
            maker: makers.get(&oid).cloned(),
        });
    }
    orders.sort_by_key(|o| (o.t0, o.oid));
    st.included = orders.len();
    Ok((events, orders, st))
}

/// The estimator's view of one real order during a replay.
struct Sim {
    idx: usize,
    q: QueueState,
    filled: Decimal,
    win_sz: Decimal,
    win_first: Option<TimeMs>,
    ext_first: Option<TimeMs>,
    lo_fill: Option<TimeMs>,
    hi_fill: Option<TimeMs>,
    blk: Option<TimeMs>,
    blk_lo: Decimal,
    blk_hi: Option<Decimal>,
    blk_vat: Decimal,
    /// Displayed size at the price on placement, and volume at or through the price seen before
    /// the real first fill (for [`Prediction::jumped`]).
    shown_at_placement: Option<Decimal>,
    vol_before_fill: Decimal,
}

/// Per order: the prediction, and whether the price was at or inside the touch on placement.
pub type SimResult = (Prediction, bool);

/// [`simulate_with`] with `cancel_share` alone (rule 3b off for the point estimate).
#[cfg(test)]
pub fn simulate(
    events: &[MarketEvent],
    orders: &[RealOrder],
    cancel_share: Decimal,
    late_ms: u64,
) -> Vec<SimResult> {
    simulate_with(
        events,
        orders,
        QueueParams::with_cancel_share(cancel_share),
        late_ms,
        false,
        false,
    )
}

/// Runs the estimator with `params` over every order. `late_ms` extends the horizon after a real
/// first fill so a late paper fill still yields a time-to-fill error. With `exact` and an
/// order-level recording (`OrderBook`/`OrderDiffs` events), each twin counts the real orders
/// ahead of it instead, as the engine does with an order-level feed.
pub fn simulate_with(
    events: &[MarketEvent],
    orders: &[RealOrder],
    params: QueueParams,
    late_ms: u64,
    cancel_first: bool,
    exact: bool,
) -> Vec<SimResult> {
    let rec_end = events.last().map_or(0, MarketEvent::time_ms);
    let horizon = |o: &RealOrder| match o.fills.first() {
        Some(f) => (f.0 + late_ms).min(rec_end).max(o.end),
        None => o.end,
    };
    let mut out: Vec<SimResult> = vec![
        (
            Prediction {
                window: Outcome {
                    filled_sz: 0.0,
                    first_fill: None,
                },
                first_fill_extended: None,
                lo_fill: None,
                hi_fill: None,
                jumped: false,
            },
            false,
        );
        orders.len()
    ];
    let mut market = Market::default();
    let mut l4: Option<L4Book> = None;
    let mut active: Vec<Sim> = Vec::new();
    let mut next = 0usize;
    let finish = |s: &Sim, out: &mut Vec<SimResult>| {
        let o = &orders[s.idx];
        let jumped = o.fills.first().is_some_and(|f| {
            s.vol_before_fill.is_zero()
                && s.shown_at_placement.is_some_and(|x| x > Decimal::ZERO)
                && s.lo_fill.is_none_or(|l| l > f.0)
        });
        out[s.idx].0 = Prediction {
            window: Outcome {
                filled_sz: s.win_sz.to_f64().unwrap_or(0.0),
                first_fill: s.win_first,
            },
            first_fill_extended: s.ext_first,
            lo_fill: s.lo_fill,
            hi_fill: s.hi_fill,
            jumped,
        };
    };
    let mut pre_sampled: Option<TimeMs> = None;
    let jump = priority_jump();
    // `SB_JUMP_BBO=1`: top-of-book updates also feed the history behind `Market::fresh_sz`, as
    // they do in the engine.
    let jump_bbo = std::env::var("SB_JUMP_BBO").is_ok_and(|v| v == "1");
    for (i, ev) in events.iter().enumerate() {
        let te = ev.time_ms();
        while next < orders.len() && orders[next].t0 <= te {
            let o = &orders[next];
            let best = market.best(o.side);
            out[next].1 = best.is_none_or(|b| o.px == b || better(o.side, o.px, b));
            active.push(Sim {
                idx: next,
                q: match l4.as_ref().filter(|_| exact) {
                    // The engine's placement with an order-level book: every real order at the
                    // price is ahead (the twin's real order has not joined yet).
                    Some(book) => QueueState::at_placement_exact(
                        book.level(o.side, o.px).filter(|r| r.0 != o.oid),
                    ),
                    None => {
                        // The engine's `placement_queue`; the real order is not in the book yet.
                        let shown = market.displayed_n(o.side, o.px, VISIBLE_LEVELS);
                        QueueState::at_placement_n(shown.map(|l| l.0), shown.map(|l| l.1))
                    }
                },
                filled: Decimal::ZERO,
                win_sz: Decimal::ZERO,
                win_first: None,
                ext_first: None,
                lo_fill: None,
                hi_fill: None,
                blk: None,
                blk_lo: Decimal::ZERO,
                blk_hi: None,
                blk_vat: Decimal::ZERO,
                shown_at_placement: None,
                vol_before_fill: Decimal::ZERO,
            });
            if let Some(s) = active.last_mut() {
                s.shown_at_placement = s.q.ahead;
                if jump
                    && pays_fee(o.oid)
                    && let Some(f) = market.fresh_sz(o.side, o.px, o.t0, VISIBLE_LEVELS)
                {
                    s.q.jump_fresh(f, jump_share());
                }
            }
            next += 1;
        }
        active.retain(|s| {
            let keep = te <= horizon(&orders[s.idx]);
            if !keep {
                finish(s, &mut out);
            }
            keep
        });
        match ev {
            MarketEvent::Book {
                time_ms,
                bids,
                asks,
                ..
            } => {
                market.apply_book(*time_ms, bids, asks);
                for s in &mut active {
                    let o = &orders[s.idx];
                    let (d, n) = o.sample(market.displayed_n(o.side, o.px, VISIBLE_LEVELS), te);
                    s.q.on_sample_n(d, n, params);
                }
            }
            MarketEvent::Bbo { bid, ask, .. } => {
                market.apply_bbo(bid.as_ref(), ask.as_ref());
                if jump_bbo {
                    market.note_touch(te);
                }
                for s in &mut active {
                    let o = &orders[s.idx];
                    if let Some(shown) = bbo_displayed(o.side, o.px, bid.as_ref(), ask.as_ref()) {
                        let (d, n) = o.sample(shown, te);
                        s.q.on_sample_n(d, n, params);
                    }
                }
            }
            MarketEvent::Trade {
                time_ms,
                px,
                sz,
                aggressor,
                ..
            } => {
                if cancel_first && pre_sampled != Some(te) {
                    pre_sample(&events[i..], &market, orders, &mut active, params);
                    pre_sampled = Some(te);
                }
                market.apply_trade(*time_ms, *px, *sz, *aggressor);
                let side = aggressor.opposite();
                for s in &mut active {
                    let o = &orders[s.idx];
                    if o.side != side || better(side, *px, o.px) {
                        continue;
                    }
                    let through = o.px != *px;
                    if o.fills.first().is_some_and(|f| *time_ms < f.0) {
                        s.vol_before_fill += *sz;
                    }
                    track_bounds(s, *time_ms, *sz, through, o.end);
                    let remaining = o.orig_sz - s.filled;
                    if remaining <= Decimal::ZERO {
                        continue;
                    }
                    if let Some((f, _)) =
                        s.q.on_trade(*time_ms, *sz, through, remaining, Decimal::ZERO)
                    {
                        s.filled += f;
                        s.ext_first.get_or_insert(*time_ms);
                        if *time_ms <= o.end {
                            s.win_sz += f;
                            s.win_first.get_or_insert(*time_ms);
                        }
                    }
                }
            }
            MarketEvent::Gap { .. } => {
                l4 = None;
                for s in &mut active {
                    s.q.in_gap = true;
                    s.q.exact = None;
                }
            }
            MarketEvent::OrderBook { bids, asks, .. } => {
                l4 = Some(L4Book::from_orders(bids, asks));
            }
            MarketEvent::OrderDiffs { diffs, .. } => {
                if let Some(book) = l4.as_mut() {
                    for d in diffs {
                        book.apply(d);
                    }
                }
                for s in active.iter_mut().filter(|s| s.q.is_exact()) {
                    let o = &orders[s.idx];
                    for d in diffs.iter().filter(|d| d.side == o.side && d.px == o.px) {
                        s.q.on_order_diff(d);
                    }
                }
            }
            _ => {}
        }
    }
    for s in &active {
        finish(s, &mut out);
    }
    out
}

/// Hyperliquid runs a block's cancels before the actions that can trade (order book docs,
/// "actions are sorted within each consensus batch"). The post-block sample shows those cancels
/// only after the block's trades have been replayed, so the queue ahead looks longer than it was
/// when the takers arrived. Called at the first trade of a block: finds the block's post-block
/// sample (`group` starts at that trade) and feeds each order its level as it stood after the
/// cancels and before the trades, i.e. the post-block size plus the volume traded at the price
/// in this block. The post-block sample then finds nothing left to explain. Orders whose price
/// was traded through, or that the sample cannot see, are left alone.
fn pre_sample(
    group: &[MarketEvent],
    market: &Market,
    orders: &[RealOrder],
    active: &mut [Sim],
    params: QueueParams,
) {
    let t = group[0].time_ms();
    let block: Vec<&MarketEvent> = group.iter().take_while(|e| e.time_ms() == t).collect();
    let has_book = block.iter().any(|e| matches!(e, MarketEvent::Book { .. }));
    let last_bbo = block.iter().rev().find_map(|e| match e {
        MarketEvent::Bbo { bid, ask, .. } => Some((bid.clone(), ask.clone())),
        _ => None,
    });
    if !has_book && last_bbo.is_none() {
        return;
    }
    let mut post = market.clone();
    for e in &block {
        match e {
            MarketEvent::Book {
                time_ms,
                bids,
                asks,
                ..
            } => post.apply_book(*time_ms, bids, asks),
            MarketEvent::Bbo { bid, ask, .. } => post.apply_bbo(bid.as_ref(), ask.as_ref()),
            _ => {}
        }
    }
    for s in active.iter_mut() {
        let o = &orders[s.idx];
        let side = o.side;
        let mut at = Decimal::ZERO;
        let mut through = false;
        for e in &block {
            if let MarketEvent::Trade {
                px, sz, aggressor, ..
            } = e
                && aggressor.opposite() == side
                && !better(side, *px, o.px)
            {
                if *px == o.px {
                    at += *sz;
                } else {
                    through = true;
                }
            }
        }
        if through || at.is_zero() {
            continue;
        }
        let shown = if has_book {
            post.displayed_n(side, o.px, VISIBLE_LEVELS)
        } else {
            let (bid, ask) = last_bbo.as_ref().expect("checked above");
            match bbo_displayed(side, o.px, bid.as_ref(), ask.as_ref()) {
                Some(x) => x,
                None => continue,
            }
        };
        let Some((sz, n)) = shown else { continue };
        let (d, n) = o.sample(Some((sz + at, n)), t);
        s.q.on_sample_n(d, n, params);
    }
}

/// `Engine::sample_bbo`: the touch is sampled exactly (size and order count) and every better
/// price is empty; a price behind the touch learns nothing (`None`).
fn bbo_displayed(
    side: Side,
    px: Decimal,
    bid: Option<&Level>,
    ask: Option<&Level>,
) -> Option<Option<(Decimal, u32)>> {
    let top = if side == Side::Bid { bid } else { ask };
    match top {
        None => Some(Some((Decimal::ZERO, 0))),
        Some(t) if t.px == px => Some(Some((t.sz, t.n))),
        Some(t) if better(side, px, t.px) => Some(Some((Decimal::ZERO, 0))),
        Some(_) => None,
    }
}

/// Would the optimistic (`ahead_lo`) or pessimistic (`ahead_hi`) bound have filled on this row?
/// Same block logic as rule 2: within a block, volume at the price must exceed the bound held at
/// the block's start; any volume through the price fills.
fn track_bounds(s: &mut Sim, time: TimeMs, v: Decimal, through: bool, end: TimeMs) {
    if s.blk != Some(time) {
        s.blk = Some(time);
        s.blk_lo = s.q.ahead_lo;
        s.blk_hi = s.q.ahead_hi;
        s.blk_vat = Decimal::ZERO;
    }
    if !through {
        s.blk_vat += v;
    }
    if time > end {
        return;
    }
    if s.lo_fill.is_none() && (through || s.blk_vat > s.blk_lo) {
        s.lo_fill = Some(time);
    }
    if s.hi_fill.is_none() && (through || s.blk_hi.is_some_and(|h| s.blk_vat > h)) {
        s.hi_fill = Some(time);
    }
}

/// Per wallet: filled orders and how many of them jumped the queue ([`Prediction::jumped`]).
/// Bounds and volume do not depend on the swept settings, so any grid point gives the same count.
fn print_jumps(orders: &[RealOrder], res: &[SimResult]) {
    let mut by: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (o, r) in orders.iter().zip(res) {
        if let Some(m) = &o.maker {
            let e = by.entry(m.as_str()).or_default();
            e.0 += 1;
            e.1 += usize::from(r.0.jumped);
        }
    }
    println!("\n| maker | filled orders | queue jumps | share |\n|---|---|---|---|");
    for (m, (n, j)) in by {
        let short = m.get(..10).unwrap_or(m);
        println!(
            "| {short} | {n} | {j} | {:.0}% |",
            100.0 * j as f64 / n.max(1) as f64
        );
    }
}

/// The swept settings: 0.0, 0.1, ..., 1.0.
pub fn shares() -> Vec<Decimal> {
    (0..=10).map(|i| Decimal::new(i, 1)).collect()
}

fn fmt_opt(x: Option<f64>) -> String {
    x.map_or("-".into(), |v| format!("{v:.2}"))
}

/// One row label and its score.
type Row<'a> = (String, &'a Score);

fn print_table(title: &str, label: &str, rows: &[Row]) {
    println!("\n#### {title}\n");
    println!(
        "| {label} | n | real fill rate | pred fill rate | Brier (=error rate) | false fills | missed fills | size err | size bias | TTF pairs | TTF never | med abs TTF err s | p90 abs TTF err s | med signed TTF err s | in [lo,hi] | before lo | after hi |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    for (s, sc) in rows {
        println!(
            "| {s} | {} | {:.3} | {:.3} | {:.4} | {} | {} | {:.4} | {:+.4} | {} | {} | {} | {} | {} | {:.3} | {} | {} |",
            sc.n,
            sc.real_fill_rate,
            sc.pred_fill_rate,
            sc.brier,
            sc.false_fills,
            sc.missed_fills,
            sc.size_err,
            sc.size_bias,
            sc.ttf_pairs,
            sc.ttf_never,
            fmt_opt(sc.ttf_abs_median_s),
            fmt_opt(sc.ttf_abs_p90_s),
            fmt_opt(sc.ttf_signed_median_s),
            sc.bounds_coverage,
            sc.before_lo,
            sc.after_hi
        );
    }
}

/// Error rate over the whole `cancel_share` x `churn_share` grid, one row per `churn_share`.
fn print_grid(title: &str, sh: &[Decimal], grid: &[Score]) {
    println!("\n#### {title}: error rate, rows churn_share, columns cancel_share\n");
    let head: Vec<String> = sh.iter().map(Decimal::to_string).collect();
    println!("| churn \\ cancel | {} |", head.join(" | "));
    println!("|---|{}", "---|".repeat(sh.len()));
    for (j, h) in sh.iter().enumerate() {
        let row: Vec<String> = (0..sh.len())
            .map(|i| format!("{:.4}", grid[i * sh.len() + j].brier))
            .collect();
        println!("| {h} | {} |", row.join(" | "));
    }
}

fn score_json(s: &Score) -> Value {
    json!({
        "n": s.n, "real_fill_rate": s.real_fill_rate, "pred_fill_rate": s.pred_fill_rate,
        "brier": s.brier, "false_fills": s.false_fills, "missed_fills": s.missed_fills,
        "size_err": s.size_err, "size_bias": s.size_bias, "ttf_pairs": s.ttf_pairs,
        "ttf_never": s.ttf_never, "ttf_abs_median_s": s.ttf_abs_median_s,
        "ttf_abs_p90_s": s.ttf_abs_p90_s, "ttf_signed_median_s": s.ttf_signed_median_s,
        "bounds_coverage": s.bounds_coverage, "before_lo": s.before_lo, "after_hi": s.after_hi,
    })
}

/// The swept grid: every `cancel_share` x `churn_share` pair, `cancel_share` major.
pub fn grid() -> Vec<QueueParams> {
    let sh = shares();
    sh.iter()
        .flat_map(|&c| {
            sh.iter().map(move |&h| QueueParams {
                cancel_share: c,
                churn_share: h,
            })
        })
        .collect()
}

/// `SB_CANCEL_FIRST=1` replays each block's cancels before its trades ([`pre_sample`]).
/// `SB_PRIORITY_JUMP=1`: every real order is treated as a priority-fee ALO that jumps the size
/// placed at its level within the last 400 ms (`QueueState::jump_fresh`).
fn priority_jump() -> bool {
    std::env::var("SB_PRIORITY_JUMP").is_ok_and(|v| v == "1")
}

/// `SB_JUMP_SHARE`: share of the fresh size the point estimate jumps (default 1).
fn jump_share() -> Decimal {
    std::env::var("SB_JUMP_SHARE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(Decimal::ONE)
}

/// `SB_JUMP_ORDERS`: share of orders treated as fee-paying when `SB_PRIORITY_JUMP=1` (default 1).
/// The fee is not public, so the orders are picked by a hash of the oid: the same share always
/// picks the same orders, and a larger share is a superset of a smaller one.
fn pays_fee(oid: u64) -> bool {
    let share: f64 = std::env::var("SB_JUMP_ORDERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    let mut z = oid.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z >> 11) as f64 / (1u64 << 53) as f64) < share
}

fn cancel_first() -> bool {
    std::env::var("SB_CANCEL_FIRST").is_ok_and(|v| v == "1")
}

/// Runs every grid point, a few at a time.
pub fn run_grid(events: &[MarketEvent], orders: &[RealOrder], late_ms: u64) -> Vec<Vec<SimResult>> {
    let points = grid();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut out = Vec::with_capacity(points.len());
    for chunk in points.chunks(threads) {
        let part: Vec<Vec<SimResult>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&p| {
                    scope.spawn(move || {
                        simulate_with(events, orders, p, late_ms, cancel_first(), false)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });
        out.extend(part);
    }
    out
}

pub fn run(files: &[PathBuf], late_ms: u64, json_out: Option<&Path>) -> anyhow::Result<()> {
    let sh = shares();
    let points = grid();
    let k = sh.len();
    let mut report = serde_json::Map::new();
    for path in files {
        let (events, orders, st) = load(path)?;
        let real: Vec<Outcome> = orders.iter().map(RealOrder::outcome).collect();
        let results = run_grid(&events, &orders, late_ms);
        let cases = |res: &[SimResult], filter: &dyn Fn(bool) -> bool| -> Vec<Case> {
            orders
                .iter()
                .zip(res)
                .zip(&real)
                .filter(|((_, r), _)| filter(r.1))
                .map(|((o, r), re)| Case {
                    orig_sz: o.orig_sz.to_f64().unwrap_or(0.0),
                    t0: o.t0,
                    real: *re,
                    pred: r.0,
                })
                .collect()
        };
        let subsets: [(&str, &dyn Fn(bool) -> bool); 3] = [
            ("all orders", &|_| true),
            ("at or inside the touch at placement", &|t| t),
            ("behind the touch at placement", &|t| !t),
        ];
        let scores: Vec<Vec<Score>> = subsets
            .iter()
            .map(|(_, f)| {
                results
                    .iter()
                    .map(|r| metrics::score(&cases(r, *f)))
                    .collect()
            })
            .collect();
        let lifetimes: Vec<f64> = orders
            .iter()
            .map(|o| (o.end - o.t0) as f64 / 1000.0)
            .collect();
        let real_ttf: Vec<f64> = orders
            .iter()
            .filter_map(|o| o.fills.first().map(|f| (f.0 - o.t0) as f64 / 1000.0))
            .collect();

        println!("\n### {} ({})\n", st.coin, path.display());
        println!("{st:#?}");
        println!(
            "order lifetime s: median {} p90 {}; real time to first fill s: median {} p90 {} (n={})",
            fmt_opt(metrics::percentile(&lifetimes, 0.5)),
            fmt_opt(metrics::percentile(&lifetimes, 0.9)),
            fmt_opt(metrics::percentile(&real_ttf, 0.5)),
            fmt_opt(metrics::percentile(&real_ttf, 0.9)),
            real_ttf.len()
        );
        print_jumps(&orders, &results[0]);
        // The best point is chosen on all orders; the subsets are reported at the same lines.
        let best = metrics::best(&scores[0]).unwrap_or(0);
        let (bc, bh) = (best / k, best % k);
        println!(
            "\nbest ({} all orders): cancel_share {} churn_share {}",
            st.coin, points[best].cancel_share, points[best].churn_share
        );
        print_grid(&format!("{} all orders", st.coin), &sh, &scores[0]);
        for ((name, _), sc) in subsets.iter().zip(&scores) {
            let by_cancel = |h: usize| -> Vec<Row> {
                (0..k)
                    .map(|i| (sh[i].to_string(), &sc[i * k + h]))
                    .collect()
            };
            print_table(
                &format!("{} {name}, churn_share 0", st.coin),
                "cancel_share",
                &by_cancel(0),
            );
            let by_churn: Vec<Row> = (0..k)
                .map(|j| (sh[j].to_string(), &sc[bc * k + j]))
                .collect();
            print_table(
                &format!("{} {name}, cancel_share {}", st.coin, sh[bc]),
                "churn_share",
                &by_churn,
            );
            if bh != 0 {
                print_table(
                    &format!("{} {name}, churn_share {}", st.coin, sh[bh]),
                    "cancel_share",
                    &by_cancel(bh),
                );
            }
        }

        let pack = |v: &[Score]| -> Value {
            let b = metrics::best(v);
            json!({
                "best": b.map(|i| json!({
                    "cancel_share": points[i].cancel_share.to_string(),
                    "churn_share": points[i].churn_share.to_string(),
                })),
                "grid": points.iter().zip(v).map(|(p, sc)| json!({
                    "cancel_share": p.cancel_share.to_string(),
                    "churn_share": p.churn_share.to_string(),
                    "score": score_json(sc),
                })).collect::<Vec<_>>(),
            })
        };
        report.insert(
            st.coin.clone(),
            json!({
                "file": path.display().to_string(),
                "stats": format!("{st:?}"),
                "lifetime_median_s": metrics::percentile(&lifetimes, 0.5),
                "real_ttf_median_s": metrics::percentile(&real_ttf, 0.5),
                "all": pack(&scores[0]), "touch": pack(&scores[1]), "behind": pack(&scores[2]),
            }),
        );
    }
    if let Some(p) = json_out {
        std::fs::write(p, serde_json::to_string_pretty(&Value::Object(report))?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn lv(px: Decimal, sz: Decimal) -> Level {
        Level { px, sz, n: 1 }
    }

    fn book(t: u64, bid_sz: Decimal) -> MarketEvent {
        MarketEvent::Book {
            coin: "X".into(),
            time_ms: t,
            bids: vec![lv(dec!(100), bid_sz), lv(dec!(99), dec!(5))],
            asks: vec![lv(dec!(101), dec!(3))],
        }
    }

    fn sell(t: u64, px: Decimal, sz: Decimal) -> MarketEvent {
        MarketEvent::Trade {
            coin: "X".into(),
            time_ms: t,
            px,
            sz,
            aggressor: Side::Ask,
            tid: t,
            hash: String::new(),
        }
    }

    fn order(t0: u64, end: u64, fills: Vec<(u64, Decimal)>) -> RealOrder {
        RealOrder {
            oid: 1,
            side: Side::Bid,
            px: dec!(100),
            orig_sz: dec!(1),
            t0,
            end,
            fills,
            maker: None,
        }
    }

    #[test]
    fn paper_twin_fills_after_the_queue_ahead_trades() {
        // 4 ahead at placement; 3 trade (no fill), then 2 more: 1 overflows and fills fully.
        let ev = vec![
            book(10, dec!(4)),
            sell(20, dec!(100), dec!(3)),
            sell(30, dec!(100), dec!(2)),
            book(40, dec!(0.5)),
        ];
        let o = [order(15, 35, vec![(30, dec!(1))])];
        let r = simulate(&ev, &o, dec!(0.5), 0);
        let p = r[0].0;
        assert!(r[0].1, "placed at the touch");
        assert_eq!(p.window.first_fill, Some(30));
        assert_eq!(p.window.filled_sz, 1.0);
        // Optimistic bound (ahead_lo = 4 at placement, no cancels) fills at 30 too.
        assert_eq!(p.lo_fill, Some(30));
        assert_eq!(p.hi_fill, Some(30));
    }

    #[test]
    fn cancel_share_moves_the_order_forward() {
        // Level 10 -> 4 with no trades: 6 cancelled. With share 1 the estimate becomes
        // 10 - 6 * 10/10 = 4 then clamps at 4; with share 0 it stays 10 and clamps at 4 too.
        // Use a growth first so the clamp does not hide the difference: 10 -> 20 -> 14.
        let ev = vec![
            book(10, dec!(10)),
            book(20, dec!(20)),
            book(30, dec!(14)),
            sell(40, dec!(100), dec!(8)),
        ];
        let o = [order(11, 50, vec![])];
        // share 1: ahead = 10 - 6 * 10/20 = 7; 8 trade -> 1 overflows -> fill.
        let p1 = simulate(&ev, &o, dec!(1), 0)[0].0;
        assert_eq!(p1.window.filled_sz, 1.0);
        // share 0: ahead stays 10; 8 trade -> no fill.
        let p0 = simulate(&ev, &o, dec!(0), 0)[0].0;
        assert_eq!(p0.window.filled_sz, 0.0);
        // Bounds: lo (7) fills at 40, hi (10) never; the real order (unfilled) is outside.
        assert_eq!((p0.lo_fill, p0.hi_fill), (Some(40), None));
    }

    #[test]
    fn trade_through_fills_regardless_and_window_is_respected() {
        let ev = vec![
            book(10, dec!(50)),
            sell(20, dec!(99), dec!(0.4)),
            sell(30, dec!(99), dec!(5)),
        ];
        // Real lifetime ends at 25: only the first through-print is inside the window; the
        // extended horizon (real fill at 22 + 10 ms late) still sees the second.
        let o = [order(15, 25, vec![(22, dec!(1))])];
        let p = simulate(&ev, &o, dec!(0.5), 10)[0].0;
        assert_eq!(p.window.filled_sz, 0.4);
        assert_eq!(p.window.first_fill, Some(20));
        assert_eq!(p.first_fill_extended, Some(20));
    }

    #[test]
    fn bbo_samples_only_the_touch_and_better() {
        let t = lv(dec!(100), dec!(2));
        assert_eq!(
            bbo_displayed(Side::Bid, dec!(100), Some(&t), None),
            Some(Some((dec!(2), 1)))
        );
        assert_eq!(
            bbo_displayed(Side::Bid, dec!(101), Some(&t), None),
            Some(Some((dec!(0), 0)))
        );
        assert_eq!(bbo_displayed(Side::Bid, dec!(99), Some(&t), None), None);
        assert_eq!(
            bbo_displayed(Side::Ask, dec!(99), None, Some(&t)),
            Some(Some((dec!(0), 0)))
        );
        assert_eq!(
            bbo_displayed(Side::Bid, dec!(99), None, None),
            Some(Some((dec!(0), 0)))
        );
    }

    #[test]
    fn own_size_is_removed_from_samples_while_resting() {
        let o = order(10, 50, vec![(30, dec!(0.25))]);
        assert_eq!(o.resting_at(9), dec!(0));
        assert_eq!(o.resting_at(10), dec!(1));
        assert_eq!(o.resting_at(30), dec!(0.75));
        assert_eq!(o.resting_at(50), dec!(0));
        assert_eq!(o.without_self(Some(dec!(3)), 20), Some(dec!(2)));
        assert_eq!(o.without_self(Some(dec!(0.5)), 20), Some(dec!(0)));
        assert_eq!(o.without_self(None, 20), None);
        // The clamp then reaches below the order's own size: level 1.2 with us (1) in it means
        // at most 0.2 ahead, so a 0.5 trade at the price fills 0.3.
        let ev = vec![
            book(5, dec!(4)),
            book(20, dec!(1.2)),
            sell(25, dec!(100), dec!(0.5)),
        ];
        let o = [order(10, 40, vec![(25, dec!(0.3))])];
        assert_eq!(simulate(&ev, &o, dec!(0), 0)[0].0.window.filled_sz, 0.3);
    }

    #[test]
    fn order_count_churn_moves_the_twin_by_churn_share() {
        // The bid level holds 10 in 5 orders, then turns over 3 orders with its size flat
        // (the real order, 1 lot in its own order, is taken out of both samples).
        let bk = |t: u64, sz: Decimal, n: u32| MarketEvent::Book {
            coin: "X".into(),
            time_ms: t,
            bids: vec![Level {
                px: dec!(100),
                sz,
                n,
            }],
            asks: vec![lv(dec!(101), dec!(3))],
        };
        let ev = vec![
            bk(10, dec!(10), 5),
            bk(20, dec!(11), 6),
            bk(30, dec!(11), 3),
            sell(40, dec!(100), dec!(7)),
        ];
        let o = [order(15, 50, vec![])];
        assert_eq!(o[0].without_self_n(Some(6), 20), Some(5));
        assert_eq!(o[0].without_self_n(Some(6), 5), Some(6));
        // Twin: ahead 10 of 10 in 5 orders, then 10 in 2: 3 orders x 2 = 6 hidden cancels.
        let p = |h| QueueParams {
            cancel_share: dec!(0),
            churn_share: h,
        };
        // Share 0: ahead stays 10, 7 trade, no fill. The optimistic bound (10 - 6 = 4) fills.
        let r0 = simulate_with(&ev, &o, p(dec!(0)), 0, false, false)[0].0;
        assert_eq!(r0.window.filled_sz, 0.0);
        assert_eq!((r0.lo_fill, r0.hi_fill), (Some(40), None));
        // Share 1: ahead 4, 7 trade: the 1-lot twin fills.
        let r1 = simulate_with(&ev, &o, p(dec!(1)), 0, false, false)[0].0;
        assert_eq!(r1.window.filled_sz, 1.0);
    }

    #[test]
    fn grid_is_cancel_major() {
        let g = grid();
        assert_eq!(g.len(), 121);
        assert_eq!((g[1].cancel_share, g[1].churn_share), (dec!(0), dec!(0.1)));
        assert_eq!(
            (g[11].cancel_share, g[11].churn_share),
            (dec!(0.1), dec!(0))
        );
    }

    #[test]
    fn sweep_is_eleven_steps() {
        let s = shares();
        assert_eq!(s.len(), 11);
        assert_eq!((s[0], s[5], s[10]), (dec!(0), dec!(0.5), dec!(1)));
    }
}
