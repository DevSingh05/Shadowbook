//! The mirrored view of one coin's market: the visible book, the reference prices and how much of
//! each level paper takers have already used from the displayed book.

use rust_decimal::Decimal;
use sb_core::{Level, Px, Side, Sz, TimeMs};
use serde::{Deserialize, Serialize};

/// Mirrored state of one coin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Market {
    /// Visible bids, best first.
    pub bids: Vec<Level>,
    /// Visible asks, best first.
    pub asks: Vec<Level>,
    /// Time of the last full book snapshot.
    pub book_time: TimeMs,
    /// A full book snapshot has been seen (before that only the touch is known).
    pub depth_known: bool,
    /// Mirrored mark price.
    pub mark_px: Option<Px>,
    /// Mirrored oracle price.
    pub oracle_px: Option<Px>,
    /// Price of the last real trade.
    pub last_trade_px: Option<Px>,
    /// Bid and ask levels in the last full snapshot. A side that arrived with fewer levels than
    /// the feed delivers is fully visible; the mirrored side itself can be shorter than the
    /// snapshot because trades and top-of-book updates remove levels from it.
    #[serde(default)]
    pub book_levels: (usize, usize),
    /// Hour (nearest, since the epoch) of the last funding settlement applied to the coin.
    #[serde(default)]
    pub last_funding_hour: Option<u64>,
    /// Synthetic funding state ([`crate::EngineConfig::synthetic_funding`]); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premium: Option<PremiumAccrual>,
    /// Recent full snapshots as received (time, bids, asks, level counts), oldest first, for
    /// [`Market::fresh_sz`]. Trimmed so the oldest is the last one at or before
    /// [`PRIORITY_WINDOW_MS`] ago, so it holds a handful of snapshots.
    #[serde(default)]
    history: Vec<Snapshot>,
    /// Size paper takers took from bid levels that has not yet turned over.
    used_bids: Vec<(Px, Sz)>,
    /// Same for asks.
    used_asks: Vec<(Px, Sz)>,
}

/// Premium samples of the current hour and settlements waiting for their grace period.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PremiumAccrual {
    /// Hour (since the epoch) being sampled.
    pub hour: u64,
    /// Sum of this hour's samples.
    pub sum: Decimal,
    /// Number of samples.
    pub n: u64,
    /// Last 5-second slot sampled.
    pub slot: u64,
    /// `(hour index of the boundary, hourly rate)` not yet settled.
    pub due: Vec<(u64, Decimal)>,
}

/// Average execution price to trade `notional` against `levels` (best first), or `None` for an
/// empty side. A side thinner than `notional` gives the average over what it shows.
pub fn impact_px(levels: &[Level], notional: Decimal) -> Option<Px> {
    let (mut spent, mut filled) = (Decimal::ZERO, Decimal::ZERO);
    for l in levels {
        if spent >= notional || l.px <= Decimal::ZERO {
            break;
        }
        let take = l.sz.min((notional - spent) / l.px);
        spent += take * l.px;
        filled += take;
    }
    (filled > Decimal::ZERO).then(|| spent / filled)
}

/// Hyperliquid sorts the orders placed at a level within this many milliseconds by ALO priority
/// fee instead of arrival (docs: for-developers/api/priority-fees).
pub const PRIORITY_WINDOW_MS: TimeMs = 400;

type Snapshot = (TimeMs, Vec<Level>, Vec<Level>, (usize, usize));

/// True when `a` is a better price than `b` for a resting order on `side`.
pub fn better(side: Side, a: Px, b: Px) -> bool {
    match side {
        Side::Bid => a > b,
        Side::Ask => a < b,
    }
}

impl Market {
    /// The visible levels of one side, best first.
    pub fn side(&self, side: Side) -> &[Level] {
        match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        }
    }

    fn side_mut(&mut self, side: Side) -> (&mut Vec<Level>, &mut Vec<(Px, Sz)>) {
        match side {
            Side::Bid => (&mut self.bids, &mut self.used_bids),
            Side::Ask => (&mut self.asks, &mut self.used_asks),
        }
    }

    /// Best price of one side.
    pub fn best(&self, side: Side) -> Option<Px> {
        self.side(side).first().map(|l| l.px)
    }

    /// Mid of the mirrored touch.
    pub fn mid(&self) -> Option<Px> {
        Some((self.best(Side::Bid)? + self.best(Side::Ask)?) / Decimal::TWO)
    }

    /// The price used for margin and PnL: mirrored mark, else the book mid, else the last trade.
    /// The fallbacks only matter before the first `AssetCtx` arrives (and in recordings without one).
    pub fn reference_px(&self) -> Option<Px> {
        self.mark_px.or_else(|| self.mid()).or(self.last_trade_px)
    }

    /// Replace the book with a full snapshot.
    pub fn apply_book(&mut self, time_ms: TimeMs, bids: &[Level], asks: &[Level]) {
        // Growth adds new size once. A decrease retires consumed size first.
        for (old, new, used) in [
            (&self.bids, bids, &mut self.used_bids),
            (&self.asks, asks, &mut self.used_asks),
        ] {
            used.retain_mut(|(px, taken)| {
                let Some(next) = new.iter().find(|l| l.px == *px) else {
                    return false;
                };
                let Some(prev) = old.iter().find(|l| l.px == *px) else {
                    return false;
                };
                *taken -= (prev.sz - next.sz).max(Decimal::ZERO);
                *taken > Decimal::ZERO
            });
        }
        self.bids = bids.to_vec();
        self.asks = asks.to_vec();
        self.book_time = time_ms;
        self.depth_known = true;
        self.book_levels = (bids.len(), asks.len());
        self.remember(time_ms, bids.to_vec(), asks.to_vec());
    }

    pub(crate) fn forget_consumption(&mut self) {
        self.used_bids.clear();
        self.used_asks.clear();
    }

    /// Adds the mirrored book as of `time_ms` to the history behind [`Market::fresh_sz`]. Called
    /// after a top-of-book update, which arrives several times per full snapshot, so the touch's
    /// growth is timed more finely than snapshots alone allow.
    pub fn note_touch(&mut self, time_ms: TimeMs) {
        if self.depth_known {
            self.remember(time_ms, self.bids.clone(), self.asks.clone());
        }
    }

    fn remember(&mut self, time_ms: TimeMs, bids: Vec<Level>, asks: Vec<Level>) {
        if self.history.last().is_some_and(|h| h.0 > time_ms) {
            return;
        }
        self.history.push((time_ms, bids, asks, self.book_levels));
        let cutoff = time_ms.saturating_sub(PRIORITY_WINDOW_MS);
        let keep_from = self
            .history
            .iter()
            .rposition(|h| h.0 <= cutoff)
            .unwrap_or(0);
        self.history.drain(..keep_from);
    }

    /// Overlay the touch: levels better than the new best are gone, the best level is replaced.
    pub fn apply_bbo(&mut self, bid: Option<&Level>, ask: Option<&Level>) {
        self.overlay(bid, ask, true);
    }

    pub(crate) fn overlay(&mut self, bid: Option<&Level>, ask: Option<&Level>, carry: bool) {
        for (side, top) in [(Side::Bid, bid), (Side::Ask, ask)] {
            let (levels, used) = self.side_mut(side);
            match top {
                None => {
                    levels.clear();
                    used.clear();
                }
                Some(t) => {
                    levels.retain(|l| !better(side, l.px, t.px));
                    used.retain_mut(|(px, taken)| {
                        if *px != t.px {
                            return !better(side, *px, t.px);
                        }
                        let Some(old) = levels.first().filter(|l| l.px == *px) else {
                            return false;
                        };
                        *taken -= (old.sz - t.sz).max(Decimal::ZERO);
                        carry && *taken > Decimal::ZERO
                    });
                    match levels.first_mut() {
                        Some(l) if l.px == t.px => *l = t.clone(),
                        _ => levels.insert(0, t.clone()),
                    }
                }
            }
        }
    }

    /// A real trade consumed resting size on the side opposite the aggressor. Keeps the mirrored
    /// book honest between a block's trades and its book update.
    pub fn apply_trade(&mut self, time_ms: TimeMs, px: Px, sz: Sz, aggressor: Side) {
        self.trade(time_ms, px, sz, aggressor, true);
    }

    pub(crate) fn trade(&mut self, time_ms: TimeMs, px: Px, sz: Sz, aggressor: Side, carry: bool) {
        self.last_trade_px = Some(px);
        if time_ms <= self.book_time {
            return;
        }
        let side = aggressor.opposite();
        let (levels, used) = self.side_mut(side);
        if carry {
            used.retain_mut(|(price, taken)| {
                if *price == px {
                    *taken -= sz;
                }
                !better(side, *price, px) && *taken > Decimal::ZERO
            });
        }
        levels.retain(|l| !better(side, l.px, px));
        if let Some(l) = levels.first_mut().filter(|l| l.px == px) {
            l.sz = (l.sz - sz).max(Decimal::ZERO);
            if l.sz.is_zero() {
                levels.remove(0);
            }
        }
    }

    /// Size still available to a paper taker at a level.
    pub fn available(&self, side: Side, level: &Level) -> Sz {
        let used = match side {
            Side::Bid => &self.used_bids,
            Side::Ask => &self.used_asks,
        };
        let taken = used
            .iter()
            .find(|(px, _)| *px == level.px)
            .map_or(Decimal::ZERO, |u| u.1);
        (level.sz - taken).max(Decimal::ZERO)
    }

    /// Record that a paper taker took `sz` at `px` on `side`.
    pub fn consume(&mut self, side: Side, px: Px, sz: Sz) {
        let (_, used) = self.side_mut(side);
        match used.iter_mut().find(|(p, _)| *p == px) {
            Some(u) => u.1 += sz,
            None => used.push((px, sz)),
        }
    }

    /// Total visible size of one side.
    pub fn visible_sz(&self, side: Side) -> Sz {
        self.side(side).iter().map(|l| l.sz).sum()
    }

    /// Displayed size at `px` on `side` for the queue estimator: `Some(size)` when the level is
    /// shown, `Some(0)` when the price is inside the visible range but has no level (or is better
    /// than the best price), `None` when the price is outside the visible range.
    pub fn displayed(&self, side: Side, px: Px, visible_levels: usize) -> Option<Sz> {
        self.displayed_n(side, px, visible_levels).map(|(sz, _)| sz)
    }

    /// [`Market::displayed`] with the level's order count (`0` for an absent level).
    pub fn displayed_n(&self, side: Side, px: Px, visible_levels: usize) -> Option<(Sz, u32)> {
        let levels = self.side(side);
        if let Some(l) = levels.iter().find(|l| l.px == px) {
            return Some((l.sz, l.n));
        }
        let empty = Some((Decimal::ZERO, 0));
        let shown = match side {
            Side::Bid => self.book_levels.0,
            Side::Ask => self.book_levels.1,
        };
        if self.depth_known && shown < visible_levels {
            return empty;
        }
        let worst = levels.last()?.px;
        // Deeper than the worst visible level: unknown.
        if better(side, worst, px) { None } else { empty }
    }

    /// Size that joined the level at `px` within the last [`PRIORITY_WINDOW_MS`] before `now`, as
    /// far as snapshots show: the growth since the last snapshot at or before the window start (the
    /// whole level when it did not exist then). A lower bound, since an order that joined while
    /// older ones left nets out. `None` when no snapshot is old enough or the price was out of
    /// view in it or now.
    pub fn fresh_sz(&self, side: Side, px: Px, now: TimeMs, visible_levels: usize) -> Option<Sz> {
        let cutoff = now.checked_sub(PRIORITY_WINDOW_MS)?;
        let (_, bids, asks, counts) = self.history.iter().rev().find(|h| h.0 <= cutoff)?;
        let (levels, shown) = match side {
            Side::Bid => (bids, counts.0),
            Side::Ask => (asks, counts.1),
        };
        let then = match levels.iter().find(|l| l.px == px) {
            Some(l) => l.sz,
            None if shown < visible_levels => Decimal::ZERO,
            None if better(side, levels.last()?.px, px) => return None,
            None => Decimal::ZERO,
        };
        let (now_sz, _) = self.displayed_n(side, px, visible_levels)?;
        Some((now_sz - then).max(Decimal::ZERO))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn fresh_size_is_growth_since_the_window_start() {
        let mut m = Market::default();
        m.apply_book(1_000, &[lv(dec!(100), dec!(5))], &[lv(dec!(101), dec!(2))]);
        // Too early: no snapshot 400 ms old yet.
        assert_eq!(m.fresh_sz(Side::Bid, dec!(100), 1_300, 20), None);
        m.apply_book(1_200, &[lv(dec!(100), dec!(6))], &[lv(dec!(101), dec!(2))]);
        m.apply_book(
            1_500,
            &[lv(dec!(100.5), dec!(1)), lv(dec!(100), dec!(8))],
            &[lv(dec!(101), dec!(1))],
        );
        // At 1500 the baseline is the 1000 snapshot: 8 - 5 joined, the new level is all fresh,
        // a shrinking level has nothing fresh.
        assert_eq!(m.fresh_sz(Side::Bid, dec!(100), 1_500, 20), Some(dec!(3)));
        assert_eq!(m.fresh_sz(Side::Bid, dec!(100.5), 1_500, 20), Some(dec!(1)));
        assert_eq!(m.fresh_sz(Side::Ask, dec!(101), 1_500, 20), Some(dec!(0)));
        // At 1650 the baseline moves to the 1200 snapshot, and the 1000 one is trimmed.
        assert_eq!(m.fresh_sz(Side::Bid, dec!(100), 1_650, 20), Some(dec!(2)));
        m.apply_book(1_700, &[lv(dec!(100), dec!(8))], &[lv(dec!(101), dec!(1))]);
        assert_eq!(m.history.len(), 3);
        // A full side deeper than the price in the baseline: unknown.
        assert_eq!(m.fresh_sz(Side::Bid, dec!(99), 1_650, 1), None);
    }

    fn lv(px: Decimal, sz: Decimal) -> Level {
        Level { px, sz, n: 1 }
    }

    fn book() -> Market {
        let mut m = Market::default();
        m.apply_book(
            10,
            &[lv(dec!(99), dec!(5)), lv(dec!(98), dec!(7))],
            &[lv(dec!(101), dec!(2)), lv(dec!(102), dec!(3))],
        );
        m
    }

    #[test]
    fn bbo_overlays_the_touch() {
        let mut m = book();
        m.apply_bbo(Some(&lv(dec!(98), dec!(4))), Some(&lv(dec!(100), dec!(1))));
        assert_eq!(m.bids, vec![lv(dec!(98), dec!(4))]);
        assert_eq!(
            m.asks,
            vec![
                lv(dec!(100), dec!(1)),
                lv(dec!(101), dec!(2)),
                lv(dec!(102), dec!(3))
            ]
        );
        assert_eq!(m.mid(), Some(dec!(99)));
    }

    #[test]
    fn trades_deplete_the_level_until_the_next_snapshot() {
        let mut m = book();
        m.apply_trade(5, dec!(101), dec!(1), Side::Bid); // older than the book: ignored
        assert_eq!(m.asks[0].sz, dec!(2));
        m.apply_trade(11, dec!(101), dec!(1.5), Side::Bid);
        assert_eq!(m.asks[0], lv(dec!(101), dec!(0.5)));
        m.apply_trade(12, dec!(102), dec!(1), Side::Bid); // traded through 101
        assert_eq!(m.asks, vec![lv(dec!(102), dec!(2))]);
    }

    #[test]
    fn displayed_knows_the_visible_range() {
        let m = book();
        assert_eq!(m.displayed(Side::Bid, dec!(98), 2), Some(dec!(7)));
        assert_eq!(m.displayed(Side::Bid, dec!(98.5), 2), Some(dec!(0)));
        assert_eq!(m.displayed(Side::Bid, dec!(100), 2), Some(dec!(0)));
        assert_eq!(m.displayed(Side::Bid, dec!(97), 2), None);
        // Fewer levels than the cap: the whole side is visible.
        assert_eq!(m.displayed(Side::Bid, dec!(97), 20), Some(dec!(0)));
        assert_eq!(m.displayed(Side::Ask, dec!(103), 2), None);
        // Before any snapshot only the touch is known.
        let mut t = Market::default();
        assert_eq!(t.displayed(Side::Bid, dec!(97), 20), None);
        t.apply_bbo(Some(&lv(dec!(99), dec!(5))), None);
        assert_eq!(t.displayed(Side::Bid, dec!(99), 20), Some(dec!(5)));
        assert_eq!(t.displayed(Side::Bid, dec!(98), 20), None);
        assert_eq!(t.displayed(Side::Bid, dec!(99.5), 20), Some(dec!(0)));
    }

    #[test]
    fn paper_consumption_survives_unchanged_depth_and_retires_on_turnover() {
        let mut m = book();
        m.consume(Side::Ask, dec!(101), dec!(1.5));
        assert_eq!(m.available(Side::Ask, &m.asks[0]), dec!(0.5));
        m.apply_bbo(Some(&lv(dec!(99), dec!(5))), Some(&lv(dec!(101), dec!(2))));
        assert_eq!(m.available(Side::Ask, &m.asks[0]), dec!(0.5));
        m.apply_book(11, &[], &[lv(dec!(101), dec!(3))]);
        assert_eq!(m.available(Side::Ask, &m.asks[0]), dec!(1.5));
        m.apply_trade(12, dec!(101), dec!(1), Side::Bid);
        assert_eq!(m.available(Side::Ask, &m.asks[0]), dec!(1.5));
        m.apply_book(13, &[], &[lv(dec!(101), dec!(2))]);
        assert_eq!(m.available(Side::Ask, &m.asks[0]), dec!(1.5));
        m.apply_book(14, &[], &[]);
        m.apply_book(15, &[], &[lv(dec!(101), dec!(2))]);
        assert_eq!(m.available(Side::Ask, &m.asks[0]), dec!(2));
    }
}
