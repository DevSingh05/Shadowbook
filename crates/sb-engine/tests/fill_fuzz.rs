//! Randomised check of the fill-model invariants of issue #5 against synthetic market data that
//! the recordings do not contain: books that jump, trades printing anywhere (also through and
//! away from the book), several trades per block, several paper orders at one price from two
//! accounts, cancels. Deterministic (fixed seeds, no external crate).
//!
//! After every event: a resting (maker) fill comes only from a trade event, at the order's own
//! price, from a trade at or through that price, and the maker fills of one trade row add up to
//! no more than the row; the queue estimate is never negative and stays inside its bounds; no
//! order fills beyond its size.

mod common;

use std::collections::BTreeMap;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn lots(&mut self, max_lots: u64) -> Decimal {
        Decimal::new((self.below(max_lots) + 1) as i64, 3)
    }
}

fn random_book(rng: &mut Rng, coin: &str, t: u64, mid: i64) -> MarketEvent {
    let mut bids = Vec::new();
    let mut asks = Vec::new();
    for k in 0..25i64 {
        if rng.below(4) != 0 {
            bids.push((Decimal::from(mid - 1 - k), rng.lots(3000)));
        }
        if rng.below(4) != 0 {
            asks.push((Decimal::from(mid + 1 + k), rng.lots(3000)));
        }
    }
    bids.truncate(20);
    asks.truncate(20);
    book(coin, t, &bids, &asks)
}

fn check_queues(e: &Engine, accounts: &[&str]) {
    for a in accounts {
        for o in e.open_orders(a) {
            assert!(o.sz >= Decimal::ZERO && o.sz <= o.orig_sz, "{o:?}");
            let Some(q) = o.queue else { continue };
            assert!(q.ahead_lo >= Decimal::ZERO, "{q:?}");
            if let Some(x) = q.ahead {
                assert!(x >= Decimal::ZERO && q.ahead_lo <= x, "{q:?}");
                if let Some(h) = q.ahead_hi {
                    assert!(x <= h, "{q:?}");
                }
            }
        }
    }
}

fn run(seed: u64, steps: usize) -> usize {
    let mut rng = Rng(seed);
    let mut h = H::new();
    let accounts = [A, B];
    for a in accounts {
        h.open(a, dec!(100000000));
    }
    let mut mid: i64 = 59119;
    let mut t: u64 = 2000;
    let mut limits: BTreeMap<Oid, (Side, Decimal)> = BTreeMap::new();
    let mut maker_fills = 0;
    for _ in 0..steps {
        // Several events can share a block time.
        if rng.below(3) != 0 {
            t += 1 + rng.below(3);
        }
        match rng.below(10) {
            0 | 1 => {
                mid += rng.below(7) as i64 - 3;
                let fx = h.ev(random_book(&mut rng, BTC, t, mid));
                assert!(
                    fills_of(&fx).iter().all(|f| f.crossed),
                    "maker fill on a book"
                );
                h.ev(ctx(BTC, t, Decimal::from(mid), Decimal::from(mid)));
            }
            2 => {
                let b = Decimal::from(mid - 1 - rng.below(3) as i64);
                let a = Decimal::from(mid + 1 + rng.below(3) as i64);
                let fx = h.ev(bbo(BTC, t, (b, rng.lots(3000)), (a, rng.lots(3000))));
                assert!(
                    fills_of(&fx).iter().all(|f| f.crossed),
                    "maker fill on a bbo"
                );
            }
            3..=5 => {
                let px = Decimal::from(mid + rng.below(13) as i64 - 6);
                let sz = rng.lots(2000);
                let aggressor = if rng.below(2) == 0 {
                    Side::Bid
                } else {
                    Side::Ask
                };
                let fx = h.ev(trade(BTC, t, px, sz, aggressor));
                let mut total = Decimal::ZERO;
                for f in fills_of(&fx).iter().filter(|f| !f.crossed) {
                    let (side, limit_px) = limits[&f.oid];
                    assert_eq!(
                        side,
                        aggressor.opposite(),
                        "maker fill on the aggressor's side"
                    );
                    assert_eq!(f.px, limit_px, "maker fills at its own price");
                    let reached = match side {
                        Side::Bid => px <= limit_px,
                        Side::Ask => px >= limit_px,
                    };
                    assert!(reached, "fill through an untouched price: {f:?} by {px}");
                    assert_eq!(f.time, t);
                    total += f.sz;
                    maker_fills += 1;
                }
                assert!(total <= sz, "maker fills {total} exceed the traded {sz}");
            }
            6..=8 => {
                let a = accounts[rng.below(2) as usize];
                let side = if rng.below(2) == 0 {
                    Side::Bid
                } else {
                    Side::Ask
                };
                let off = rng.below(8) as i64;
                let px = Decimal::from(match side {
                    Side::Bid => mid - off,
                    Side::Ask => mid + off,
                });
                let tif = if rng.below(4) == 0 {
                    Tif::Alo
                } else {
                    Tif::Gtc
                };
                let (st, _) = h.place(a, limit(BTC, side, px, rng.lots(500), tif));
                if let PlaceStatus::Resting { oid, .. } | PlaceStatus::Filled { oid, .. } = st {
                    limits.insert(oid, (side, px));
                }
            }
            _ => {
                let a = accounts[rng.below(2) as usize];
                let open = h.e.open_orders(a);
                if !open.is_empty() {
                    let o = &open[rng.below(open.len() as u64) as usize];
                    h.cmd(
                        a,
                        Command::Cancel {
                            cancels: vec![(BTC.into(), o.oid)],
                        },
                    );
                }
            }
        }
        check_queues(&h.e, &accounts);
    }
    maker_fills
}

#[test]
fn fill_model_invariants_hold_on_random_market_data() {
    let mut fills = 0;
    for seed in 1..=12 {
        fills += run(seed, 1500);
    }
    assert!(fills > 100, "too few maker fills to mean anything: {fills}");
}
