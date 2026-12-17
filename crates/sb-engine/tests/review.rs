//! Independent review of the engine. Every expectation here is derived from
//! `docs/spec/trading-rules.md` and `docs/spec/market-data-measurements.md` section 8 by hand, not
//! from the engine's own helpers, so a shared misunderstanding cannot hide in both.

mod common;

use std::collections::BTreeMap;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

const ZERO: Decimal = Decimal::ZERO;

fn ioc(coin: &str, side: Side, px: Decimal, sz: Decimal) -> OrderRequest {
    limit(coin, side, px, sz, Tif::Ioc)
}

fn buy(sz: Decimal) -> OrderRequest {
    ioc(BTC, Side::Bid, dec!(62074), sz)
}

fn sell(sz: Decimal) -> OrderRequest {
    ioc(BTC, Side::Ask, dec!(56163), sz)
}

fn eth_book(h: &mut H, t: u64) {
    h.ev(book(
        ETH,
        t,
        &[(dec!(1624.4), dec!(50)), (dec!(1624.3), dec!(50))],
        &[(dec!(1624.9), dec!(50)), (dec!(1625.0), dec!(50))],
    ));
    h.ev(ctx(ETH, t, dec!(1624.45), dec!(1625.0)));
}

fn queue(h: &H, account: &str, oid: Oid) -> QueueState {
    h.e.order_status(account, &OrderRef::Oid(oid))
        .and_then(|o| o.queue)
        .expect("queue")
}

// =============================================================================================
// 1. Position accounting
// =============================================================================================

#[test]
fn flip_through_zero_across_several_fills_of_one_order() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    let (_, fx) = h.place(A, buy(dec!(0.5)));
    let f = fills_of(&fx);
    assert_eq!(f.len(), 1);
    assert_eq!(
        (f[0].dir.as_str(), f[0].start_position, f[0].closed_pnl),
        ("Open Long", dec!(0), dec!(0))
    );
    // Sell 1.5: 1.0 @ 59118 (closes 0.5, opens 0.5 short), then 0.5 @ 59117 (adds to the short).
    let (st, fx) = h.place(A, sell(dec!(1.5)));
    let f = fills_of(&fx);
    assert_eq!(f.len(), 2);
    assert_eq!(
        (
            f[0].px,
            f[0].sz,
            f[0].dir.as_str(),
            f[0].start_position,
            f[0].closed_pnl
        ),
        (
            dec!(59118),
            dec!(1.0),
            "Long > Short",
            dec!(0.5),
            dec!(-0.5)
        )
    );
    assert_eq!(
        (
            f[1].px,
            f[1].sz,
            f[1].dir.as_str(),
            f[1].start_position,
            f[1].closed_pnl
        ),
        (dec!(59117), dec!(0.5), "Open Short", dec!(-0.5), dec!(0))
    );
    // Fees on each fill's own notional, taker rate.
    assert_eq!(f[0].fee, dec!(26.6031)); // 59118 * 1.0 * 0.00045
    assert_eq!(f[1].fee, dec!(13.301325)); // 59117 * 0.5 * 0.00045
    let PlaceStatus::Filled {
        total_sz, avg_px, ..
    } = st
    else {
        panic!("{st:?}")
    };
    assert_eq!(total_sz, dec!(1.5));
    assert_eq!(avg_px, (dec!(59118) + dec!(59117) * dec!(0.5)) / dec!(1.5));
    let s = h.e.clearinghouse_state(A);
    let p = &s.asset_positions[0];
    assert_eq!(p.szi, dec!(-1.0));
    assert_eq!(p.entry_px, dec!(59117.5)); // (59118*0.5 + 59117*0.5) / 1.0
    // cash = 10000 - open fee + realised - fees + short proceeds.
    let open_fee = dec!(13.301775); // 59119 * 0.5 * 0.00045
    let expect_cash = dec!(10000) - open_fee - dec!(0.5) - dec!(26.6031) - dec!(13.301325)
        + dec!(59117.5) * dec!(1.0);
    assert_eq!(s.margin_summary.total_raw_usd, expect_cash);
}

#[test]
fn short_side_adds_partial_close_and_full_close() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // Short 1.0 @ 59118, then 0.5 @ 59117: entry (59118 + 29558.5) / 1.5.
    h.place(A, sell(dec!(1.5)));
    let entry = (dec!(59118) + dec!(59117) * dec!(0.5)) / dec!(1.5);
    let p = h.e.clearinghouse_state(A).asset_positions[0].clone();
    // Displayed truncated to 6 − szDecimals = 1 decimal: 59117.666… shows as 59117.6.
    assert_eq!((p.szi, p.entry_px), (dec!(-1.5), dec!(59117.6)));
    // Buy back 0.5 @ 59119: short closes at a loss of (59119 - entry) * 0.5.
    let (_, fx) = h.place(A, buy(dec!(0.5)));
    let f = fills_of(&fx);
    assert_eq!(
        (f[0].dir.as_str(), f[0].start_position),
        ("Close Short", dec!(-1.5))
    );
    // Against the displayed entry 59117.6, as the venue reports it.
    assert_eq!(f[0].closed_pnl, -(dec!(59119) - dec!(59117.6)) * dec!(0.5));
    assert!(f[0].closed_pnl < ZERO);
    // Entry unchanged by the reduce (up to the micro-USDC truncation of the cost basis).
    let p = h.e.clearinghouse_state(A).asset_positions[0].clone();
    assert_eq!(p.entry_px, dec!(59117.6));
    assert!((p.entry_px - entry).abs() < dec!(0.1));
    // Close the remaining 1.0 @ 59120: flat, no position row.
    let (_, fx) = h.place(A, buy(dec!(1.0)));
    let f = fills_of(&fx);
    assert_eq!(
        (f[0].px, f[0].dir.as_str(), f[0].start_position),
        (dec!(59120), "Close Short", dec!(-1.0))
    );
    let s = h.e.clearinghouse_state(A);
    assert!(s.asset_positions.is_empty());
    // Flat: balance is exactly start + the trade flow - fees (`closedPnl` is against the
    // displayed entry, so it need not add up to the cash).
    let all = h.e.fills(A, 100);
    let flow: Decimal = all.iter().map(|f| -f.side.sign() * f.px * f.sz).sum();
    let fees: Decimal = all.iter().map(|f| f.fee).sum();
    assert_eq!(s.margin_summary.account_value, dec!(100000) + flow - fees);
    // And the trade flow is exactly proceeds minus cost.
    let proceeds = dec!(59118) + dec!(59117) * dec!(0.5);
    let cost = dec!(59119) * dec!(0.5) + dec!(59120);
    assert_eq!(flow, proceeds - cost);
}

/// xorshift64: a deterministic stream for the property tests.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn side(&mut self) -> Side {
        if self.below(2) == 0 {
            Side::Bid
        } else {
            Side::Ask
        }
    }
}

/// Independent model of one position: signed size and total cost of the open size.
#[derive(Default, Clone)]
struct Shadow {
    szi: Decimal,
    cost: Decimal,
}

impl Shadow {
    /// Returns (dir, closed pnl) for a fill, from section 12 of the trading rules.
    /// The venue's position accounting: realised PnL against the displayed entry (truncated to
    /// `entry_dp` decimals), and the cost basis left after a partial close truncated to 6.
    /// Returns the direction, the reported `closedPnl` and the exact PnL (the cash it moved).
    fn fill(
        &mut self,
        side: Side,
        px: Decimal,
        sz: Decimal,
        entry_dp: u32,
    ) -> (String, Decimal, Decimal) {
        let d = if side == Side::Bid { sz } else { -sz };
        let long = |b: bool| if b { "Long" } else { "Short" };
        if self.szi.is_zero() || (self.szi > ZERO) == (d > ZERO) {
            self.szi += d;
            self.cost += px * sz;
            return (format!("Open {}", long(d > ZERO)), ZERO, ZERO);
        }
        let was_long = self.szi > ZERO;
        let open = self.szi.abs();
        let closed = sz.min(open);
        let cost_closed = if closed == open {
            self.cost
        } else {
            self.cost
                - (self.cost * (open - closed) / open)
                    .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero)
        };
        let entry = (self.cost / open)
            .round_dp_with_strategy(entry_dp, rust_decimal::RoundingStrategy::ToZero);
        let pnl = if was_long {
            (px - entry) * closed
        } else {
            (entry - px) * closed
        };
        let exact = if was_long {
            px * closed - cost_closed
        } else {
            cost_closed - px * closed
        };
        self.cost -= cost_closed;
        self.szi += d;
        if sz > open {
            self.cost = px * (sz - open);
            let dir = if was_long {
                "Long > Short"
            } else {
                "Short > Long"
            };
            return (dir.into(), pnl, exact);
        }
        (format!("Close {}", long(was_long)), pnl, exact)
    }
}

enum ReplayInput {
    Event(MarketEvent),
    Execute(Submission),
}

/// Drives an engine with a pseudo-random but deterministic stream of market events and commands
/// for three accounts in two coins, and keeps the books of every fill, funding payment and
/// liquidation. Accounts A and B are well funded; C is small and trades at high leverage, so it
/// is liquidated, uses isolated margin and places trigger orders.
struct Driver {
    rng: Rng,
    t: u64,
    req: u64,
    mid: BTreeMap<&'static str, Decimal>,
    /// Per account: realised pnl, fees, funding received, liquidation balance adjustments.
    ledger: BTreeMap<String, (Decimal, Decimal, Decimal, Decimal)>,
    /// Per account: everything deposited.
    deposits: BTreeMap<String, Decimal>,
    shadow: BTreeMap<(String, String), Shadow>,
    fills: usize,
    maker_fills: usize,
    flips: usize,
    liquidations: usize,
    backstops: usize,
    trigger_fills: usize,
    isolated_fills: usize,
    all_fx: Vec<Effect>,
    inputs: Vec<ReplayInput>,
    terminal: std::collections::BTreeSet<Oid>,
    executed: BTreeMap<Oid, (Decimal, Decimal)>,
}

const START: Decimal = dec!(250000);
const START_C: Decimal = dec!(1000);
const C: &str = "0x00000000000000000000000000000000000000cc";
const ACCOUNTS: [&str; 3] = [A, B, C];

impl Driver {
    fn new(seed: u64) -> (Engine, Self) {
        let mut e = Engine::default();
        e.apply_event(&MarketEvent::Meta {
            time_ms: 1,
            assets: metas(),
        });
        let mut d = Driver {
            rng: Rng(seed),
            t: 1000,
            req: 0,
            mid: BTreeMap::from([(BTC, dec!(59000)), (ETH, dec!(1650.0))]),
            ledger: BTreeMap::new(),
            deposits: BTreeMap::new(),
            shadow: BTreeMap::new(),
            fills: 0,
            maker_fills: 0,
            flips: 0,
            liquidations: 0,
            backstops: 0,
            trigger_fills: 0,
            isolated_fills: 0,
            all_fx: Vec::new(),
            inputs: vec![ReplayInput::Event(MarketEvent::Meta {
                time_ms: 1,
                assets: metas(),
            })],
            terminal: Default::default(),
            executed: Default::default(),
        };
        for a in ACCOUNTS {
            let start = if a == C { START_C } else { START };
            d.deposits.insert(a.to_string(), start);
            let fx = d.execute(
                &mut e,
                Submission {
                    request_id: 0,
                    account: a.into(),
                    apply_at: 0,
                    command: Command::CreateAccount {
                        balance: Some(start),
                    },
                    tx_hash: None,
                },
            );
            d.absorb(&e, fx);
        }
        for c in [BTC, ETH] {
            d.publish_book(&mut e, c);
        }
        (e, d)
    }

    fn execute(&mut self, e: &mut Engine, sub: Submission) -> Vec<Effect> {
        self.inputs.push(ReplayInput::Execute(sub.clone()));
        e.execute(sub)
    }

    fn event(&mut self, e: &mut Engine, ev: MarketEvent) -> Vec<Effect> {
        self.inputs.push(ReplayInput::Event(ev.clone()));
        e.apply_event(&ev)
    }

    fn tick(coin: &str) -> Decimal {
        if coin == BTC { dec!(1) } else { dec!(0.1) }
    }

    fn lot(&mut self, coin: &str) -> Decimal {
        if coin == BTC {
            Decimal::new(self.rng.below(60) as i64 + 1, 3) // 0.001 .. 0.060
        } else {
            Decimal::new(self.rng.below(20000) as i64 + 100, 4) // 0.01 .. 2.01
        }
    }

    fn publish_book(&mut self, e: &mut Engine, coin: &'static str) {
        let (mid, tick) = (self.mid[coin], Self::tick(coin));
        let mut bids = Vec::new();
        let mut asks = Vec::new();
        for k in 1..=6u32 {
            let k = Decimal::from(k);
            bids.push((mid - k * tick, self.lot(coin) * dec!(3)));
            asks.push((mid + k * tick, self.lot(coin) * dec!(3)));
        }
        let fx = self.event(e, book(coin, self.t, &bids, &asks));
        self.absorb(e, fx);
        // Mark and oracle deliberately off the mid and off each other.
        let mark = mid + tick * dec!(0.37);
        let oracle = mid - tick * dec!(2.11);
        let fx = self.event(e, ctx(coin, self.t, mark, oracle));
        self.absorb(e, fx);
    }

    /// Book-keep the effects and check every fill against the shadow model.
    fn absorb(&mut self, e: &Engine, fx: Vec<Effect>) {
        for x in &fx {
            match x {
                Effect::OrderUpdate { order } => {
                    // Triggered is a notification; the child may still rest.
                    if matches!(order.status, OrderStatus::Open | OrderStatus::Triggered) {
                        assert!(
                            !self.terminal.contains(&order.oid),
                            "reopened {}",
                            order.oid
                        );
                    } else {
                        self.terminal.insert(order.oid);
                    }
                }
                Effect::Fill { account, fill } => {
                    assert!(!self.terminal.contains(&fill.oid), "late fill {}", fill.oid);
                    let o = e.order_status(account, &OrderRef::Oid(fill.oid)).unwrap();
                    // Zero-size position TP/SL orders take their size at trigger time.
                    let cap = if o.is_position_tpsl && o.orig_sz.is_zero() {
                        fill.start_position.abs()
                    } else {
                        o.orig_sz
                    };
                    let (total, original) = self.executed.entry(fill.oid).or_insert((ZERO, cap));
                    *total += fill.sz;
                    assert!(*total <= *original, "overfill {o:?}");
                    let l = self.ledger.entry(account.clone()).or_default();
                    l.1 += fill.fee + fill.builder_fee.unwrap_or_default();
                    let s = self
                        .shadow
                        .entry((account.clone(), fill.coin.clone()))
                        .or_default();
                    let lot = if fill.coin == BTC { 5 } else { 4 };
                    assert!(
                        fill.sz > ZERO && rules::is_valid_size(fill.sz, lot),
                        "fill size {} is not a whole number of lots",
                        fill.sz
                    );
                    assert_eq!(fill.start_position, s.szi, "startPosition");
                    let (dir, pnl, exact) = s.fill(fill.side, fill.px, fill.sz, 6 - lot);
                    // The cash ledger follows the exact PnL; `closedPnl` is checked against the
                    // venue's displayed-entry formula below.
                    self.ledger.entry(account.clone()).or_default().0 += exact;
                    match &fill.liquidation {
                        // A liquidation only ever closes: a backstop reads "Liquidated Cross Long"
                        // and so on.
                        Some(l) if l.method == LiquidationMethod::Adl => {
                            // ADL closes the counterparty against the insolvent trader at mark.
                            assert_ne!(l.liquidated_user, *account);
                            assert_eq!(fill.px, l.mark_px);
                            assert!(dir.starts_with("Close"));
                            assert_eq!(fill.dir, "Auto-Deleveraging");
                            assert!(!fill.crossed);
                        }
                        Some(l) if l.method == LiquidationMethod::Backstop => {
                            assert_eq!(l.liquidated_user, *account);
                            assert!(dir.starts_with("Close"), "liquidation flipped: {dir}");
                            assert!(fill.dir.starts_with("Liquidated "), "{}", fill.dir);
                            assert!(fill.dir.ends_with(&dir[6..]), "{} vs {dir}", fill.dir);
                            assert!(!fill.crossed);
                        }
                        // A book liquidation reads like any close.
                        Some(l) => {
                            assert_eq!(l.liquidated_user, *account);
                            assert!(dir.starts_with("Close"), "liquidation flipped: {dir}");
                            assert_eq!(fill.dir, dir);
                        }
                        None => assert_eq!(fill.dir, dir),
                    }
                    assert!(
                        (fill.closed_pnl - pnl).abs() < dec!(0.000000001),
                        "closedPnl {} vs {}",
                        fill.closed_pnl,
                        pnl
                    );
                    let rate = if fill.crossed {
                        dec!(0.00045)
                    } else {
                        dec!(0.00015)
                    };
                    let backstop = fill.liquidation.as_ref().is_some_and(|l| {
                        matches!(
                            l.method,
                            LiquidationMethod::Backstop | LiquidationMethod::Adl
                        )
                    });
                    let fee = if backstop {
                        ZERO
                    } else {
                        (fill.px * fill.sz * rate).trunc_with_scale(6)
                    };
                    assert_eq!(fill.fee, fee);
                    if e.order_status(account, &OrderRef::Oid(fill.oid))
                        .is_some_and(|o| o.trigger.is_some())
                    {
                        self.trigger_fills += 1;
                    }
                    if e.is_isolated(account, &fill.coin) {
                        self.isolated_fills += 1;
                    }
                    self.fills += 1;
                    if !fill.crossed {
                        self.maker_fills += 1;
                    }
                    if dir.contains('>') {
                        self.flips += 1;
                    }
                }
                Effect::Funding { account, payment } => {
                    self.ledger.entry(account.clone()).or_default().2 += payment.usdc;
                }
                Effect::Liquidation { account, event } => {
                    self.ledger.entry(account.clone()).or_default().3 += event.balance_adjustment;
                    self.liquidations += 1;
                    if event.method == LiquidationMethod::Backstop {
                        self.backstops += 1;
                    }
                }
                _ => {}
            }
        }
        self.all_fx.extend(fx);
        self.check(e);
    }

    /// After a mark update every account is either above maintenance or has no positions left
    /// in the part that was liquidatable: equity never stays below maintenance with positions
    /// open, so it can never silently go negative.
    fn check_solvent(&self, e: &Engine) {
        for a in ACCOUNTS {
            let s = e.clearinghouse_state(a);
            let cross_open = s
                .asset_positions
                .iter()
                .any(|p| p.isolated_raw_usd.is_none());
            if cross_open {
                assert!(
                    s.cross_margin_summary.account_value >= s.cross_maintenance_margin_used,
                    "{a}: cross value {} below maintenance {} with positions open",
                    s.cross_margin_summary.account_value,
                    s.cross_maintenance_margin_used
                );
            }
            for p in s
                .asset_positions
                .iter()
                .filter(|p| p.isolated_raw_usd.is_some())
            {
                let meta = e.asset(&p.coin).expect("meta");
                let mm = rules::maintenance_margin(meta, p.position_value);
                assert!(
                    p.margin_used >= mm,
                    "{a}: isolated {} equity {} below maintenance {mm}",
                    p.coin,
                    p.margin_used
                );
            }
        }
    }

    /// Cash conservation, exact: nothing but realised PnL, fees and funding may move the books.
    fn check(&self, e: &Engine) {
        for a in ACCOUNTS {
            let Some(acct) = e.account(a) else { continue };
            assert!(
                acct.open_orders.is_disjoint(&self.terminal),
                "terminal order on book"
            );
            let (pnl, fees, funding, adjust) = self.ledger.get(a).cloned().unwrap_or_default();
            let start = self.deposits.get(a).copied().unwrap_or_default() + adjust;
            let mut cost_basis = ZERO;
            let mut upnl = ZERO;
            let mut pos_value = ZERO;
            for (coin, p) in &acct.positions {
                let s = self
                    .shadow
                    .get(&(a.to_string(), coin.clone()))
                    .cloned()
                    .unwrap_or_default();
                assert_eq!(p.szi, s.szi, "{a} {coin} szi");
                assert!(
                    (p.entry_ntl - s.cost).abs() < dec!(0.000000001),
                    "{a} {coin} cost basis {} vs {}",
                    p.entry_ntl,
                    s.cost
                );
                if p.szi.is_zero() {
                    assert_eq!(p.entry_ntl, ZERO, "flat position keeps no cost basis");
                    continue;
                }
                let sign = if p.szi > ZERO { dec!(1) } else { dec!(-1) };
                cost_basis += sign * p.entry_ntl;
                let mark = e.reference_px(coin).expect("mark");
                pos_value += p.szi * mark;
                upnl += p.szi * mark - sign * p.entry_ntl;
            }
            // cash (cross balance plus isolated margin) + cost of open positions == deposits +
            // realised - fees + funding + liquidation adjustments. Exact.
            let cash = acct.total_cash();
            assert_eq!(
                cash + cost_basis,
                start + pnl - fees + funding,
                "{a}: cash is not conserved (off by {})",
                cash + cost_basis - (start + pnl - fees + funding)
            );
            // The same statement in the terms a user sees: equity change == realised +
            // unrealised - fees + funding.
            let s = e.clearinghouse_state(a);
            assert_eq!(s.margin_summary.account_value, cash + pos_value);
            assert_eq!(s.margin_summary.total_raw_usd, cash);
            assert_eq!(
                s.margin_summary.account_value - start,
                pnl + upnl - fees + funding
            );
            // Section 12: whole account = cross account + isolated margin.
            let iso: Decimal = s
                .asset_positions
                .iter()
                .filter(|p| p.isolated_raw_usd.is_some())
                .map(|p| p.margin_used)
                .sum();
            assert_eq!(
                s.margin_summary.account_value,
                s.cross_margin_summary.account_value + iso
            );
            let shown: Decimal = s.asset_positions.iter().map(|p| p.unrealized_pnl).sum();
            assert!((shown - upnl).abs() < dec!(0.000000000001));
        }
    }

    fn command(&mut self, e: &mut Engine, account: &str, command: Command) {
        self.req += 1;
        let fx = self.execute(
            e,
            Submission {
                request_id: self.req,
                account: account.into(),
                apply_at: self.t,
                command,
                tx_hash: None,
            },
        );
        self.absorb(e, fx);
    }

    fn order(&mut self, e: &mut Engine, account: &str, o: OrderRequest) {
        self.command(
            e,
            account,
            Command::Order {
                orders: vec![o],
                grouping: Grouping::Na,
                builder: None,
            },
        );
    }

    fn step(&mut self, e: &mut Engine) {
        self.t += 1 + self.rng.below(700);
        let coin: &'static str = if self.rng.below(2) == 0 { BTC } else { ETH };
        let account = ACCOUNTS[self.rng.below(3) as usize];
        let (mid, tick) = (self.mid[coin], Self::tick(coin));
        // C trades bigger relative to its balance, so leverage bites.
        let scale = if account == C { dec!(10) } else { dec!(1) };
        match self.rng.below(112) {
            0..=29 => {
                // Taker: an IOC well through the touch, sometimes large enough to flip.
                let mut side = self.rng.side();
                let mut sz = self.lot(coin) * scale;
                let szi = e
                    .account(account)
                    .and_then(|a| a.positions.get(coin))
                    .map_or(ZERO, |p| p.szi);
                if account == C && self.rng.below(2) == 0 {
                    // Use most of the free margin, adding to the position: leverage bites.
                    let s = e.clearinghouse_state(C);
                    let free = s.cross_margin_summary.account_value
                        - s.cross_margin_summary.total_margin_used;
                    let lev = Decimal::from(e.leverage_of(C, coin));
                    let dp = if coin == BTC { 3 } else { 2 };
                    let bp = (free * lev * dec!(0.8) / mid).round_dp(dp);
                    if bp > ZERO {
                        sz = bp;
                        if !szi.is_zero() {
                            side = if szi > ZERO { Side::Bid } else { Side::Ask };
                        }
                    }
                }
                if self.rng.below(5) == 0 && !szi.is_zero() {
                    // Through zero in one order (often across several levels).
                    side = if szi > ZERO { Side::Ask } else { Side::Bid };
                    sz += szi.abs();
                }
                let px = mid + side.sign() * tick * dec!(4);
                self.order(e, account, ioc(coin, side, px, sz));
            }
            30..=47 => {
                // Maker: rest at or just behind the touch.
                let side = self.rng.side();
                let back = Decimal::from(1 + self.rng.below(3));
                let px = mid - side.sign() * tick * back;
                let sz = self.lot(coin);
                self.order(e, account, limit(coin, side, px, sz, Tif::Gtc));
            }
            48..=69 => {
                // A real trade at or behind the touch.
                let aggressor = self.rng.side();
                let depth = Decimal::from(1 + self.rng.below(3));
                let px = mid + aggressor.sign() * tick * depth;
                let sz = self.lot(coin) * dec!(2);
                let fx = self.event(e, trade(coin, self.t, px, sz, aggressor));
                self.absorb(e, fx);
            }
            70..=84 => {
                let step = Decimal::from(self.rng.below(7)) - dec!(3);
                let mut next = mid + step * tick;
                let roll = self.rng.below(25);
                if roll < 6 {
                    // A move of 0.3-1.5% (often), or 2-8% (rarely), either way: liquidations
                    // through the book and through the backstop, and triggers.
                    let pct = if roll == 0 {
                        Decimal::new(self.rng.below(61) as i64 + 20, 3)
                    } else {
                        Decimal::new(self.rng.below(13) as i64 + 3, 3)
                    };
                    let jump = (mid * pct / tick).floor() * tick;
                    next = if self.rng.below(2) == 0 {
                        mid + jump
                    } else {
                        mid - jump
                    };
                }
                self.mid.insert(coin, next);
                self.publish_book(e, coin);
                self.check_solvent(e);
            }
            85..=89 => {
                let rate = Decimal::new(self.rng.below(4001) as i64 - 2000, 7);
                let oracle = mid - tick * dec!(1.3);
                let hour = self.t / 3_600_000 * 3_600_000 + 3_600_000;
                self.t = hour;
                let fx = self.event(
                    e,
                    MarketEvent::FundingSettlement {
                        coin: coin.into(),
                        time_ms: hour,
                        rate,
                        oracle_px: oracle,
                    },
                );
                self.absorb(e, fx);
            }
            90..=93 => {
                if let Some(o) = e.open_orders(account).first().cloned() {
                    self.command(
                        e,
                        account,
                        Command::Cancel {
                            cancels: vec![(o.coin, o.oid)],
                        },
                    );
                }
            }
            94..=96 => {
                let b = self.lot(coin);
                let fx = self.event(
                    e,
                    bbo(coin, self.t, (mid - tick, b), (mid + tick, b * dec!(2))),
                );
                self.absorb(e, fx);
            }
            97..=99 => {
                let leverage = 3 + self.rng.below(18) as u32;
                // Cross or isolated; switching with an open position is refused.
                let is_cross = account != C || self.rng.below(2) == 0;
                self.command(
                    e,
                    account,
                    Command::UpdateLeverage {
                        coin: coin.into(),
                        is_cross,
                        leverage,
                    },
                );
            }
            100..=105 => {
                // A reduce-only stop or take profit on the open position, a few ticks out.
                let szi = e
                    .account(account)
                    .and_then(|a| a.positions.get(coin))
                    .map_or(ZERO, |p| p.szi);
                if szi.is_zero() {
                    return;
                }
                let side = if szi > ZERO { Side::Ask } else { Side::Bid };
                let tpsl = if self.rng.below(2) == 0 {
                    Tpsl::Sl
                } else {
                    Tpsl::Tp
                };
                let away = Decimal::from(2 + self.rng.below(30)) * tick;
                // Stops sit on the losing side of the mark, take profits on the winning side.
                let below = (tpsl == Tpsl::Sl) == (side == Side::Ask);
                let px = if below { mid - away } else { mid + away };
                let sz = if self.rng.below(3) == 0 {
                    szi.abs()
                } else {
                    ZERO
                };
                let is_market = self.rng.below(4) != 0;
                let grouping = if sz.is_zero() {
                    Grouping::PositionTpsl
                } else {
                    Grouping::Na
                };
                self.command(
                    e,
                    account,
                    Command::Order {
                        orders: vec![OrderRequest {
                            coin: coin.into(),
                            side,
                            limit_px: px,
                            sz,
                            reduce_only: true,
                            kind: OrderKind::Trigger {
                                is_market,
                                trigger_px: px,
                                tpsl,
                            },
                            cloid: None,
                        }],
                        grouping,
                        builder: None,
                    },
                );
            }
            106..=108 => {
                let amount = Decimal::from(self.rng.below(200)) - dec!(80);
                self.command(
                    e,
                    account,
                    Command::UpdateIsolatedMargin {
                        coin: coin.into(),
                        amount,
                    },
                );
            }
            _ => {
                // Top up a small account that was wiped out, so it keeps trading.
                let value = e.clearinghouse_state(account).margin_summary.account_value;
                if account == C && value < dec!(300) {
                    *self.deposits.entry(account.to_string()).or_default() += START_C;
                    self.command(e, account, Command::Fund { amount: START_C });
                }
            }
        }
    }
}

#[test]
fn cash_is_conserved_over_long_random_sequences() {
    let (mut total_liq, mut total_backstop, mut total_trigger, mut total_isolated) = (0, 0, 0, 0);
    for seed in [0x9E3779B97F4A7C15u64, 42, 20261120, 7, 1_000_003] {
        let (mut e, mut d) = Driver::new(seed);
        for _ in 0..3000 {
            d.step(&mut e);
        }
        let mut replay = Engine::default();
        let mut outputs = d.all_fx.iter();
        for input in &d.inputs {
            let fx = match input {
                ReplayInput::Event(ev) => replay.apply_event(ev),
                ReplayInput::Execute(cmd) => replay.execute(cmd.clone()),
            };
            for effect in fx {
                assert_eq!(outputs.next(), Some(&effect));
            }
        }
        assert!(outputs.next().is_none());
        assert!(serde_json::to_vec(&e).unwrap() == serde_json::to_vec(&replay).unwrap());
        // The sequence must actually have exercised the interesting paths.
        assert!(d.fills > 500, "fills {}", d.fills);
        assert!(d.maker_fills > 30, "maker fills {}", d.maker_fills);
        assert!(d.flips > 20, "flips {}", d.flips);
        println!(
            "seed {seed}: fills {} maker {} flips {} liquidations {} (backstop {}) trigger fills {} isolated fills {}",
            d.fills,
            d.maker_fills,
            d.flips,
            d.liquidations,
            d.backstops,
            d.trigger_fills,
            d.isolated_fills
        );
        total_liq += d.liquidations;
        total_backstop += d.backstops;
        total_trigger += d.trigger_fills;
        total_isolated += d.isolated_fills;
    }
    // Liquidations through the book and through the backstop both happened.
    assert!(total_backstop > 0, "no backstop liquidation");
    assert!(
        total_liq - total_backstop > 2,
        "book liquidations {}",
        total_liq - total_backstop
    );
    assert!(total_trigger > 50, "trigger fills {total_trigger}");
    assert!(total_isolated > 50, "isolated fills {total_isolated}");
}

// =============================================================================================
// 2. Margin
// =============================================================================================

#[test]
fn worked_example_of_section_11_4() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.place(A, buy(dec!(0.1)));
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.account_value, dec!(997.339645));
    assert_eq!(s.margin_summary.total_margin_used, dec!(295.595));
    assert_eq!(s.margin_summary.total_ntl_pos, dec!(5911.9));
    assert_eq!(
        s.margin_summary.total_raw_usd,
        dec!(997.339645) - dec!(5911.9)
    );
    assert_eq!(s.cross_maintenance_margin_used, dec!(73.89875));
    assert_eq!(s.withdrawable, dec!(406.149645));
    let liq = s.asset_positions[0].liquidation_px.expect("liq");
    assert_eq!(liq.round_dp(4), dec!(49767.6998));
    // 40x: margin halves, the 10% rule still binds, liquidation price does not move.
    let (o, _) = h.cmd(
        A,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 40,
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.margin_summary.total_margin_used, dec!(147.7975));
    assert_eq!(s.withdrawable, dec!(406.149645));
    assert_eq!(s.asset_positions[0].liquidation_px, Some(liq));
    assert_eq!(s.asset_positions[0].leverage, 40);
}

#[test]
fn initial_margin_at_placement() {
    const MARGIN: &str = "Insufficient margin to place order. asset=0";
    // 1000 USDC at 20x and mark 59119 buys at most 1000 * 20 / 59119 = 0.33830 BTC.
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(h.err(A, buy(dec!(0.34))), MARGIN);
    let (st, _) = h.place(A, buy(dec!(0.33)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");

    // Increasing: long 0.33 uses 0.33 * 59119 / 20 = 975.4635 of ~991 equity.
    assert_eq!(h.err(A, buy(dec!(0.01))), MARGIN);
    // Reducing never needs margin, even with no free margin left.
    let (st, _) = h.place(A, sell(dec!(0.2)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    // Flipping long 0.13 -> short 0.2 only needs margin for the 0.07 beyond the current size:
    // 0.07 * 59119 / 20 = 206.9, well inside what is free.
    let (st, _) = h.place(A, sell(dec!(0.33)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert_eq!(
        h.e.clearinghouse_state(A).asset_positions[0].szi,
        dec!(-0.2)
    );
    // Flipping short 0.2 -> long 0.6 needs 0.4 * 59119 / 20 = 1182 > equity: rejected.
    assert_eq!(h.err(A, buy(dec!(0.8))), MARGIN);

    // Resting orders reserve margin: a 0.2 bid at 59000 holds 590, so 0.2 more (591.19) fails
    // and 0.1 more (295.6) passes.
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.2), Tif::Gtc));
    assert_eq!(
        h.e.clearinghouse_state(A).withdrawable,
        dec!(1000) - dec!(590)
    );
    assert_eq!(h.err(A, buy(dec!(0.2))), MARGIN);
    let (st, _) = h.place(A, buy(dec!(0.1)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
}

#[test]
fn leverage_changes_with_an_open_position() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.place(A, buy(dec!(0.3))); // margin at 20x: 886.785, equity ~992
    let lev = |h: &mut H, l: u32| {
        h.cmd(
            A,
            Command::UpdateLeverage {
                coin: BTC.into(),
                is_cross: true,
                leverage: l,
            },
        )
        .0
    };
    // 10x would need 1773.57: refused, and the setting stays at 20.
    assert!(matches!(lev(&mut h, 10), CommandOutcome::Error(_)));
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.asset_positions[0].leverage, 20);
    assert_eq!(s.margin_summary.total_margin_used, dec!(886.785));
    // 18x needs 985.3167 < equity: accepted.
    assert_eq!(lev(&mut h, 18), CommandOutcome::Default);
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.asset_positions[0].leverage, 18);
    assert_eq!(
        s.margin_summary.total_margin_used,
        dec!(0.3) * dec!(59119) / dec!(18)
    );
    // Out of range.
    assert!(matches!(lev(&mut h, 0), CommandOutcome::Error(_)));
    assert!(matches!(lev(&mut h, 41), CommandOutcome::Error(_)));
    assert_eq!(lev(&mut h, 40), CommandOutcome::Default);
    // Return on equity uses the new leverage.
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.asset_positions[0].return_on_equity, ZERO);
}

#[test]
fn maintenance_margin_at_tier_boundaries() {
    let m = metas();
    let (btc, eth, ena, xyz) = (&m[0], &m[1], &m[2], &m[3]);
    let close = |a: Decimal, b: Decimal| (a - b).abs() < dec!(0.000000000001);
    // BTC (table 56): 1.25% below 150M; above, 2.5% - 1,875,000.
    assert_eq!(
        rules::maintenance_margin(btc, dec!(149999999.99)),
        dec!(1874999.999875)
    );
    assert_eq!(
        rules::maintenance_margin(btc, dec!(150000000)),
        dec!(1875000)
    );
    assert_eq!(
        rules::maintenance_margin(btc, dec!(150000000.01)),
        dec!(1875000.00025)
    );
    assert_eq!(
        rules::maintenance_margin(btc, dec!(300000000)),
        dec!(5625000)
    );
    // ETH (table 55): 2% below 100M; above, 1/30 - 1,333,333.33.
    assert_eq!(
        rules::maintenance_margin(eth, dec!(99999999)),
        dec!(1999999.98)
    );
    assert!(close(
        rules::maintenance_margin(eth, dec!(100000000)),
        dec!(2000000)
    ));
    // 250M / 30 - 100M * (1/30 - 1/50) = 7,000,000.
    assert!(close(
        rules::maintenance_margin(eth, dec!(250000000)),
        dec!(7000000)
    ));
    // ENA (table 52): 5% below 20M; above, 10% - 1,000,000.
    assert_eq!(
        rules::maintenance_margin(ena, dec!(20000000)),
        dec!(1000000)
    );
    assert_eq!(
        rules::maintenance_margin(ena, dec!(30000000)),
        dec!(2000000)
    );
    // No table: one tier at the asset's max leverage (30x -> 1/60).
    assert!(close(rules::maintenance_margin(xyz, dec!(6000)), dec!(100)));
    // The tier decides which leverage a position may use.
    assert_eq!(rules::tier_for(btc, dec!(149999999)).max_leverage, 40);
    assert_eq!(rules::tier_for(btc, dec!(150000001)).max_leverage, 20);
}

#[test]
fn a_position_may_not_enter_a_tier_below_the_leverage_setting() {
    // ENA tier 1 starts at 20M and allows 5x. At 10x a position growing to 22M is refused; at 5x
    // it passes. One order may not exceed ENA's caps (trading-rules 4.2: $2M market, $20M limit),
    // so the position is built from ten IOC buys of 3,999,000 @ 0.5001 (1,999,899.90 each, under
    // the $2M IOC cap); costed at min(limit, mark) = 0.5 that is 39,990,000 x 0.5 = 19,995,000,
    // still tier 0.
    let mut h = H::new();
    h.open(A, dec!(100000000));
    h.ev(book(
        "ENA",
        2000,
        &[(dec!(0.5), dec!(900000000))],
        &[(dec!(0.5001), dec!(900000000))],
    ));
    h.ev(ctx("ENA", 2000, dec!(0.5), dec!(0.5)));
    for _ in 0..10 {
        let (st, _) = h.place(
            A,
            limit("ENA", Side::Bid, dec!(0.5001), dec!(3999000), Tif::Ioc),
        );
        assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    }
    // One more: (39,990,000 + 3,999,000) x 0.5 = 21,994,500 enters tier 1.
    let big = limit("ENA", Side::Bid, dec!(0.5001), dec!(3999000), Tif::Ioc);
    assert_eq!(
        h.err(A, big.clone()),
        "Order would cause position to exceed margin tier limit at current leverage"
    );
    h.cmd(
        A,
        Command::UpdateLeverage {
            coin: "ENA".into(),
            is_cross: true,
            leverage: 5,
        },
    );
    let (st, _) = h.place(A, big);
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
}

#[test]
fn liquidation_price_and_withdrawable_in_a_two_position_cross_account() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    eth_book(&mut h, 2000);
    h.place(A, buy(dec!(0.5))); // 0.5 BTC @ 59119, fee 13.301775
    h.place(A, ioc(ETH, Side::Ask, dec!(1600), dec!(10))); // -10 ETH @ 1624.4, fee 7.3098
    let s = h.e.clearinghouse_state(A);
    // cash = 5000 - 29559.5 - 13.301775 + 16244 - 7.3098; value adds 0.5*59119 - 10*1624.45.
    let av = dec!(5000) - dec!(13.301775) - dec!(7.3098) - dec!(0.5);
    assert_eq!(av, dec!(4978.888425));
    assert_eq!(s.margin_summary.account_value, av);
    assert_eq!(
        s.margin_summary.total_ntl_pos,
        dec!(29559.5) + dec!(16244.5)
    );
    // Maintenance: BTC 29559.5 / 80, ETH 16244.5 / 50.
    let mm = dec!(369.49375) + dec!(324.89);
    assert_eq!(s.cross_maintenance_margin_used, mm);
    // Initial margin at 20x each: 1477.975 + 812.225 = 2290.2; the 10% rule (4580.4) binds.
    assert_eq!(s.margin_summary.total_margin_used, dec!(2290.2));
    assert_eq!(s.withdrawable, av - dec!(4580.4));
    // 11.2 with the whole account's margin available to each position.
    let avail = av - mm;
    let btc_liq = dec!(59119) - avail / dec!(0.5) / dec!(0.9875);
    let eth_liq = dec!(1624.45) + avail / dec!(10) / dec!(1.02);
    let by = |c: &str| {
        s.asset_positions
            .iter()
            .find(|p| p.coin == c)
            .expect("position")
            .liquidation_px
            .expect("liq")
    };
    assert!((by(BTC) - btc_liq).abs() < dec!(0.0000000001));
    assert!((by(ETH) - eth_liq).abs() < dec!(0.0000000001));
    assert_eq!(by(BTC).round_dp(3), dec!(50441.522));
    assert_eq!(by(ETH).round_dp(3), dec!(2044.499));
    // At the BTC liquidation price (ETH held constant) equity equals maintenance margin.
    let av_at = av - dec!(0.5) * (dec!(59119) - btc_liq);
    let mm_at = dec!(0.5) * btc_liq / dec!(80) + dec!(324.89);
    assert!((av_at - mm_at).abs() < dec!(0.0000001));
}

#[test]
fn liquidation_prices_of_the_captured_account_are_reproduced() {
    // fixtures/info/clearinghouseState.response.json is a protocol vault whose positions use 50x
    // for maintenance (trading-rules 9.3). Feed its own totals through the formula.
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/info/clearinghouseState.response.json"
    ))
    .expect("fixture");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("json");
    let d = |x: &serde_json::Value| -> Decimal { x.as_str().expect("str").parse().expect("dec") };
    let av = d(&v["crossMarginSummary"]["accountValue"]);
    let mm = d(&v["crossMaintenanceMarginUsed"]);
    let mut seen = 0;
    for ap in v["assetPositions"].as_array().expect("positions") {
        let p = &ap["position"];
        let szi = d(&p["szi"]);
        let mark = d(&p["positionValue"]) / szi.abs();
        let max = p["maxLeverage"].as_u64().expect("max") as u32;
        let meta = asset(p["coin"].as_str().expect("coin"), 0, 0, max, &[]);
        let got = rules::liquidation_px(&meta, szi, mark, av - mm);
        match p["liquidationPx"].as_str() {
            None => assert_eq!(got, None, "{}", p["coin"]),
            Some(want) => {
                let want: Decimal = want.parse().expect("dec");
                let got = got.expect("liq");
                // The exchange computes in binary floating point: equal to ~11 digits.
                assert!(
                    ((got - want) / want).abs() < dec!(0.000000001),
                    "{} {got} {want}",
                    p["coin"]
                );
            }
        }
        seen += 1;
    }
    assert!(seen >= 3);
}

// =============================================================================================
// 3. Taker matching
// =============================================================================================

#[test]
fn taker_walks_levels_and_stops_at_its_limit() {
    let mut h = H::new();
    h.open(A, dec!(1000000));
    // Limit exactly at the second level: 0.5 @ 59119, 0.5 @ 59120, nothing at 59121.
    let (st, fx) = h.place(A, ioc(BTC, Side::Bid, dec!(59120), dec!(1.0)));
    let f = fills_of(&fx);
    assert_eq!(
        f.iter().map(|f| (f.px, f.sz)).collect::<Vec<_>>(),
        vec![(dec!(59119), dec!(0.5)), (dec!(59120), dec!(0.5))]
    );
    assert!(f.iter().all(|f| f.crossed));
    assert_eq!(
        st,
        PlaceStatus::Filled {
            oid: f[0].oid,
            total_sz: dec!(1.0),
            avg_px: dec!(59119.5),
            cloid: None
        }
    );
    // The level is used up for the next paper taker until it is sampled again: 0.5 left at
    // 59120, then 59121.
    h.open(B, dec!(1000000));
    let (st, fx) = h.place(B, ioc(BTC, Side::Bid, dec!(59121), dec!(0.7)));
    let f = fills_of(&fx);
    assert_eq!(
        f.iter().map(|f| (f.px, f.sz)).collect::<Vec<_>>(),
        vec![(dec!(59120), dec!(0.5)), (dec!(59121), dec!(0.2))]
    );
    let PlaceStatus::Filled {
        total_sz, avg_px, ..
    } = st
    else {
        panic!("{st:?}")
    };
    assert_eq!(total_sz, dec!(0.7));
    assert_eq!(
        avg_px,
        (dec!(59120) * dec!(0.5) + dec!(59121) * dec!(0.2)) / dec!(0.7)
    );
}

#[test]
fn ioc_partial_none_and_beyond_visible_depth() {
    let mut h = H::new();
    h.open(A, dec!(1000000));
    // Limit below the best ask: nothing to match.
    assert_eq!(
        h.err(A, ioc(BTC, Side::Bid, dec!(59118), dec!(0.1))),
        "Order could not immediately match against any resting orders. asset=0"
    );
    assert!(h.e.fills(A, 10).is_empty());
    // Limit at the best ask, larger than the level: partial fill, remainder canceled.
    let (st, fx) = h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.7)));
    let PlaceStatus::Filled { total_sz, oid, .. } = st else {
        panic!("{st:?}")
    };
    assert_eq!(total_sz, dec!(0.5));
    assert_eq!(fills_of(&fx).len(), 1);
    assert!(h.e.open_orders(A).is_empty());
    assert!(!h.status(A, oid).is_open());
    // Larger than everything visible: takes the 3.0 that is left and stops.
    let (st, _) = h.place(A, buy(dec!(10)));
    let PlaceStatus::Filled {
        total_sz, avg_px, ..
    } = st
    else {
        panic!("{st:?}")
    };
    assert_eq!(total_sz, dec!(3.0));
    assert_eq!(avg_px, (dec!(59120) + dec!(59121) * dec!(2)) / dec!(3));
    assert!(h.e.open_orders(A).is_empty());
    assert_eq!(h.e.clearinghouse_state(A).asset_positions[0].szi, dec!(3.5));
    // Sells walk the bids the same way.
    let (st, fx) = h.place(A, ioc(BTC, Side::Ask, dec!(59117), dec!(1.5)));
    assert!(matches!(st, PlaceStatus::Filled { .. }));
    assert_eq!(
        fills_of(&fx)
            .iter()
            .map(|f| (f.px, f.sz))
            .collect::<Vec<_>>(),
        vec![(dec!(59118), dec!(1.0)), (dec!(59117), dec!(0.5))]
    );
}

#[test]
fn gtc_takes_what_crosses_and_rests_the_remainder() {
    let mut h = H::new();
    h.open(A, dec!(1000000));
    let (st, fx) = h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.8), Tif::Gtc));
    assert!(matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(0.5)));
    assert_eq!(fills_of(&fx).len(), 1);
    let open = h.e.open_orders(A);
    assert_eq!(open.len(), 1);
    assert_eq!(
        (open[0].sz, open[0].orig_sz, open[0].limit_px),
        (dec!(0.3), dec!(0.8), dec!(59119))
    );
}

// =============================================================================================
// 4. Queue estimator
// =============================================================================================

#[test]
fn decided_rule_volume_through_the_price_ignores_the_queue_ahead() {
    // fill = min(remaining, max(0, V_at - ahead) + V_through).
    // ahead 6; one block with 5 at the price and 2 through: max(0, 5 - 6) + 2 = 2.
    let mut q = QueueState::at_placement(Some(dec!(6)));
    assert!(q.on_trade(2, dec!(5), false, dec!(3), ZERO).is_none());
    let (sz, info) = q.on_trade(2, dec!(2), true, dec!(3), ZERO).expect("fill");
    assert_eq!(sz, dec!(2));
    assert_eq!(info.source, QueueSource::TradeThrough);
    // Only volume at the price moves the estimate.
    assert_eq!(q.ahead, Some(dec!(1)));

    // Through volume alone, far smaller than the queue: still fills in full.
    let mut q = QueueState::at_placement(Some(dec!(100)));
    let (sz, _) = q.on_trade(1, dec!(0.4), true, dec!(3), ZERO).expect("fill");
    assert_eq!(sz, dec!(0.4));
    assert_eq!(q.ahead, Some(dec!(100)));
    // Volume at the price must still clear the queue, and the through volume above did not
    // shorten it.
    assert!(q.on_trade(1, dec!(99), false, dec!(2.6), ZERO).is_none());
    let (sz, _) = q
        .on_trade(1, dec!(3), false, dec!(2.6), ZERO)
        .expect("fill");
    assert_eq!(sz, dec!(2));

    // Capped by what remains.
    let mut q = QueueState::at_placement(Some(dec!(100)));
    let (sz, _) = q.on_trade(1, dec!(50), true, dec!(3), ZERO).expect("fill");
    assert_eq!(sz, dec!(3));
}

#[test]
fn decided_rule_holds_for_any_row_order_within_a_block() {
    let mut rng = Rng(7);
    for case in 0..2000u64 {
        let ahead = Decimal::from(rng.below(12));
        let order_sz = Decimal::from(1 + rng.below(15));
        let mut q = QueueState::at_placement(Some(ahead));
        let (mut v_at, mut v_through, mut filled) = (ZERO, ZERO, ZERO);
        for _ in 0..rng.below(6) {
            let v = Decimal::from(1 + rng.below(6));
            let through = rng.below(2) == 0;
            if through {
                v_through += v;
            } else {
                v_at += v;
            }
            if let Some((sz, _)) = q.on_trade(case, v, through, order_sz - filled, ZERO) {
                filled += sz;
            }
        }
        let want = order_sz.min((v_at - ahead).max(ZERO) + v_through);
        assert_eq!(
            filled, want,
            "ahead {ahead} at {v_at} through {v_through} sz {order_sz}"
        );
        assert_eq!(q.ahead, Some((ahead - v_at).max(ZERO)));
    }
}

#[test]
fn engine_fills_a_resting_order_from_a_small_print_through_its_price() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // Behind 1.0 BTC at 59118.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.3), Tif::Gtc));
    assert_eq!(queue(&h, A, oid).ahead, Some(dec!(1.0)));
    // 0.1 prints at 59117: the 59118 level was consumed, so the paper order gets 0.1 at its own
    // price, as a maker.
    let f = fills_of(&h.ev(trade(BTC, 1100, dec!(59117), dec!(0.1), Side::Ask)));
    assert_eq!(f.len(), 1);
    assert_eq!(
        (f[0].sz, f[0].px, f[0].crossed),
        (dec!(0.1), dec!(59118), false)
    );
    assert_eq!(f[0].fee, dec!(0.886770)); // 5911.8 * 0.00015
    assert_eq!(
        f[0].queue.as_ref().map(|q| q.source),
        Some(QueueSource::TradeThrough)
    );
    assert_eq!(h.e.open_orders(A)[0].sz, dec!(0.2));
    // A trade on the other side, or at a price that does not reach the order, does nothing.
    assert!(fills_of(&h.ev(trade(BTC, 1200, dec!(59119), dec!(9), Side::Bid))).is_empty());
    assert!(fills_of(&h.ev(trade(BTC, 1200, dec!(59119), dec!(9), Side::Ask))).is_empty());
}

#[test]
fn order_at_a_new_best_price_is_first_in_line() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    eth_book(&mut h, 2000);
    // Inside the spread: nobody ahead.
    let oid = h.resting(A, limit(ETH, Side::Bid, dec!(1624.6), dec!(2), Tif::Gtc));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_lo, q.ahead_hi),
        (Some(ZERO), ZERO, Some(ZERO))
    );
    // Someone joins behind us at the same price: still first.
    h.ev(bbo(
        ETH,
        2100,
        (dec!(1624.6), dec!(7)),
        (dec!(1624.9), dec!(50)),
    ));
    assert_eq!(queue(&h, A, oid).ahead, Some(ZERO));
    // The first 0.5 that trades at our price is ours.
    let f = fills_of(&h.ev(trade(ETH, 2200, dec!(1624.6), dec!(0.5), Side::Ask)));
    assert_eq!((f[0].sz, f[0].px), (dec!(0.5), dec!(1624.6)));
}

#[test]
fn clamp_and_cancel_model_through_the_engine() {
    let mut h = global_cancel_share_engine();
    h.open(A, dec!(100000));
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59117), dec!(0.3), Tif::Gtc));
    assert_eq!(queue(&h, A, oid).ahead, Some(dec!(2.0)));
    let snap = |h: &mut H, t: u64, sz: Decimal| {
        h.ev(book(
            BTC,
            t,
            &[(dec!(59118), dec!(1.0)), (dec!(59117), sz)],
            &[(dec!(59119), dec!(0.5))],
        ));
    };
    // Grows to 4: joined behind, unchanged.
    snap(&mut h, 1100, dec!(4));
    assert_eq!(queue(&h, A, oid).ahead, Some(dec!(2.0)));
    // Shrinks 4 -> 3 with no trade: d = 1. ahead = 2 - 1 * 0.5 * (2 / 4) = 1.75;
    // optimistic 2 - 1 * (2 / 4) = 1.5; pessimistic stays 2.
    snap(&mut h, 1200, dec!(3));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_lo, q.ahead_hi, q.source),
        (
            Some(dec!(1.75)),
            dec!(1.5),
            Some(dec!(2)),
            QueueSource::CancelModel
        )
    );
    // Shrinks 3 -> 1: cancel model gives 1.75 - 2 * 0.5 * (1.75 / 3) = 1.1667, the clamp caps
    // everything at 1.
    snap(&mut h, 1300, dec!(1));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_hi, q.source),
        (Some(dec!(1)), Some(dec!(1)), QueueSource::Clamp)
    );
    assert_eq!(q.ahead_lo, dec!(1.5) - dec!(2) * (dec!(1.5) / dec!(3)));
    // 0.4 trades at the price, then the level shows 0.6: fully explained, ahead 0.6.
    h.ev(trade(BTC, 1400, dec!(59117), dec!(0.4), Side::Ask));
    snap(&mut h, 1400, dec!(0.6));
    let q = queue(&h, A, oid);
    assert_eq!((q.ahead, q.source), (Some(dec!(0.6)), QueueSource::Trade));
    // The level vanishes while visible: we are first, and the next print at the price is ours.
    h.ev(book(
        BTC,
        1500,
        &[(dec!(59118), dec!(1.0))],
        &[(dec!(59119), dec!(0.5))],
    ));
    let q = queue(&h, A, oid);
    assert_eq!((q.ahead, q.source), (Some(ZERO), QueueSource::LevelEmptied));
    let f = fills_of(&h.ev(trade(BTC, 1600, dec!(59117), dec!(0.1), Side::Ask)));
    assert_eq!(f[0].sz, dec!(0.1));
}

#[test]
fn paper_fills_are_whole_lots_even_when_the_estimate_is_not() {
    let mut h = global_cancel_share_engine();
    h.open(A, dec!(100000));
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59117), dec!(0.3), Tif::Gtc));
    let snap = |h: &mut H, t: u64, sz: Decimal| {
        h.ev(book(
            BTC,
            t,
            &[(dec!(59118), dec!(1.0)), (dec!(59117), sz)],
            &[(dec!(59119), dec!(0.5))],
        ));
    };
    // Level 2 -> 3 -> 2.5 with no trades: ahead = 2 - 0.5 * 0.5 * (2 / 3) = 1.8333...
    snap(&mut h, 1100, dec!(3));
    snap(&mut h, 1200, dec!(2.5));
    let ahead = queue(&h, A, oid).ahead.expect("ahead");
    assert_eq!(ahead.round_dp(6), dec!(1.833333));
    // 1.9 trades at the price: 0.0666.. overflows. BTC trades in lots of 0.00001.
    let f = fills_of(&h.ev(trade(BTC, 1300, dec!(59117), dec!(1.9), Side::Ask)));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].sz, dec!(0.06666));
    let s = h.e.clearinghouse_state(A);
    assert_eq!(s.asset_positions[0].szi, dec!(0.06666));
    assert_eq!(h.e.open_orders(A)[0].sz, dec!(0.23334));
    // The position can be closed exactly with a valid order.
    let (st, _) = h.place(A, sell(dec!(0.06666)));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());
}

/// BTC without its calibrated per-coin entry, so the global `cancel_share` (0.5) applies.
fn global_cancel_share_engine() -> H {
    H::with(EngineConfig {
        queue: BTreeMap::new(),
        ..EngineConfig::default()
    })
}

fn two_level_engine() -> H {
    let mut h = H::with(EngineConfig {
        visible_levels: 2,
        ..EngineConfig::default()
    });
    h.open(A, dec!(100000));
    h
}

#[test]
fn a_price_beyond_the_visible_levels_is_unknown_not_empty() {
    // The feed shows 2 levels a side: 59118 and 59117. A bid at 59110 is out of sight.
    let mut h = two_level_engine();
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59110), dec!(0.3), Tif::Gtc));
    let q = queue(&h, A, oid);
    assert_eq!((q.ahead, q.ahead_hi), (None, None));

    // Same when the touch has just been eaten: the mirror then holds one bid level, but the
    // real book still has levels below it that were never shown.
    let mut h = two_level_engine();
    h.ev(trade(BTC, 1100, dec!(59118), dec!(1.0), Side::Ask));
    assert_eq!(h.e.market(BTC).expect("market").bids.len(), 1);
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59110), dec!(0.3), Tif::Gtc));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_hi),
        (None, None),
        "an unseen price must not be treated as an empty level"
    );
    // A trade at that price proves nothing yet.
    assert!(fills_of(&h.ev(trade(BTC, 1150, dec!(59110), dec!(5), Side::Ask))).is_empty());

    // Same after a top-of-book update moved the best bid down a level.
    let mut h = two_level_engine();
    h.ev(bbo(
        BTC,
        1100,
        (dec!(59117), dec!(2.0)),
        (dec!(59119), dec!(0.5)),
    ));
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59110), dec!(0.3), Tif::Gtc));
    assert_eq!(queue(&h, A, oid).ahead, None);
    // When the price scrolls into view everything displayed is assumed ahead (rule 1).
    h.ev(book(
        BTC,
        1200,
        &[(dec!(59111), dec!(1.0)), (dec!(59110), dec!(4.0))],
        &[(dec!(59119), dec!(0.5))],
    ));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_lo, q.ahead_hi),
        (Some(dec!(4.0)), ZERO, Some(dec!(4.0)))
    );

    // A side shown with fewer levels than the cap is fully visible: a deeper price is empty.
    let mut h = two_level_engine();
    h.ev(book(
        BTC,
        1100,
        &[(dec!(59118), dec!(1.0))],
        &[(dec!(59119), dec!(0.5))],
    ));
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59110), dec!(0.3), Tif::Gtc));
    assert_eq!(queue(&h, A, oid).ahead, Some(ZERO));
}

#[test]
fn level_leaves_and_reenters_the_visible_range() {
    let mut h = two_level_engine();
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59117), dec!(0.3), Tif::Gtc));
    assert_eq!(queue(&h, A, oid).ahead, Some(dec!(2.0)));
    // Two better bids appear: 59117 is now the third level, out of sight.
    h.ev(book(
        BTC,
        1100,
        &[(dec!(59119), dec!(1.0)), (dec!(59118), dec!(1.0))],
        &[(dec!(59120), dec!(0.5))],
    ));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_hi, q.level_sz),
        (Some(dec!(2.0)), None, None)
    );
    // Back in view at 5: frozen estimate kept, pessimistic bound is the whole level.
    h.ev(book(
        BTC,
        1200,
        &[(dec!(59118), dec!(1.0)), (dec!(59117), dec!(5.0))],
        &[(dec!(59120), dec!(0.5))],
    ));
    let q = queue(&h, A, oid);
    assert_eq!((q.ahead, q.ahead_hi), (Some(dec!(2.0)), Some(dec!(5.0))));
    // Out and back at 1.2: clamped.
    h.ev(book(
        BTC,
        1300,
        &[(dec!(59119), dec!(1.0)), (dec!(59118), dec!(1.0))],
        &[(dec!(59120), dec!(0.5))],
    ));
    h.ev(book(
        BTC,
        1400,
        &[(dec!(59118), dec!(1.0)), (dec!(59117), dec!(1.2))],
        &[(dec!(59120), dec!(0.5))],
    ));
    let q = queue(&h, A, oid);
    assert_eq!(
        (q.ahead, q.ahead_hi, q.source),
        (Some(dec!(1.2)), Some(dec!(1.2)), QueueSource::Clamp)
    );
    assert!(q.ahead_lo <= dec!(1.2));
}

#[test]
fn trades_before_placement_in_the_same_block_do_not_count() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // The order lands at block time 1200. The feed then delivers block 1200 (a 0.6 trade at the
    // price and the post-block touch of 0.4), then block 1300.
    let s = h.sub(
        A,
        1200,
        Command::Order {
            orders: vec![limit(BTC, Side::Bid, dec!(59118), dec!(0.3), Tif::Gtc)],
            grouping: Grouping::Na,
            builder: None,
        },
    );
    h.e.submit(s);
    assert!(fills_of(&h.ev(trade(BTC, 1200, dec!(59118), dec!(0.6), Side::Ask))).is_empty());
    h.ev(bbo(
        BTC,
        1200,
        (dec!(59118), dec!(0.4)),
        (dec!(59119), dec!(0.5)),
    ));
    assert!(
        h.e.open_orders(A).is_empty(),
        "not applied before 1200 ends"
    );
    // First event after 1200 releases it: it joins behind the 0.4 left after the block.
    let fx = h.ev(trade(BTC, 1300, dec!(59118), dec!(0.5), Side::Ask));
    let oid = updates_of(&fx)[0].oid;
    let f = fills_of(&fx);
    // 0.5 trades after placement: 0.4 clears the queue, 0.1 is ours.
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].sz, dec!(0.1));
    let info = f[0].queue.clone().expect("info");
    assert_eq!(info.ahead, Some(dec!(0.4)));
    assert_eq!(queue(&h, A, oid).ahead, Some(ZERO));
}

#[test]
fn several_paper_orders_at_one_price_keep_time_priority() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.open(B, dec!(100000));
    let first = h.resting(B, limit(BTC, Side::Bid, dec!(59118), dec!(0.2), Tif::Gtc));
    let second = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.2), Tif::Gtc));
    // Both sit behind the same 1.0 of real size.
    assert_eq!(queue(&h, B, first).ahead, Some(dec!(1.0)));
    assert_eq!(queue(&h, A, second).ahead, Some(dec!(1.0)));
    // 1.1 trades: 0.1 overflows, and the earlier paper order takes it.
    let f = fills_of(&h.ev(trade(BTC, 1100, dec!(59118), dec!(1.1), Side::Ask)));
    assert_eq!(
        f.iter().map(|f| (f.oid, f.sz)).collect::<Vec<_>>(),
        vec![(first, dec!(0.1))]
    );
    // 0.25 more: the first order's last 0.1, then 0.15 for the second.
    let f = fills_of(&h.ev(trade(BTC, 1200, dec!(59118), dec!(0.25), Side::Ask)));
    assert_eq!(
        f.iter().map(|f| (f.oid, f.sz)).collect::<Vec<_>>(),
        vec![(first, dec!(0.1)), (second, dec!(0.15))]
    );
}

#[test]
fn a_through_print_is_shared_in_price_then_time_order() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.open(B, dec!(100000));
    let low = h.resting(B, limit(BTC, Side::Bid, dec!(59117), dec!(0.2), Tif::Gtc));
    let high = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.2), Tif::Gtc));
    // 0.3 prints at 59116, through both: the better price first, then the rest.
    let f = fills_of(&h.ev(trade(BTC, 1100, dec!(59116), dec!(0.3), Side::Ask)));
    assert_eq!(
        f.iter().map(|f| (f.oid, f.px, f.sz)).collect::<Vec<_>>(),
        vec![
            (high, dec!(59118), dec!(0.2)),
            (low, dec!(59117), dec!(0.1))
        ]
    );
}

#[test]
fn bounds_stay_ordered_under_random_samples_and_trades() {
    let mut rng = Rng(99);
    for _ in 0..300 {
        let mut q = match rng.below(4) {
            0 => QueueState::at_placement(None),
            _ => QueueState::at_placement(Some(Decimal::from(rng.below(20)))),
        };
        for t in 0..60u64 {
            match rng.below(10) {
                0..=3 => {
                    let v = Decimal::new(rng.below(80) as i64 + 1, 1);
                    q.on_trade(t, v, rng.below(3) == 0, dec!(1000), ZERO);
                }
                4 => q.on_sample(None, dec!(0.5)),
                _ => {
                    let s = Decimal::new(rng.below(300) as i64, 1);
                    q.on_sample(Some(s), dec!(0.5));
                    // Rule 4: never more ahead than the level shows.
                    assert!(q.ahead.expect("visible") <= s, "{q:?}");
                    assert!(q.ahead_hi.expect("visible") <= s.max(q.ahead.unwrap_or(ZERO)));
                }
            }
            let a = q.ahead.unwrap_or(ZERO);
            assert!(q.ahead_lo >= ZERO && q.ahead_lo <= a, "{q:?}");
            if let Some(hi) = q.ahead_hi {
                assert!(a <= hi, "{q:?}");
            }
        }
    }
}

// =============================================================================================
// 5. Funding
// =============================================================================================

fn settle(h: &mut H, coin: &str, t: u64, rate: Decimal, oracle: Decimal) -> Vec<Effect> {
    h.ev(MarketEvent::FundingSettlement {
        coin: coin.into(),
        time_ms: t,
        rate,
        oracle_px: oracle,
    })
}

fn payments(fx: &[Effect]) -> Vec<(String, FundingPayment)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Funding { account, payment } => Some((account.clone(), payment.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn funding_signs_oracle_price_and_cumulative_fields() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.open(B, dec!(100000));
    h.place(A, buy(dec!(0.1))); // long 0.1
    h.place(B, sell(dec!(0.1))); // short 0.1
    let cash = |h: &H, a: &str| h.e.account(a).expect("account").cash;
    let (a0, b0) = (cash(&h, A), cash(&h, B));
    // 8.5: 0.1 * 59168.7 * 0.0000125 = 0.073960875 -> 0.073961. Oracle, not mark (59119).
    let p = payments(&settle(
        &mut h,
        BTC,
        3_600_000,
        dec!(0.0000125),
        dec!(59168.7),
    ));
    assert_eq!(p.len(), 2);
    let of = |p: &[(String, FundingPayment)], a: &str| {
        p.iter().find(|x| x.0 == a).expect("row").1.clone()
    };
    assert_eq!(
        (of(&p, A).usdc, of(&p, A).szi, of(&p, A).funding_rate),
        (dec!(-0.073961), dec!(0.1), dec!(0.0000125))
    );
    assert_eq!(
        (of(&p, B).usdc, of(&p, B).szi),
        (dec!(0.073961), dec!(-0.1))
    );
    assert_eq!(cash(&h, A), a0 - dec!(0.073961));
    assert_eq!(cash(&h, B), b0 + dec!(0.073961));
    // Negative rate: shorts pay, longs receive. 0.1 * 59000 * 0.0011991581 = 7.07503279 -> 7.075033
    let p = payments(&settle(
        &mut h,
        BTC,
        7_200_000,
        dec!(-0.0011991581),
        dec!(59000),
    ));
    assert_eq!(of(&p, A).usdc, dec!(7.075033));
    assert_eq!(of(&p, B).usdc, dec!(-7.075033));
    // cumFunding: positive = paid.
    let cf = |h: &H, a: &str| {
        h.e.clearinghouse_state(a).asset_positions[0]
            .cum_funding
            .clone()
    };
    let paid_a = dec!(0.073961) - dec!(7.075033);
    assert_eq!(
        (
            cf(&h, A).all_time,
            cf(&h, A).since_open,
            cf(&h, A).since_change
        ),
        (paid_a, paid_a, paid_a)
    );
    assert_eq!(cf(&h, B).since_open, -paid_a);
    // Funding moves cash only: entry price and unrealised PnL are untouched.
    let pos = h.e.clearinghouse_state(A).asset_positions[0].clone();
    assert_eq!(pos.entry_px, dec!(59119));
    assert_eq!(pos.unrealized_pnl, ZERO);
    // A size change resets sinceChange only; closing and reopening resets sinceOpen too.
    h.place(A, buy(dec!(0.1)));
    assert_eq!(
        (
            cf(&h, A).all_time,
            cf(&h, A).since_open,
            cf(&h, A).since_change
        ),
        (paid_a, paid_a, ZERO)
    );
    h.place(A, sell(dec!(0.2)));
    h.place(A, buy(dec!(0.1)));
    assert_eq!(
        (
            cf(&h, A).all_time,
            cf(&h, A).since_open,
            cf(&h, A).since_change
        ),
        (paid_a, ZERO, ZERO)
    );
    // No position, no row.
    h.place(B, buy(dec!(0.1)));
    let p = payments(&settle(
        &mut h,
        BTC,
        10_800_000,
        dec!(0.0000125),
        dec!(59000),
    ));
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].0, A);
}

#[test]
fn the_same_settlement_is_never_applied_twice() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.place(A, buy(dec!(0.1)));
    let before = h.e.account(A).expect("account").cash;
    let first = settle(&mut h, BTC, 3_600_000, dec!(0.0000125), dec!(59168.7));
    assert_eq!(payments(&first).len(), 1);
    // The feed polls `fundingHistory` and may see the same hour again after a reconnect.
    let again = settle(&mut h, BTC, 3_600_000, dec!(0.0000125), dec!(59168.7));
    assert!(payments(&again).is_empty(), "duplicate settlement paid");
    assert_eq!(
        h.e.account(A).expect("account").cash,
        before - dec!(0.073961)
    );
    assert_eq!(h.e.funding_history(A, 0, None, 10).len(), 1);
    // Another coin at the same instant is a different settlement, and the next hour applies.
    eth_book(&mut h, 3_600_000);
    h.place(A, ioc(ETH, Side::Bid, dec!(1700), dec!(1)));
    assert_eq!(
        payments(&settle(&mut h, ETH, 3_600_000, dec!(0.0000125), dec!(1625))).len(),
        1
    );
    assert_eq!(
        payments(&settle(
            &mut h,
            BTC,
            7_200_000,
            dec!(0.0000125),
            dec!(59168.7)
        ))
        .len(),
        1
    );
}

// =============================================================================================
// 6. Validation and lifecycle
// =============================================================================================

#[test]
fn tick_and_lot_edges() {
    let ok = rules::is_valid_price;
    // Exactly five significant figures.
    assert!(ok(dec!(12345), 0));
    assert!(ok(dec!(1234.5), 0));
    assert!(ok(dec!(0.12345), 0));
    assert!(ok(dec!(0.012345), 0));
    assert!(ok(dec!(0.001234), 0));
    assert!(ok(dec!(1.0001), 0));
    assert!(ok(dec!(1234.50), 0)); // trailing zero is not a figure
    // Six figures with a fractional part.
    assert!(!ok(dec!(0.123456), 0));
    assert!(!ok(dec!(1.00001), 0));
    assert!(!ok(dec!(12345.6), 0));
    assert!(!ok(dec!(100000.5), 0));
    // Integers are always valid, however long.
    assert!(ok(dec!(100001), 5));
    assert!(ok(dec!(123456789), 0));
    assert!(ok(dec!(123456.0), 5));
    // Decimals capped at 6 - szDecimals even with few figures.
    assert!(ok(dec!(0.000001), 0));
    assert!(!ok(dec!(0.0000001), 0));
    assert!(ok(dec!(0.00001), 1));
    assert!(!ok(dec!(0.000001), 1));
    assert!(ok(dec!(1624.4), 4)); // ETH: 2 decimals allowed, 5 figures bind
    assert!(ok(dec!(99.99), 4));
    assert!(!ok(dec!(99.999), 4));
    assert!(ok(dec!(9.5), 5)); // BTC-like: 1 decimal
    assert!(!ok(dec!(9.55), 5));
    assert!(ok(dec!(7), 6));
    assert!(!ok(dec!(7.5), 6));
    // Lots.
    assert!(rules::is_valid_size(dec!(0.00001), 5));
    assert!(!rules::is_valid_size(dec!(0.000011), 5));
    assert!(rules::is_valid_size(dec!(3), 0));
    assert!(rules::is_valid_size(dec!(3.0), 0));
    assert!(!rules::is_valid_size(dec!(3.1), 0));
}

#[test]
fn minimum_notional_boundary() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.ev(book(
        "ENA",
        2000,
        &[(dec!(0.4999), dec!(100000))],
        &[(dec!(0.5001), dec!(100000))],
    ));
    h.ev(ctx("ENA", 2000, dec!(0.5), dec!(0.5)));
    // 20 * 0.5 = exactly $10: accepted. 19 * 0.5 = $9.5: rejected.
    h.resting(A, limit("ENA", Side::Bid, dec!(0.5), dec!(20), Tif::Gtc));
    assert_eq!(
        h.err(A, limit("ENA", Side::Bid, dec!(0.5), dec!(19), Tif::Gtc)),
        "Order must have minimum value of $10. asset=2"
    );
    assert_eq!(
        h.err(A, limit("ENA", Side::Bid, dec!(0.5), dec!(20.5), Tif::Gtc)),
        "Order has invalid size."
    );
}

#[test]
fn reduce_only_that_would_flip() {
    let ro = |o: OrderRequest| OrderRequest {
        reduce_only: true,
        ..o
    };
    // The optional policy rejects an oversized reduce-only order.
    let mut h = H::with(EngineConfig {
        oversized_reduce_only: OversizedReduceOnly::Reject,
        ..EngineConfig::default()
    });
    h.open(A, dec!(100000));
    h.place(A, buy(dec!(0.1)));
    assert_eq!(
        h.err(A, ro(sell(dec!(0.2)))),
        "Reduce only order would increase position. asset=0"
    );
    assert_eq!(
        h.err(A, ro(buy(dec!(0.05)))),
        "Reduce only order would increase position. asset=0"
    );
    // The default clips to the position and never flips (testnet probe P1).
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.place(A, buy(dec!(0.1)));
    let (st, _) = h.place(A, ro(sell(dec!(0.2))));
    assert!(matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(0.1)));
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());

    // Resting reduce-only orders never take the position through zero either.
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.place(A, buy(dec!(0.1)));
    let a = h.resting(
        A,
        ro(limit(BTC, Side::Ask, dec!(59119), dec!(0.1), Tif::Gtc)),
    );
    let b = h.resting(
        A,
        ro(limit(BTC, Side::Ask, dec!(59119), dec!(0.1), Tif::Gtc)),
    );
    // Both are behind 0.5 at 59119; 5 trades there. Only 0.1 can fill in total.
    let f = fills_of(&h.ev(trade(BTC, 1100, dec!(59119), dec!(5), Side::Bid)));
    assert_eq!(f.iter().map(|f| f.sz).sum::<Decimal>(), dec!(0.1));
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());
    assert_eq!(h.status(A, a), OrderStatus::Filled);
    assert_eq!(h.status(A, b), OrderStatus::ReduceOnlyCanceled);
}

#[test]
fn cancel_and_modify_of_dead_or_unknown_orders() {
    const GONE: &str = "Order was never placed, already canceled, or filled. asset=0";
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.open(B, dec!(100000));
    let cancel = |h: &mut H, who: &str, coin: &str, oid: Oid| match h
        .cmd(
            who,
            Command::Cancel {
                cancels: vec![(coin.into(), oid)],
            },
        )
        .0
    {
        CommandOutcome::Cancel(mut v) => v.remove(0),
        o => panic!("{o:?}"),
    };
    // Filled.
    let (st, _) = h.place(A, buy(dec!(0.1)));
    let PlaceStatus::Filled { oid: filled, .. } = st else {
        panic!()
    };
    assert_eq!(
        cancel(&mut h, A, BTC, filled),
        CancelStatus::Error(GONE.into())
    );
    // Unknown.
    assert_eq!(
        cancel(&mut h, A, BTC, 999_999),
        CancelStatus::Error(GONE.into())
    );
    // Someone else's, or the wrong coin.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59000), dec!(0.1), Tif::Gtc));
    assert_eq!(
        cancel(&mut h, B, BTC, oid),
        CancelStatus::Error(GONE.into())
    );
    assert_eq!(
        cancel(&mut h, A, ETH, oid),
        CancelStatus::Error(GONE.replace("asset=0", "asset=1"))
    );
    assert!(h.status(A, oid).is_open());
    // Once, then never again.
    assert_eq!(cancel(&mut h, A, BTC, oid), CancelStatus::Success);
    assert_eq!(
        cancel(&mut h, A, BTC, oid),
        CancelStatus::Error(GONE.into())
    );
    // Modify of a canceled, filled or unknown order places nothing.
    for target in [oid, filled, 999_999] {
        let before = h.e.historical_orders(A, 1000).len();
        let (o, _) = h.cmd(
            A,
            Command::Modify(ModifyRequest {
                target: OrderRef::Oid(target),
                order: limit(BTC, Side::Bid, dec!(59001), dec!(0.1), Tif::Gtc),
                always_place: false,
            }),
        );
        let CommandOutcome::Modify(v) = o else {
            panic!()
        };
        assert!(matches!(v[0], PlaceStatus::Error { .. }), "{v:?}");
        assert_eq!(h.e.historical_orders(A, 1000).len(), before);
        assert!(h.e.open_orders(A).is_empty());
    }
    // A live modify replaces the order: new oid, back of the queue, old one canceled.
    let oid = h.resting(A, limit(BTC, Side::Bid, dec!(59118), dec!(0.1), Tif::Gtc));
    let (o, _) = h.cmd(
        A,
        Command::Modify(ModifyRequest {
            target: OrderRef::Oid(oid),
            order: limit(BTC, Side::Bid, dec!(59117), dec!(0.2), Tif::Gtc),
            always_place: false,
        }),
    );
    let CommandOutcome::Modify(v) = o else {
        panic!()
    };
    let PlaceStatus::Resting { oid: new, .. } = v[0] else {
        panic!("{v:?}")
    };
    assert_ne!(new, oid);
    assert_eq!(h.status(A, oid), OrderStatus::Canceled);
    assert_eq!(queue(&h, A, new).ahead, Some(dec!(2.0)));
}

#[test]
fn a_rejected_order_does_not_steal_the_cloid_of_a_live_order() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let cloid: Cloid = "0x0000000000000000000000000000000a".into();
    let with = |o: OrderRequest| OrderRequest {
        cloid: Some("0x0000000000000000000000000000000a".into()),
        ..o
    };
    let live = h.resting(
        A,
        with(limit(BTC, Side::Bid, dec!(59000), dec!(0.1), Tif::Gtc)),
    );
    // Reusing the cloid while it is live is refused...
    assert_eq!(
        h.err(
            A,
            with(limit(BTC, Side::Bid, dec!(59001), dec!(0.1), Tif::Gtc))
        ),
        policy::ERR_DUPLICATE_CLOID
    );
    // ...and so is a second order with the same cloid that fails validation first (bad tick).
    h.err(
        A,
        with(limit(BTC, Side::Bid, dec!(59000.5), dec!(0.1), Tif::Gtc)),
    );
    // Either way the cloid still names the live order.
    let seen =
        h.e.order_status(A, &OrderRef::Cloid(cloid.clone()))
            .expect("order");
    assert_eq!((seen.oid, seen.status), (live, OrderStatus::Open));
    let (o, _) = h.cmd(
        A,
        Command::CancelByCloid {
            cancels: vec![(BTC.into(), cloid.clone())],
        },
    );
    assert_eq!(o, CommandOutcome::Cancel(vec![CancelStatus::Success]));
    assert_eq!(h.status(A, live), OrderStatus::Canceled);
    // Once the order is dead the cloid may be used again.
    h.resting(
        A,
        with(limit(BTC, Side::Bid, dec!(59000), dec!(0.1), Tif::Gtc)),
    );
}

#[test]
fn self_trade_cancels_the_resting_order_and_alo_never_crosses() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.open(B, dec!(100000));
    // Post-only at the far touch would match: rejected with the bbo, never repriced.
    assert_eq!(
        h.err(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.1), Tif::Alo)),
        "Post only order would have immediately matched, bbo was 59118@59119."
    );
    assert_eq!(
        h.err(A, limit(BTC, Side::Ask, dec!(59118), dec!(0.1), Tif::Alo)),
        "Post only order would have immediately matched, bbo was 59118@59119."
    );
    // At the near touch it rests without taking.
    let own = h.resting(A, limit(BTC, Side::Ask, dec!(59119), dec!(0.1), Tif::Alo));
    let far = h.resting(A, limit(BTC, Side::Ask, dec!(59500), dec!(0.1), Tif::Alo));
    let other = h.resting(B, limit(BTC, Side::Ask, dec!(59119), dec!(0.1), Tif::Alo));
    assert!(h.e.fills(A, 10).is_empty());
    // A's marketable buy meets its own ask: that ask is canceled, no fee, no fill for it, and
    // the buy fills against the book. B's order at the same price is untouched.
    let (st, fx) = h.place(A, ioc(BTC, Side::Bid, dec!(59119), dec!(0.2)));
    assert!(matches!(st, PlaceStatus::Filled { total_sz, .. } if total_sz == dec!(0.2)));
    assert_eq!(h.status(A, own), OrderStatus::SelfTradeCanceled);
    assert!(h.status(A, far).is_open());
    assert!(h.status(B, other).is_open());
    let f = fills_of(&fx);
    assert_eq!(f.len(), 1);
    assert!(f[0].crossed && f[0].side == Side::Bid);
    assert_eq!(h.e.clearinghouse_state(A).asset_positions[0].szi, dec!(0.2));
}

// =============================================================================================
// 7. Determinism and serialization
// =============================================================================================

#[test]
fn snapshot_and_restore_continues_identically() {
    for seed in [3u64, 0xDEADBEEF] {
        // Uninterrupted run.
        let (mut e1, mut d1) = Driver::new(seed);
        for _ in 0..1500 {
            d1.step(&mut e1);
        }
        // Same inputs with a serialize -> deserialize in the middle of the run, at a moment
        // with open orders, queue state and paper-consumed book levels.
        let (mut e2, mut d2) = Driver::new(seed);
        for _ in 0..700 {
            d2.step(&mut e2);
        }
        assert!(!e2.open_orders(A).is_empty() || !e2.open_orders(B).is_empty());
        let json = serde_json::to_string(&e2).expect("serialize");
        let mut e2: Engine = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(serde_json::to_string(&e2).expect("serialize"), json);
        for _ in 0..800 {
            d2.step(&mut e2);
        }
        assert_eq!(d1.all_fx.len(), d2.all_fx.len());
        assert!(d1.all_fx == d2.all_fx, "effects diverged after restore");
        assert!(e1 == e2, "state diverged after restore");
        // Byte-identical, not just equal: decimal scales survive too.
        assert_eq!(
            serde_json::to_string(&e1).expect("serialize"),
            serde_json::to_string(&e2).expect("serialize")
        );
        // And a second uninterrupted run is bit-identical to the first.
        let (mut e3, mut d3) = Driver::new(seed);
        for _ in 0..1500 {
            d3.step(&mut e3);
        }
        assert!(e1 == e3 && d1.all_fx == d3.all_fx);
    }
}

#[test]
fn accounts_do_not_affect_each_other_whatever_their_address_order() {
    // The same two traders with their addresses swapped: each trader's numbers must not depend
    // on where the address sorts.
    let run = |first: &str, second: &str| {
        let mut h = H::new();
        h.open(first, dec!(100000));
        h.open(second, dec!(100000));
        let a = h.resting(
            first,
            limit(BTC, Side::Bid, dec!(59118), dec!(0.2), Tif::Gtc),
        );
        let b = h.resting(
            second,
            limit(BTC, Side::Bid, dec!(59118), dec!(0.2), Tif::Gtc),
        );
        h.ev(trade(BTC, 1100, dec!(59118), dec!(1.25), Side::Ask));
        h.ev(MarketEvent::FundingSettlement {
            coin: BTC.into(),
            time_ms: 3_600_000,
            rate: dec!(0.0001),
            oracle_px: dec!(59000),
        });
        let _ = (a, b);
        (
            h.e.clearinghouse_state(first),
            h.e.clearinghouse_state(second),
        )
    };
    let (x1, y1) = run(A, B);
    let (x2, y2) = run(B, A);
    assert_eq!(x1, x2);
    assert_eq!(y1, y2);
    assert_eq!(x1.asset_positions[0].szi, dec!(0.2));
    assert_eq!(y1.asset_positions[0].szi, dec!(0.05));
}
