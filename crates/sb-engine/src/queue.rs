//! The queue-position estimator of `docs/spec/market-data-measurements.md` section 8.
//!
//! One [`QueueState`] per resting paper order. It is fed two things: samples of the displayed size
//! at the order's price ([`QueueState::on_sample`], rules 3-6) and real trade rows at or through
//! that price ([`QueueState::on_trade`], rule 2). It never sees the order book itself.

use rust_decimal::Decimal;
use sb_core::{Sz, TimeMs};
use serde::{Deserialize, Serialize};

use crate::types::QueueFillInfo;

/// Which rule last moved the point estimate (section 8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueSource {
    /// Rule 1: the size displayed when the order was placed, or when its price first became visible.
    Placement,
    /// Rule 2: trades at the price consumed the queue ahead.
    Trade,
    /// Rule 3: unexplained shrinkage attributed by `cancel_share`.
    CancelModel,
    /// Rule 4: the level shrank below the estimate.
    Clamp,
    /// Rule 5: the level emptied or the best price moved past it.
    LevelEmptied,
    /// Rule 2: a trade printed at a price strictly worse for the taker.
    TradeThrough,
    /// Rule 7: derived across a feed gap.
    Resync,
}

/// Queue estimate of one resting order (section 8.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    /// Point estimate of the size ahead. `None` while the price has never been visible.
    pub ahead: Option<Sz>,
    /// Optimistic bound (`cancel_share = 1`). 0 while nothing is known.
    pub ahead_lo: Sz,
    /// Pessimistic bound (`cancel_share = 0`). `None` = unknown (never visible, or out of range).
    pub ahead_hi: Option<Sz>,
    /// Last displayed size at the price; `None` when the last sample could not see the price.
    pub level_sz: Option<Sz>,
    /// Volume traded at the price since the last sample (`V_at_since_prev`).
    pub traded_since_sample: Sz,
    /// The rule that last moved `ahead`.
    pub source: QueueSource,
    /// A feed gap happened since the last sample; fills until then are tagged `Resync`.
    pub in_gap: bool,
    /// Block currently being processed by rule 2.
    blk_time: Option<TimeMs>,
    /// Queue ahead not yet absorbed by this block's volume.
    blk_left: Sz,
    /// Estimates at the start of the block, for reporting on fills.
    blk_ahead: Option<Sz>,
    blk_lo: Sz,
    blk_hi: Option<Sz>,
}

impl QueueState {
    /// Rule 1. `displayed` is the size at the price in the last book state, `Some(0)` when the
    /// level does not exist inside the visible range, `None` when the price is outside it.
    pub fn at_placement(displayed: Option<Sz>) -> Self {
        Self {
            ahead: displayed,
            ahead_lo: displayed.unwrap_or(Decimal::ZERO),
            ahead_hi: displayed,
            level_sz: displayed,
            traded_since_sample: Decimal::ZERO,
            source: QueueSource::Placement,
            in_gap: false,
            blk_time: None,
            blk_left: Decimal::ZERO,
            blk_ahead: None,
            blk_lo: Decimal::ZERO,
            blk_hi: None,
        }
    }

    /// Rules 3-6: a new sample of the displayed size at the price. `None` means the price is
    /// outside the visible range.
    pub fn on_sample(&mut self, displayed: Option<Sz>, cancel_share: Decimal) {
        let zero = Decimal::ZERO;
        self.blk_time = None;
        self.in_gap = false;
        let traded = std::mem::replace(&mut self.traded_since_sample, zero);
        let Some(new) = displayed else {
            // Rule 6: freeze the estimate, widen the pessimistic bound to unknown.
            self.ahead_hi = None;
            self.level_sz = None;
            return;
        };
        let new = new.max(zero);
        match (self.ahead, self.level_sz) {
            (None, _) => {
                // Rule 1, second half: the price is visible for the first time.
                self.ahead = Some(new);
                self.ahead_hi = Some(new);
                self.ahead_lo = zero;
                self.source = QueueSource::Placement;
            }
            (Some(a), None) => {
                // Back inside the visible range: only the clamp is exact.
                self.ahead = Some(a.min(new));
                self.ahead_lo = self.ahead_lo.min(new);
                self.ahead_hi = Some(new);
                if new < a {
                    self.source = if new.is_zero() {
                        QueueSource::LevelEmptied
                    } else {
                        QueueSource::Clamp
                    };
                }
            }
            (Some(a), Some(prev)) => {
                let base = prev - traded;
                let d = base - new;
                let mut est = a;
                if d > zero && base > zero {
                    // Rule 3: net cancels, spread over the queue by `cancel_share`.
                    let shrink = |x: Sz, share: Decimal| (x - d * share * (x / base)).max(zero);
                    est = shrink(a, cancel_share.clamp(zero, Decimal::ONE));
                    self.ahead_lo = shrink(self.ahead_lo, Decimal::ONE);
                    if est < a {
                        self.source = QueueSource::CancelModel;
                    }
                }
                // Rules 4 and 5: the level's size bounds everything ahead of us.
                if new < est {
                    est = new;
                    self.source = if new.is_zero() {
                        QueueSource::LevelEmptied
                    } else {
                        QueueSource::Clamp
                    };
                }
                self.ahead = Some(est);
                self.ahead_lo = self.ahead_lo.min(new).min(est);
                self.ahead_hi = Some(self.ahead_hi.map_or(new, |h| h.min(new)).max(est));
            }
        }
        self.level_sz = Some(new);
    }

    /// Rule 2, one real trade row of size `v` at block time `time`, either at the order's price
    /// or `through` it (strictly worse for the taker). `remaining` is the order's open size and
    /// `paper_used` the part of this row already given to paper orders with priority over this one.
    ///
    /// Over one block the fills add up to `min(remaining, max(0, V_at − ahead) + V_through)`, with
    /// one fill per row that overflows. A print through the price proves the level was consumed,
    /// so that volume reaches the order whatever the estimate says; only volume at the price has
    /// to clear the estimated queue first. Returns the size to fill from this row, if any.
    pub fn on_trade(
        &mut self,
        time: TimeMs,
        v: Sz,
        through: bool,
        remaining: Sz,
        paper_used: Sz,
    ) -> Option<(Sz, QueueFillInfo)> {
        let zero = Decimal::ZERO;
        if v <= zero {
            return None;
        }
        if self.blk_time != Some(time) {
            self.blk_time = Some(time);
            self.blk_ahead = self.ahead;
            self.blk_lo = self.ahead_lo;
            self.blk_hi = self.ahead_hi;
            // With no estimate at all, only a trade through the price proves the queue is gone.
            self.blk_left = match self.ahead {
                Some(a) => a,
                None if through => zero,
                None => return self.unknown_at(v),
            };
        } else if self.ahead.is_none() && !through {
            return self.unknown_at(v);
        }
        let overflow = if through {
            v
        } else {
            let absorbed = self.blk_left.min(v);
            self.blk_left -= absorbed;
            v - absorbed
        };
        if !through {
            self.traded_since_sample += v;
            if let Some(a) = self.ahead {
                if a > zero {
                    self.source = QueueSource::Trade;
                }
                self.ahead = Some((a - v).max(zero));
            }
            self.ahead_lo = (self.ahead_lo - v).max(zero);
            self.ahead_hi = self.ahead_hi.map(|h| (h - v).max(zero));
        }
        let fill = (overflow - paper_used).max(zero).min(remaining);
        if fill <= zero {
            return None;
        }
        let source = if self.in_gap {
            QueueSource::Resync
        } else if through {
            QueueSource::TradeThrough
        } else {
            self.source
        };
        Some((
            fill,
            QueueFillInfo {
                source,
                ahead: self.blk_ahead,
                ahead_lo: self.blk_lo,
                ahead_hi: self.blk_hi,
            },
        ))
    }

    /// A trade at the price while the price has never been visible: nothing can be concluded.
    fn unknown_at(&mut self, v: Sz) -> Option<(Sz, QueueFillInfo)> {
        self.traded_since_sample += v;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    const HALF: Decimal = dec!(0.5);

    fn check(q: &QueueState) {
        let a = q.ahead.unwrap_or(Decimal::ZERO);
        assert!(q.ahead_lo >= Decimal::ZERO && q.ahead_lo <= a, "{q:?}");
        if let Some(h) = q.ahead_hi {
            assert!(a <= h, "{q:?}");
        }
    }

    #[test]
    fn rule1_placement_takes_the_displayed_size() {
        let q = QueueState::at_placement(Some(dec!(10)));
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(10)), dec!(10), Some(dec!(10)))
        );
        assert_eq!(q.source, QueueSource::Placement);
        // No level: we are first.
        assert_eq!(QueueState::at_placement(Some(dec!(0))).ahead, Some(dec!(0)));
    }

    #[test]
    fn rule1_outside_the_visible_range() {
        let mut q = QueueState::at_placement(None);
        assert_eq!((q.ahead, q.ahead_hi), (None, None));
        // A trade at the price proves nothing while there is no estimate.
        assert!(q.on_trade(1, dec!(5), false, dec!(1), dec!(0)).is_none());
        q.on_sample(None, HALF);
        assert_eq!(q.ahead, None);
        q.on_sample(Some(dec!(7)), HALF);
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(7)), dec!(0), Some(dec!(7)))
        );
    }

    #[test]
    fn rule2_fill_is_overflow_beyond_the_queue_ahead() {
        // ahead 10, 4 trade at the price: no fill, ahead 6.
        let mut q = QueueState::at_placement(Some(dec!(10)));
        assert!(q.on_trade(1, dec!(4), false, dec!(3), dec!(0)).is_none());
        assert_eq!(q.ahead, Some(dec!(6)));
        assert_eq!(q.source, QueueSource::Trade);
        // Next block: 5 at the price and 2 through. fill = min(3, max(0, 5 - 6) + 2) = 2, from
        // the through row; ahead = max(0, 6 - 5) = 1 (only V_at moves it).
        assert!(q.on_trade(2, dec!(5), false, dec!(3), dec!(0)).is_none());
        let (sz, info) = q
            .on_trade(2, dec!(2), true, dec!(3), dec!(0))
            .expect("fill");
        assert_eq!(sz, dec!(2));
        assert_eq!(info.source, QueueSource::TradeThrough);
        assert_eq!(
            (info.ahead, info.ahead_lo, info.ahead_hi),
            (Some(dec!(6)), dec!(6), Some(dec!(6)))
        );
        assert_eq!(q.ahead, Some(dec!(1)));
    }

    #[test]
    fn rule2_one_fill_per_overflowing_row_capped_by_remaining() {
        let mut q = QueueState::at_placement(Some(dec!(1)));
        let a = q.on_trade(5, dec!(3), false, dec!(4), dec!(0)).map(|f| f.0);
        let b = q.on_trade(5, dec!(1), false, dec!(2), dec!(0)).map(|f| f.0);
        let c = q.on_trade(5, dec!(9), false, dec!(1), dec!(0)).map(|f| f.0);
        // Block total: min(4, 3 + 1 + 9 - 1) = 4, as 2 + 1 + 1.
        assert_eq!((a, b, c), (Some(dec!(2)), Some(dec!(1)), Some(dec!(1))));
        assert_eq!(q.ahead, Some(dec!(0)));
    }

    #[test]
    fn rule2_paper_orders_keep_priority_among_themselves() {
        let mut q = QueueState::at_placement(Some(dec!(0)));
        // An earlier paper order already took 2 of this 3-lot row.
        assert_eq!(
            q.on_trade(1, dec!(3), false, dec!(5), dec!(2)).map(|f| f.0),
            Some(dec!(1))
        );
        assert!(q.on_trade(2, dec!(3), false, dec!(5), dec!(3)).is_none());
    }

    #[test]
    fn rule3_cancel_share_splits_unexplained_shrinkage() {
        // Level 10 -> 6 with no trades: d = 4. ahead = 10 - 4 * 0.5 * (10 / 10) = 8.
        let mut q = QueueState::at_placement(Some(dec!(10)));
        q.on_sample(Some(dec!(6)), HALF);
        // The clamp (rule 4) then caps the point estimate and the pessimistic bound at 6.
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(6)), dec!(6), Some(dec!(6)))
        );
        assert_eq!(q.source, QueueSource::Clamp);

        // Level grows 10 -> 20 (adds join behind us), then 20 -> 16: d = 4, base 20.
        // ahead = 10 - 4 * 0.5 * (10 / 20) = 9; lo = 10 - 4 * (10 / 20) = 8; hi stays 10.
        let mut q = QueueState::at_placement(Some(dec!(10)));
        q.on_sample(Some(dec!(20)), HALF);
        assert_eq!(q.ahead, Some(dec!(10)));
        q.on_sample(Some(dec!(16)), HALF);
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(9)), dec!(8), Some(dec!(10)))
        );
        assert_eq!(q.source, QueueSource::CancelModel);
        check(&q);
    }

    #[test]
    fn rule3_subtracts_trades_before_attributing_cancels() {
        // Level 20, ahead 10. 4 trade at the price, then the level shows 16: fully explained.
        let mut q = QueueState::at_placement(Some(dec!(10)));
        q.on_sample(Some(dec!(20)), HALF);
        q.on_trade(1, dec!(4), false, dec!(1), dec!(0));
        q.on_sample(Some(dec!(16)), HALF);
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(6)), dec!(6), Some(dec!(6)))
        );
        assert_eq!(q.source, QueueSource::Trade);
    }

    #[test]
    fn rule5_level_emptied_puts_us_first() {
        let mut q = QueueState::at_placement(Some(dec!(10)));
        q.on_sample(Some(dec!(0)), HALF);
        assert_eq!(
            (q.ahead, q.source),
            (Some(dec!(0)), QueueSource::LevelEmptied)
        );
        let (sz, info) = q
            .on_trade(9, dec!(2), false, dec!(5), dec!(0))
            .expect("fill");
        assert_eq!((sz, info.source), (dec!(2), QueueSource::LevelEmptied));
    }

    #[test]
    fn rule6_out_of_range_freezes_and_widens() {
        let mut q = QueueState::at_placement(Some(dec!(10)));
        q.on_sample(None, HALF);
        assert_eq!(
            (q.ahead, q.ahead_hi, q.level_sz),
            (Some(dec!(10)), None, None)
        );
        q.on_sample(Some(dec!(4)), HALF);
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(4)), dec!(4), Some(dec!(4)))
        );
        q.on_sample(None, HALF);
        q.on_sample(Some(dec!(30)), HALF);
        assert_eq!((q.ahead, q.ahead_hi), (Some(dec!(4)), Some(dec!(30))));
        check(&q);
    }

    #[test]
    fn rule7_fills_in_a_gap_are_tagged_resync() {
        let mut q = QueueState::at_placement(Some(dec!(0)));
        q.in_gap = true;
        let (_, info) = q
            .on_trade(1, dec!(1), false, dec!(1), dec!(0))
            .expect("fill");
        assert_eq!(info.source, QueueSource::Resync);
        q.on_sample(Some(dec!(3)), HALF);
        assert!(!q.in_gap);
    }

    #[test]
    fn bounds_stay_ordered_under_a_mixed_sequence() {
        let mut q = QueueState::at_placement(Some(dec!(12)));
        let samples = [
            dec!(15),
            dec!(9),
            dec!(9),
            dec!(14),
            dec!(3),
            dec!(8),
            dec!(0),
            dec!(5),
        ];
        for (i, s) in samples.iter().enumerate() {
            q.on_trade(i as u64, dec!(1.5), i % 3 == 0, dec!(1), dec!(0));
            check(&q);
            q.on_sample(Some(*s), dec!(0.5));
            check(&q);
            assert!(q.ahead.unwrap_or_default() <= *s);
        }
    }
}
