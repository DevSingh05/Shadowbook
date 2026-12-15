//! Order-level ("L4") market data: every resting order, in time priority at each price.
//!
//! The public feed only shows the total size at each price. A Hyperliquid non-validating node
//! (through `hyperliquid-dex/order_book_server`'s `l4Book` subscription) or a capture made from its
//! raw book diffs shows each order, so the queue ahead of a paper order can be counted instead of
//! estimated.

use std::collections::{BTreeMap, VecDeque};

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{Level, Px, Side, Sz};

/// One resting order of an order-level book.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookOrder {
    pub oid: u64,
    pub px: Px,
    pub sz: Sz,
}

/// What happened to one order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderChange {
    /// A new resting order. It joins the back of its price, or, with `insert_before`, goes
    /// directly ahead of that order (Hyperliquid's priority ALO).
    New { sz: Sz, insert_before: Option<u64> },
    /// The order's size was cut to `new_sz`; 0 removes it. `filled` when a trade did it, as
    /// opposed to a cancel.
    Reduce { new_sz: Sz, filled: bool },
}

/// One change to an order-level book.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderDiff {
    pub oid: u64,
    pub side: Side,
    pub px: Px,
    pub change: OrderChange,
}

/// What applying one diff did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The book changed. For a reduction: the size it removed.
    Changed { removed: Sz },
    /// A reduction of an order the book never saw (it was placed before the snapshot).
    UnknownOrder,
}

/// Every resting order of one coin, best price first, time priority within a price.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4Book {
    bids: BTreeMap<Px, VecDeque<(u64, Sz)>>,
    asks: BTreeMap<Px, VecDeque<(u64, Sz)>>,
    /// Where each order rests.
    index: BTreeMap<u64, (Side, Px)>,
}

impl L4Book {
    /// A book from two sides of orders, each in priority order (best price first, then time).
    pub fn from_orders(bids: &[BookOrder], asks: &[BookOrder]) -> Self {
        let mut book = Self::default();
        for (side, orders) in [(Side::Bid, bids), (Side::Ask, asks)] {
            for o in orders {
                book.push(side, o.px, o.oid, o.sz);
            }
        }
        book
    }

    fn side_mut(&mut self, side: Side) -> &mut BTreeMap<Px, VecDeque<(u64, Sz)>> {
        match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        }
    }

    fn side(&self, side: Side) -> &BTreeMap<Px, VecDeque<(u64, Sz)>> {
        match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        }
    }

    fn push(&mut self, side: Side, px: Px, oid: u64, sz: Sz) {
        self.remove(oid);
        self.side_mut(side)
            .entry(px)
            .or_default()
            .push_back((oid, sz));
        self.index.insert(oid, (side, px));
    }

    fn remove(&mut self, oid: u64) -> Option<Sz> {
        let (side, px) = self.index.remove(&oid)?;
        let levels = self.side_mut(side);
        let level = levels.get_mut(&px)?;
        let at = level.iter().position(|o| o.0 == oid)?;
        let (_, sz) = level.remove(at)?;
        if level.is_empty() {
            levels.remove(&px);
        }
        Some(sz)
    }

    /// Applies one diff.
    pub fn apply(&mut self, diff: &OrderDiff) -> Applied {
        match &diff.change {
            OrderChange::New { sz, insert_before } => {
                self.remove(diff.oid);
                let level = self.side_mut(diff.side).entry(diff.px).or_default();
                let at = insert_before.and_then(|a| level.iter().position(|o| o.0 == a));
                match at {
                    Some(i) => level.insert(i, (diff.oid, *sz)),
                    None => level.push_back((diff.oid, *sz)),
                }
                self.index.insert(diff.oid, (diff.side, diff.px));
                Applied::Changed {
                    removed: Decimal::ZERO,
                }
            }
            OrderChange::Reduce { new_sz, .. } => {
                let Some(&(side, px)) = self.index.get(&diff.oid) else {
                    return Applied::UnknownOrder;
                };
                if new_sz.is_zero() {
                    let removed = self.remove(diff.oid).unwrap_or(Decimal::ZERO);
                    return Applied::Changed { removed };
                }
                let level = self.side_mut(side).entry(px).or_default();
                let mut removed = Decimal::ZERO;
                if let Some(o) = level.iter_mut().find(|o| o.0 == diff.oid) {
                    removed = (o.1 - *new_sz).max(Decimal::ZERO);
                    o.1 = *new_sz;
                }
                Applied::Changed { removed }
            }
        }
    }

    /// The orders at one price, front of the queue first.
    pub fn level(&self, side: Side, px: Px) -> impl Iterator<Item = (u64, Sz)> + '_ {
        self.side(side).get(&px).into_iter().flatten().copied()
    }

    /// Size and price of a resting order.
    pub fn order(&self, oid: u64) -> Option<(Side, Px)> {
        self.index.get(&oid).copied()
    }

    /// Remaining size of a resting order.
    pub fn size_of(&self, oid: u64) -> Option<Sz> {
        let (side, px) = self.order(oid)?;
        self.level(side, px).find(|o| o.0 == oid).map(|o| o.1)
    }

    /// Number of resting orders.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// No order rests.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The aggregated book, `depth` levels a side, best price first.
    pub fn levels(&self, side: Side, depth: usize) -> Vec<Level> {
        let level = |(px, orders): (&Px, &VecDeque<(u64, Sz)>)| Level {
            px: *px,
            sz: orders.iter().map(|o| o.1).sum(),
            n: u32::try_from(orders.len()).unwrap_or(u32::MAX),
        };
        match side {
            Side::Bid => self.bids.iter().rev().take(depth).map(level).collect(),
            Side::Ask => self.asks.iter().take(depth).map(level).collect(),
        }
    }

    /// Every order of one side in priority order.
    pub fn orders(&self, side: Side) -> Vec<BookOrder> {
        let flat = |(px, orders): (&Px, &VecDeque<(u64, Sz)>)| {
            orders
                .iter()
                .map(|&(oid, sz)| BookOrder { oid, px: *px, sz })
                .collect::<Vec<_>>()
        };
        match side {
            Side::Bid => self.bids.iter().rev().flat_map(flat).collect(),
            Side::Ask => self.asks.iter().flat_map(flat).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn new(oid: u64, side: Side, px: &str, sz: &str, before: Option<u64>) -> OrderDiff {
        OrderDiff {
            oid,
            side,
            px: d(px),
            change: OrderChange::New {
                sz: d(sz),
                insert_before: before,
            },
        }
    }

    fn reduce(oid: u64, side: Side, px: &str, to: &str, filled: bool) -> OrderDiff {
        OrderDiff {
            oid,
            side,
            px: d(px),
            change: OrderChange::Reduce {
                new_sz: d(to),
                filled,
            },
        }
    }

    fn oids(b: &L4Book, side: Side, px: &str) -> Vec<u64> {
        b.level(side, d(px)).map(|o| o.0).collect()
    }

    #[test]
    fn time_priority_and_priority_inserts() {
        let mut b = L4Book::default();
        b.apply(&new(1, Side::Bid, "100", "1", None));
        b.apply(&new(2, Side::Bid, "100", "2", None));
        b.apply(&new(3, Side::Bid, "100", "3", Some(2)));
        b.apply(&new(4, Side::Bid, "100", "4", Some(99))); // unknown anchor: the back
        assert_eq!(oids(&b, Side::Bid, "100"), vec![1, 3, 2, 4]);
        assert_eq!(b.levels(Side::Bid, 5)[0].sz, d("10"));
        assert_eq!(b.levels(Side::Bid, 5)[0].n, 4);
    }

    #[test]
    fn reductions_partial_full_and_unknown() {
        let mut b = L4Book::default();
        b.apply(&new(1, Side::Ask, "101", "2", None));
        b.apply(&new(2, Side::Ask, "102", "1", None));
        assert_eq!(
            b.apply(&reduce(1, Side::Ask, "101", "0.5", true)),
            Applied::Changed { removed: d("1.5") }
        );
        assert_eq!(b.size_of(1), Some(d("0.5")));
        assert_eq!(
            b.apply(&reduce(1, Side::Ask, "101", "0", false)),
            Applied::Changed { removed: d("0.5") }
        );
        assert_eq!(b.levels(Side::Ask, 5).len(), 1, "the empty level is gone");
        assert_eq!(
            b.apply(&reduce(7, Side::Ask, "101", "0", true)),
            Applied::UnknownOrder
        );
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn sides_are_ordered_best_first_and_round_trip() {
        let mut b = L4Book::default();
        for (oid, px) in [(1, "99"), (2, "100"), (3, "98")] {
            b.apply(&new(oid, Side::Bid, px, "1", None));
        }
        for (oid, px) in [(4, "102"), (5, "101")] {
            b.apply(&new(oid, Side::Ask, px, "1", None));
        }
        let px: Vec<Px> = b.levels(Side::Bid, 2).iter().map(|l| l.px).collect();
        assert_eq!(px, vec![d("100"), d("99")]);
        assert_eq!(b.levels(Side::Ask, 1)[0].px, d("101"));
        let copy = L4Book::from_orders(&b.orders(Side::Bid), &b.orders(Side::Ask));
        assert_eq!(copy, b);
    }
}
