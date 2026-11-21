//! The 20-level book kept in step with the `l2` diff channel.

use rust_decimal::Decimal;
use sb_core::Level;
use sb_types::common::L2Book;
use sb_types::ws::L2Diff;

/// Levels per side the `l2` channel shows. A diff that leaves more than this did not apply
/// cleanly.
pub const MAX_LEVELS: usize = 20;

/// Why a diff could not be applied. Any of these means the local book can no longer be trusted
/// and must be rebuilt from a fresh snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiffError {
    /// The diff names another coin than the book.
    #[error("diff is for {got}, book is {want}")]
    CoinMismatch {
        /// Coin of the book.
        want: String,
        /// Coin in the diff.
        got: String,
    },
    /// A removal index points past the end of the previous book.
    #[error("side {side}: remove index {index} out of range (book has {len} levels)")]
    RemoveOutOfRange {
        /// 0 = bids, 1 = asks.
        side: usize,
        /// The offending index.
        index: u32,
        /// Levels on that side before the diff.
        len: usize,
    },
    /// A level arrived with a negative size.
    #[error("side {side}: negative size at {px}")]
    NegativeSize {
        /// 0 = bids, 1 = asks.
        side: usize,
        /// Price of the level.
        px: Decimal,
    },
    /// The result has more levels than the channel ever shows.
    #[error("side {side}: {len} levels after the diff")]
    TooManyLevels {
        /// 0 = bids, 1 = asks.
        side: usize,
        /// Levels after the diff.
        len: usize,
    },
    /// The result has a best bid at or above the best ask.
    #[error("book crossed after the diff: bid {bid} >= ask {ask}")]
    Crossed {
        /// Best bid after the diff.
        bid: Decimal,
        /// Best ask after the diff.
        ask: Decimal,
    },
}

/// One coin's visible book. `n` (orders at the level) is `0` where it is unknown: diffs carry
/// no order count, so a level a diff inserted or resized has `n == 0` until a full `l2Book`
/// frame for the same block refreshes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookState {
    /// Coin.
    pub coin: String,
    /// Block time of the state, ms.
    pub time: u64,
    /// Bids, highest price first.
    pub bids: Vec<Level>,
    /// Asks, lowest price first.
    pub asks: Vec<Level>,
}

fn convert(levels: &[sb_types::common::Level]) -> Vec<Level> {
    levels
        .iter()
        .map(|l| Level {
            px: l.px.get(),
            sz: l.sz.get(),
            n: l.n,
        })
        .collect()
}

fn to_wire(levels: &[Level]) -> Vec<sb_types::common::Level> {
    levels
        .iter()
        .map(|l| sb_types::common::Level {
            px: l.px.into(),
            sz: l.sz.into(),
            n: l.n,
        })
        .collect()
}

impl BookState {
    /// Builds the book from a snapshot (`l2` `s` frame or an `l2Book` frame).
    pub fn from_snapshot(book: &L2Book) -> Self {
        Self {
            coin: book.coin.clone(),
            time: book.time,
            bids: convert(&book.levels[0]),
            asks: convert(&book.levels[1]),
        }
    }

    /// The book in wire form, as an `l2Book` response would carry it.
    pub fn to_l2_book(&self) -> L2Book {
        L2Book {
            coin: self.coin.clone(),
            time: self.time,
            levels: [to_wire(&self.bids), to_wire(&self.asks)],
            spread: None,
            fast: false,
        }
    }

    /// Applies one diff: per side, delete the levels at indexes `r[side]` of the previous book,
    /// insert or overwrite each `l[side]` entry by price, re-sort. On error the book is left
    /// unchanged.
    ///
    /// The spec saw removals only through `r`. A zero size in `l` is nevertheless treated as a
    /// removal rather than an error (see [`zero_size_removes_level`]).
    pub fn apply(&mut self, diff: &L2Diff) -> Result<(), DiffError> {
        if diff.c != self.coin {
            return Err(DiffError::CoinMismatch {
                want: self.coin.clone(),
                got: diff.c.clone(),
            });
        }
        let mut sides = [self.bids.clone(), self.asks.clone()];
        for (side, levels) in sides.iter_mut().enumerate() {
            let len = levels.len();
            let mut remove: Vec<u32> = diff.r[side].clone();
            remove.sort_unstable();
            remove.dedup();
            if let Some(&index) = remove.iter().find(|&&i| i as usize >= len) {
                return Err(DiffError::RemoveOutOfRange { side, index, len });
            }
            for &i in remove.iter().rev() {
                levels.remove(i as usize);
            }
            for entry in &diff.l[side] {
                let (px, sz) = (entry.p.get(), entry.s.get());
                if sz.is_sign_negative() && !sz.is_zero() {
                    return Err(DiffError::NegativeSize { side, px });
                }
                let pos = levels.iter().position(|l| l.px == px);
                if sz.is_zero() && zero_size_removes_level() {
                    if let Some(p) = pos {
                        levels.remove(p);
                    }
                    continue;
                }
                match pos {
                    Some(p) if levels[p].sz == sz => {}
                    Some(p) => {
                        levels[p].sz = sz;
                        levels[p].n = 0;
                    }
                    None => levels.push(Level { px, sz, n: 0 }),
                }
            }
            if side == 0 {
                levels.sort_by_key(|l| std::cmp::Reverse(l.px));
            } else {
                levels.sort_by_key(|l| l.px);
            }
            if levels.len() > MAX_LEVELS {
                return Err(DiffError::TooManyLevels {
                    side,
                    len: levels.len(),
                });
            }
        }
        if let (Some(b), Some(a)) = (sides[0].first(), sides[1].first())
            && b.px >= a.px
        {
            return Err(DiffError::Crossed {
                bid: b.px,
                ask: a.px,
            });
        }
        let [bids, asks] = sides;
        self.bids = bids;
        self.asks = asks;
        self.time = diff.t;
        Ok(())
    }

    /// Whether prices and sizes equal the first `depth` levels of `other` on both sides. With
    /// `depth >= 20` this is full equality. Order counts are not compared.
    pub fn matches(&self, other: &L2Book, depth: usize) -> bool {
        let same = |mine: &[Level], theirs: &[sb_types::common::Level]| {
            let want = mine.len().min(depth);
            theirs.len() == want
                && mine
                    .iter()
                    .zip(theirs)
                    .all(|(m, t)| m.px == t.px.get() && m.sz == t.sz.get())
        };
        same(&self.bids, &other.levels[0]) && same(&self.asks, &other.levels[1])
    }

    /// Copies the order counts of a snapshot known to describe the same state.
    pub fn adopt_counts(&mut self, other: &L2Book) {
        for (mine, theirs) in self.bids.iter_mut().zip(&other.levels[0]) {
            mine.n = theirs.n;
        }
        for (mine, theirs) in self.asks.iter_mut().zip(&other.levels[1]) {
            mine.n = theirs.n;
        }
    }
}

/// UNVERIFIED behaviour, kept in one place: the recordings never show a zero-size entry in a
/// diff's `l` (removals always come through `r`). If one ever arrives it is read as "this level
/// is gone" instead of forcing a resync.
pub const fn zero_size_removes_level() -> bool {
    true
}
