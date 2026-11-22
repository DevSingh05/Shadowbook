//! Replays the recordings in `fixtures/ws/*.all.jsonl` through the engine, places paper orders at
//! several points and asserts the fill-model invariants.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;

use common::metas;
use rust_decimal::prelude::Signed;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use sb_core::{Level, MarketEvent, Side};
use sb_engine::*;
use sb_types::ServerMessage;
use sb_types::ws::L2Data;

const TAKER: &str = "0x0000000000000000000000000000000000000001";
const MAKER: &str = "0x0000000000000000000000000000000000000002";
const START: Decimal = dec!(10000000);
const VISIBLE: usize = 20;

// --- Loader -----------------------------------------------------------------------------------

type Side2 = [Vec<Level>; 2];

fn core_levels(levels: &[sb_types::common::Level]) -> Vec<Level> {
    levels
        .iter()
        .map(|l| Level {
            px: l.px.get(),
            sz: l.sz.get(),
            n: l.n,
        })
        .collect()
}

/// Turn one recording into `MarketEvent`s in the order the engine requires: by exchange time,
/// and within one block trades, then `bbo`, then the book. The book is rebuilt from the `l2`
/// snapshot and diffs; the 12 s `l2Book` channel is ignored, and the 5-level `fast` frames are
/// used only to check the rebuilt book.
fn load(file: &str) -> Vec<MarketEvent> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/ws")
        .join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut book: Option<Side2> = None;
    let mut first_book_time = 0;
    let mut rebuilt: BTreeMap<u64, Side2> = BTreeMap::new();
    let mut fast: Vec<(u64, Side2)> = Vec::new();
    // (time, rank within the block, receive order, event)
    let mut out: Vec<(u64, u8, usize, MarketEvent)> = Vec::new();
    for (seq, line) in text.lines().enumerate() {
        let frame: serde_json::Value = serde_json::from_str(line).expect("json line");
        let msg: ServerMessage = serde_json::from_value(frame["msg"].clone())
            .unwrap_or_else(|e| panic!("{file}:{}: {e}", seq + 1));
        match msg {
            ServerMessage::Trades(trades) => {
                for t in trades {
                    let ev = MarketEvent::Trade {
                        coin: t.coin,
                        time_ms: t.time,
                        px: t.px.get(),
                        sz: t.sz.get(),
                        aggressor: t.side,
                        tid: t.tid,
                        hash: t.hash,
                    };
                    out.push((t.time, 0, seq, ev));
                }
            }
            ServerMessage::Bbo(b) => {
                let lv = |l: &Option<sb_types::common::Level>| {
                    l.as_ref().map(|l| Level {
                        px: l.px.get(),
                        sz: l.sz.get(),
                        n: l.n,
                    })
                };
                let ev = MarketEvent::Bbo {
                    coin: b.coin,
                    time_ms: b.time,
                    bid: lv(&b.bbo[0]),
                    ask: lv(&b.bbo[1]),
                };
                out.push((b.time, 1, seq, ev));
            }
            ServerMessage::L2Book(b) if b.fast => {
                fast.push((
                    b.time,
                    [core_levels(&b.levels[0]), core_levels(&b.levels[1])],
                ));
            }
            ServerMessage::L2(data) => {
                let (coin, time) = match &data {
                    L2Data::Snapshot(s) => {
                        book = Some([core_levels(&s.levels[0]), core_levels(&s.levels[1])]);
                        first_book_time = s.time;
                        (s.coin.clone(), s.time)
                    }
                    other => {
                        let d = other.diff().expect("diff decodes").expect("is a diff");
                        let b = book.as_mut().expect("snapshot before diffs");
                        for (i, side) in b.iter_mut().enumerate() {
                            let mut gone: Vec<usize> = d.r[i].iter().map(|x| *x as usize).collect();
                            gone.sort_unstable_by(|a, b| b.cmp(a));
                            for idx in gone {
                                assert!(idx < side.len(), "{file}: remove index out of range");
                                side.remove(idx);
                            }
                            for l in &d.l[i] {
                                let (px, sz) = (l.p.get(), l.s.get());
                                match side.iter_mut().find(|x| x.px == px) {
                                    Some(x) => x.sz = sz,
                                    None => side.push(Level { px, sz, n: 0 }),
                                }
                            }
                            side.sort_by(|a, b| {
                                if i == 0 {
                                    b.px.cmp(&a.px)
                                } else {
                                    a.px.cmp(&b.px)
                                }
                            });
                        }
                        (d.c, d.t)
                    }
                };
                let b = book.clone().expect("book");
                rebuilt.insert(time, b.clone());
                let [bids, asks] = b;
                out.push((
                    time,
                    2,
                    seq,
                    MarketEvent::Book {
                        coin,
                        time_ms: time,
                        bids,
                        asks,
                    },
                ));
            }
            _ => {}
        }
    }
    // The rebuilt book must agree with the independent 5-level snapshots of the same block.
    let px_sz = |l: &[Level]| l.iter().take(5).map(|l| (l.px, l.sz)).collect::<Vec<_>>();
    let mut checked = 0;
    for (time, levels) in &fast {
        if let Some(b) = rebuilt.get(time) {
            assert_eq!(px_sz(&b[0]), px_sz(&levels[0]), "{file}: bids at {time}");
            assert_eq!(px_sz(&b[1]), px_sz(&levels[1]), "{file}: asks at {time}");
            checked += 1;
        }
    }
    assert!(checked > 100, "{file}: only {checked} books cross-checked");
    // The trades snapshot holds trades from before the recording; drop them.
    out.retain(|(t, ..)| *t >= first_book_time);
    out.sort_by_key(|a| (a.0, a.1, a.2));
    out.into_iter().map(|x| x.3).collect()
}

// --- Driver -------------------------------------------------------------------------------------

/// Round to a valid perp price: 5 significant figures and at most `6 - szDecimals` decimals.
fn round_px(px: Decimal, sz_decimals: u32) -> Decimal {
    let mut int_digits: i32 = 0;
    let mut p = px;
    while p >= Decimal::ONE {
        p /= Decimal::TEN;
        int_digits += 1;
    }
    while int_digits <= 0 && p < dec!(0.1) && !p.is_zero() {
        p *= Decimal::TEN;
        int_digits -= 1;
    }
    let decimals = (5 - int_digits).clamp(0, 6 - sz_decimals as i32) as u32;
    px.round_dp(decimals)
}

fn order(coin: &str, side: Side, px: Decimal, sz: Decimal, tif: Tif) -> Command {
    Command::Order {
        orders: vec![OrderRequest {
            coin: coin.into(),
            side,
            limit_px: px,
            sz,
            reduce_only: false,
            kind: OrderKind::Limit { tif },
            cloid: None,
        }],
        grouping: Grouping::Na,
        builder: None,
    }
}

/// What the test knows about one resting paper order, kept independently of the engine.
struct Tracked {
    side: Side,
    px: Decimal,
    sz: Decimal,
    /// Real volume traded at or through the price since placement.
    traded: Decimal,
    filled: Decimal,
    /// Current block: its time, the real volume at the price, the paper fills in it, and the
    /// real volume strictly through the price.
    block: (u64, Decimal, Decimal),
    block_through: Decimal,
}

impl Tracked {
    fn reached_by(&self, px: Decimal, aggressor: Side) -> bool {
        match self.side {
            Side::Bid => aggressor == Side::Ask && px <= self.px,
            Side::Ask => aggressor == Side::Bid && px >= self.px,
        }
    }
}

#[derive(Default, Debug)]
struct Stats {
    taker_fills: usize,
    resting_fills: usize,
    resting_orders: usize,
    samples_checked: usize,
}

fn exec(e: &mut Engine, req: &mut u64, account: &str, command: Command) -> Vec<Effect> {
    *req += 1;
    e.execute(Submission {
        request_id: *req,
        account: account.into(),
        apply_at: 0,
        command,
        tx_hash: None,
    })
}

fn single_status(fx: &[Effect]) -> PlaceStatus {
    match common::outcome_of(fx) {
        CommandOutcome::Order(mut s) => s.remove(0),
        other => panic!("{other:?}"),
    }
}

/// Queue-bound invariant for one order after a sample of its price.
fn check_bounds(e: &Engine, coin: &str, oid: Oid, stats: &mut Stats) {
    let Some(o) = e
        .order_status(MAKER, &OrderRef::Oid(oid))
        .filter(|o| o.status.is_open())
    else {
        return;
    };
    let q = o.queue.expect("resting orders have a queue state");
    let zero = Decimal::ZERO;
    assert!(q.ahead_lo >= zero, "{q:?}");
    if let Some(a) = q.ahead {
        assert!(a >= zero && q.ahead_lo <= a, "lo <= ahead: {q:?}");
        if let Some(h) = q.ahead_hi {
            assert!(a <= h, "ahead <= hi: {q:?}");
        }
        let shown = e
            .market(coin)
            .and_then(|m| m.displayed(o.side, o.limit_px, VISIBLE));
        if let Some(d) = shown {
            assert!(
                a <= d,
                "ahead {a} > displayed {d} at {} ({q:?})",
                o.limit_px
            );
            assert!(q.ahead_hi.is_none_or(|h| h <= d), "hi > displayed: {q:?}");
            stats.samples_checked += 1;
        }
    }
}

fn equity_identity(e: &Engine, account: &str) {
    // Every perp dex is its own clearinghouse; the identity holds over all of them together.
    let mut dexes: Vec<String> = metas()
        .iter()
        .map(|m| coin_dex(&m.coin).to_string())
        .collect();
    dexes.dedup();
    let states: Vec<ClearinghouseState> = dexes
        .iter()
        .map(|d| e.clearinghouse_state_in(account, d))
        .collect();
    let fills = e.fills(account, usize::MAX);
    let realised: Decimal = fills
        .iter()
        .map(|f| f.closed_pnl - f.fee - f.builder_fee.unwrap_or_default())
        .sum();
    let funding: Decimal = e
        .funding_history(account, 0, None, usize::MAX)
        .iter()
        .map(|f| f.usdc)
        .sum();
    let unrealised: Decimal = states
        .iter()
        .flat_map(|s| &s.asset_positions)
        .map(|p| p.unrealized_pnl)
        .sum();
    let account_value: Decimal = states.iter().map(|s| s.margin_summary.account_value).sum();
    // `closedPnl` is measured from the displayed entry, truncated to `6 − szDecimals` decimals,
    // so each closing fill may report up to `closed × 10^−(6 − szDecimals)` more or less than the cash
    // it moved; equity itself follows the cash.
    let slack: Decimal = fills
        .iter()
        .filter(|f| !f.closed_pnl.is_zero() || f.dir.contains("Close") || f.dir.contains('>'))
        .map(|f| {
            let szd = e.asset(&f.coin).map_or(0, |m| m.sz_decimals);
            f.sz * Decimal::new(1, 6u32.saturating_sub(szd))
        })
        .sum();
    let diff = account_value - START - (realised + funding + unrealised);
    assert!(
        diff.abs() <= slack + dec!(0.000000001),
        "{account}: equity off by {diff} (allowed ±{slack})"
    );
    // Section 12 identities, per dex.
    for s in &states {
        let ntl: Decimal = s.asset_positions.iter().map(|p| p.position_value).sum();
        let signed: Decimal = s
            .asset_positions
            .iter()
            .map(|p| p.szi.signum() * p.position_value)
            .sum();
        assert_eq!(s.margin_summary.total_ntl_pos, ntl);
        assert_eq!(
            s.margin_summary.account_value,
            s.margin_summary.total_raw_usd + signed
        );
    }
}

fn replay(file: &str, coin: &str) -> (Stats, String) {
    let events = load(file);
    assert!(events.len() > 500, "{file}: {} events", events.len());
    let sz_decimals = metas()
        .iter()
        .find(|m| m.coin == coin)
        .expect("meta")
        .sz_decimals;
    let lots = |ntl: Decimal, px: Decimal| {
        (ntl / px).round_dp_with_strategy(sz_decimals, RoundingStrategy::ToZero)
    };

    let mut e = Engine::default();
    let mut req = 0;
    e.apply_event(&MarketEvent::Meta {
        time_ms: events[0].time_ms(),
        assets: metas(),
    });
    for a in [TAKER, MAKER] {
        exec(
            &mut e,
            &mut req,
            a,
            Command::CreateAccount {
                balance: Some(START),
            },
        );
        // A builder dex is its own clearinghouse: its collateral has to be sent there first.
        if let Some(dex) = sb_core::dex_of(coin) {
            exec(
                &mut e,
                &mut req,
                a,
                Command::Transfer {
                    from: Pool::Perp(String::new()),
                    to: Pool::Perp(dex.to_string()),
                    token: TokenRef {
                        name: "USDC".into(),
                        index: 0,
                    },
                    amount: START,
                },
            );
        }
    }

    let mut tracked: BTreeMap<Oid, Tracked> = BTreeMap::new();
    let mut stats = Stats::default();
    let place_every = events.len() / 9;
    let funding_at = events.len() / 2;
    let mut all_fx: Vec<Effect> = Vec::new();

    for (i, ev) in events.iter().enumerate() {
        // The test's own bookkeeping of real volume, before the engine sees the trade.
        if let MarketEvent::Trade {
            px,
            sz,
            aggressor,
            time_ms,
            ..
        } = ev
        {
            for t in tracked
                .values_mut()
                .filter(|t| t.reached_by(*px, *aggressor))
            {
                t.traded += *sz;
                if t.block.0 != *time_ms {
                    t.block = (*time_ms, Decimal::ZERO, Decimal::ZERO);
                    t.block_through = Decimal::ZERO;
                }
                if *px == t.px {
                    t.block.1 += *sz;
                } else {
                    t.block_through += *sz;
                }
            }
        }
        let fx = e.apply_event(ev);

        for f in common::fills_of(&fx) {
            // Every fill during market replay is a resting fill of the maker account.
            let t = tracked
                .get_mut(&f.oid)
                .expect("fill belongs to a tracked resting order");
            let MarketEvent::Trade {
                px,
                aggressor,
                time_ms,
                hash,
                ..
            } = ev
            else {
                panic!("resting fill without a trade: {ev:?}")
            };
            assert!(!f.crossed);
            assert_eq!(f.px, t.px, "maker fills at its own limit price");
            assert!(
                t.reached_by(*px, *aggressor),
                "fill at {} but the trade at {px} never reached it",
                t.px
            );
            assert_eq!(
                (f.time, &f.hash),
                (*time_ms, hash),
                "paper fills inherit the real block time and hash"
            );
            assert_eq!(
                f.fee,
                (f.px * f.sz * dec!(0.00015)).round_dp_with_strategy(6, RoundingStrategy::ToZero)
            );
            t.filled += f.sz;
            t.block.2 += f.sz;
            assert!(t.filled <= t.sz, "filled more than the order");
            assert!(
                t.filled <= t.traded,
                "filled {} > traded at-or-through {}",
                t.filled,
                t.traded
            );
            // Within the block: fills <= volume at the price beyond the optimistic queue ahead,
            // plus all volume through the price (a print through the price proves the level was
            // consumed, so it is not offset by the queue estimate).
            let info = f.queue.expect("resting fills carry estimator details");
            assert!(
                info.ahead_lo >= Decimal::ZERO && info.ahead.is_none_or(|a| a >= info.ahead_lo)
            );
            assert!(
                t.block.2 <= (t.block.1 - info.ahead_lo).max(Decimal::ZERO) + t.block_through,
                "block fills {} > max(0, at {} - ahead_lo {}) + through {}",
                t.block.2,
                t.block.1,
                info.ahead_lo,
                t.block_through
            );
            stats.resting_fills += 1;
        }

        // Queue bounds after every sample of an order's price.
        match ev {
            MarketEvent::Book { .. } => {
                for oid in tracked.keys() {
                    check_bounds(&e, coin, *oid, &mut stats);
                }
            }
            MarketEvent::Bbo { bid, ask, .. } => {
                for (oid, t) in &tracked {
                    let top = if t.side == Side::Bid { bid } else { ask };
                    let sampled = top.as_ref().is_none_or(|l| match t.side {
                        Side::Bid => t.px >= l.px,
                        Side::Ask => t.px <= l.px,
                    });
                    if sampled {
                        check_bounds(&e, coin, *oid, &mut stats);
                    }
                }
            }
            _ => {}
        }
        all_fx.extend(fx);

        if i == funding_at {
            let oracle = e.reference_px(coin).expect("reference price");
            let fx = e.apply_event(&MarketEvent::FundingSettlement {
                coin: coin.into(),
                time_ms: ev.time_ms(),
                rate: dec!(0.0000125),
                oracle_px: oracle,
            });
            all_fx.extend(fx);
        }

        if i == 0 || !i.is_multiple_of(place_every) {
            continue;
        }
        let n = i / place_every;
        let m = e.market(coin).expect("market").clone();
        let (Some(bid), Some(ask)) = (m.best(Side::Bid), m.best(Side::Ask)) else {
            continue;
        };

        // Taker: an IOC capped at the third level, asking for more than is visible up to it.
        let side = if n.is_multiple_of(2) {
            Side::Bid
        } else {
            Side::Ask
        };
        let opp = side.opposite();
        let book_side = m.side(opp).to_vec();
        let cap = book_side[2.min(book_side.len() - 1)].px;
        let within: Vec<&Level> = book_side
            .iter()
            .filter(|l| {
                if side == Side::Bid {
                    l.px <= cap
                } else {
                    l.px >= cap
                }
            })
            .collect();
        let visible: Decimal = within.iter().map(|l| m.available(opp, l)).sum();
        let want = visible * dec!(1.5) + lots(dec!(1000), cap);
        let want = want.round_dp_with_strategy(sz_decimals, RoundingStrategy::ToZero);
        let fx = exec(
            &mut e,
            &mut req,
            TAKER,
            order(coin, side, cap, want, Tif::Ioc),
        );
        let mut got = Decimal::ZERO;
        for f in common::fills_of(&fx) {
            assert!(f.crossed);
            assert!(
                if side == Side::Bid {
                    f.px <= cap
                } else {
                    f.px >= cap
                },
                "taker fill beyond the limit"
            );
            let level = within
                .iter()
                .find(|l| l.px == f.px)
                .expect("taker fill at a visible level");
            assert!(f.sz <= level.sz, "taker fill larger than the visible level");
            got += f.sz;
            stats.taker_fills += 1;
        }
        assert_eq!(
            got, visible,
            "an oversized IOC takes exactly what is visible within its limit"
        );
        match single_status(&fx) {
            PlaceStatus::Filled {
                total_sz, avg_px, ..
            } => {
                assert_eq!(total_sz, got);
                assert!(if side == Side::Bid {
                    avg_px <= cap
                } else {
                    avg_px >= cap
                });
            }
            other => assert!(visible.is_zero(), "{other:?}"),
        }
        all_fx.extend(fx);

        // Makers: at the touch on both sides, three levels deep, and far outside the visible book.
        let bids = m.side(Side::Bid);
        let asks = m.side(Side::Ask);
        let far_ask = round_px(asks[asks.len() - 1].px * dec!(1.02), sz_decimals);
        let plans = [
            (Side::Bid, bid, dec!(500)),
            (Side::Ask, ask, dec!(500)),
            (Side::Bid, bids[3.min(bids.len() - 1)].px, dec!(20000)),
            (Side::Ask, asks[1.min(asks.len() - 1)].px, dec!(3000)),
            (Side::Ask, far_ask, dec!(1000)),
        ];
        for (side, px, ntl) in plans {
            let sz = lots(ntl, px);
            let fx = exec(&mut e, &mut req, MAKER, order(coin, side, px, sz, Tif::Alo));
            match single_status(&fx) {
                PlaceStatus::Resting { oid, .. } => {
                    let shown = m.displayed(side, px, VISIBLE);
                    let q = e
                        .order_status(MAKER, &OrderRef::Oid(oid))
                        .and_then(|o| o.queue)
                        .expect("queue");
                    // Rule 1: placement takes the displayed size, or nothing when not visible.
                    assert_eq!(q.ahead, shown);
                    assert_eq!(q.source, QueueSource::Placement);
                    let block = (0, Decimal::ZERO, Decimal::ZERO);
                    tracked.insert(
                        oid,
                        Tracked {
                            side,
                            px,
                            sz,
                            traded: Decimal::ZERO,
                            filled: Decimal::ZERO,
                            block,
                            block_through: Decimal::ZERO,
                        },
                    );
                    stats.resting_orders += 1;
                }
                // The taker above may have moved the paper touch; a post-only reject is fine.
                PlaceStatus::Error { message, .. } => {
                    assert!(message.starts_with("Post only order"), "{message}")
                }
                other => panic!("{other:?}"),
            }
            all_fx.extend(fx);
        }
    }

    for t in tracked.values() {
        assert!(t.filled <= t.traded && t.filled <= t.sz);
    }
    eprintln!("{file}: {} events, {stats:?}", events.len());
    equity_identity(&e, TAKER);
    equity_identity(&e, MAKER);
    assert!(
        stats.taker_fills > 0 && stats.resting_orders >= 20,
        "{file}: {stats:?}"
    );
    assert!(stats.samples_checked > 100, "{file}: {stats:?}");
    let digest = format!(
        "{}\n{}",
        serde_json::to_string(&e).expect("state"),
        serde_json::to_string(&all_fx).expect("effects")
    );
    (stats, digest)
}

#[test]
fn replay_btc() {
    let (stats, _) = replay("BTC.all.jsonl", "BTC");
    assert!(stats.resting_fills > 0, "{stats:?}");
}

#[test]
fn replay_eth() {
    let (stats, _) = replay("ETH.all.jsonl", "ETH");
    assert!(stats.resting_fills > 0, "{stats:?}");
}

#[test]
fn replay_ena() {
    replay("ENA.all.jsonl", "ENA");
}

#[test]
fn replay_hip3_xyz100() {
    replay("xyz_XYZ100.all.jsonl", "xyz:XYZ100");
}

#[test]
fn replay_is_deterministic() {
    let a = replay("xyz_XYZ100.all.jsonl", "xyz:XYZ100").1;
    let b = replay("xyz_XYZ100.all.jsonl", "xyz:XYZ100").1;
    assert!(a == b, "two replays of the same recording diverged");
}
