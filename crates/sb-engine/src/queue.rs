//! The queue-position estimator of `docs/spec/market-data-measurements.md` section 8.
//!
//! One [`QueueState`] per resting paper order. It is fed two things: samples of the displayed size
//! at the order's price ([`QueueState::on_sample`], rules 3-6) and real trade rows at or through
//! that price ([`QueueState::on_trade`], rule 2). It never sees the order book itself.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sb_core::{OrderChange, OrderDiff, Sz, TimeMs};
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
    /// Rule 3b: hidden turnover inferred from the level's order count (issue #39).
    Churn,
    /// Counted from an order-level feed: the real orders ahead were seen to fill or cancel.
    Observed,
}

/// Per-coin settings of the estimator (`EngineConfig::queue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueParams {
    /// Share of net unexplained shrinkage assumed to be ahead of the order (rule 3).
    pub cancel_share: Decimal,
    /// Share of the hidden turnover inferred from the order count `n` assumed to be ahead of the
    /// order (rule 3b). 0 turns the rule off for the point estimate; the optimistic bound always
    /// applies it in full.
    #[serde(default)]
    pub churn_share: Decimal,
}

impl Default for QueueParams {
    fn default() -> Self {
        Self {
            cancel_share: Decimal::new(5, 1),
            churn_share: Decimal::ZERO,
        }
    }
}

impl QueueParams {
    /// `cancel_share` alone, with rule 3b off.
    pub fn with_cancel_share(cancel_share: Decimal) -> Self {
        Self {
            cancel_share,
            churn_share: Decimal::ZERO,
        }
    }
}

/// Size cancelled at a level between two samples, inferred from both the size and the order count
/// (rule 3b). `prev`/`n0` describe the last sample, `base` is `prev` less the volume traded at the
/// price since then, `new`/`n1` the new sample. With `avg = prev / n0` the mean resting order:
///
/// `cancelled = max(0, d, (n0 − n1) × avg, (n1 − n0) × avg + d)`, where `d = base − new`.
///
/// Orders leaving while the size holds, or orders joining while it does not grow, can only mean
/// that orders were cancelled and replaced inside one sample. The count does not see a cancel and
/// re-add of the same number of orders, so this is still a lower estimate of the turnover.
fn cancelled_size(prev: Sz, n0: u32, base: Sz, new: Sz, n1: u32) -> Sz {
    let zero = Decimal::ZERO;
    let d = base - new;
    if n0 == 0 || prev <= zero {
        return d.max(zero);
    }
    let avg = prev / Decimal::from(n0);
    let dn = Decimal::from(n1) - Decimal::from(n0);
    d.max(zero).max(-dn * avg).max(dn * avg + d)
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
    /// Order count of the last sample at the price, when the sample carried one.
    #[serde(default)]
    pub level_n: Option<u32>,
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
    /// With an order-level feed: the real orders ahead, by oid, with their remaining size.
    /// `ahead` is then their sum and rules 3-6 leave it alone; [`QueueState::on_order_diff`]
    /// moves it. Dropped on a feed gap, after which the order falls back to the estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<BTreeMap<u64, Sz>>,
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
            level_n: None,
            traded_since_sample: Decimal::ZERO,
            source: QueueSource::Placement,
            in_gap: false,
            blk_time: None,
            blk_left: Decimal::ZERO,
            blk_ahead: None,
            blk_lo: Decimal::ZERO,
            blk_hi: None,
            exact: None,
        }
    }

    /// Placement with an order-level book: every real order resting at the price is ahead.
    pub fn at_placement_exact(ahead: impl IntoIterator<Item = (u64, Sz)>) -> Self {
        let map: BTreeMap<u64, Sz> = ahead.into_iter().collect();
        let sum: Sz = map.values().copied().sum();
        let mut q = Self::at_placement(Some(sum));
        q.level_n = Some(u32::try_from(map.len()).unwrap_or(u32::MAX));
        q.exact = Some(map);
        q
    }

    /// Whether `ahead` is counted from real orders rather than estimated.
    pub fn is_exact(&self) -> bool {
        self.exact.is_some()
    }

    /// One change to a real order at this order's price and side. An order ahead that fills or
    /// cancels leaves the queue ahead; a new order joins it only when it was inserted directly in
    /// front of an order that is ahead (priority ALO). Everything else joined behind. No-op
    /// without an order-level book.
    pub fn on_order_diff(&mut self, diff: &OrderDiff) {
        let Some(map) = self.exact.as_mut() else {
            return;
        };
        match &diff.change {
            OrderChange::New {
                sz,
                insert_before: Some(anchor),
            } if map.contains_key(anchor) => {
                map.insert(diff.oid, *sz);
            }
            OrderChange::Reduce { new_sz, .. } if map.contains_key(&diff.oid) => {
                if new_sz.is_zero() {
                    map.remove(&diff.oid);
                } else {
                    map.insert(diff.oid, *new_sz);
                }
            }
            _ => return,
        }
        let sum: Sz = map.values().copied().sum();
        self.ahead = Some(sum);
        self.ahead_lo = sum;
        self.ahead_hi = Some(sum);
        self.source = QueueSource::Observed;
    }

    /// Rule 1 with the order count of the level, so rule 3b can start from the first sample.
    pub fn at_placement_n(displayed: Option<Sz>, n: Option<u32>) -> Self {
        let mut q = Self::at_placement(displayed);
        q.level_n = displayed.and(n);
        q
    }

    /// ALO priority fee at placement: Hyperliquid sorts the orders that joined the level within the
    /// last 400 ms by fee, so a fee-paying order can go ahead of the `fresh` size (see
    /// [`crate::market::Market::fresh_sz`]). The optimistic bound assumes it outbids all of it,
    /// the point estimate a `share` of it, and the pessimistic bound none, since other fee payers
    /// may pay more. The fee rates of other orders are not public.
    pub fn jump_fresh(&mut self, fresh: Sz, share: Decimal) {
        let zero = Decimal::ZERO;
        if let Some(a) = self.ahead {
            self.ahead = Some((a - fresh * share).max(zero));
        }
        self.ahead_lo = (self.ahead_lo - fresh).max(zero);
    }

    /// Rules 3-6: a new sample of the displayed size at the price. `None` means the price is
    /// outside the visible range. Same as [`QueueState::on_sample_n`] without an order count.
    pub fn on_sample(&mut self, displayed: Option<Sz>, cancel_share: Decimal) {
        self.on_sample_n(
            displayed,
            None,
            QueueParams::with_cancel_share(cancel_share),
        );
    }

    /// Rules 3-6 with the level's order count `n` when the sample carries one (`bbo` and `l2`
    /// levels do; `Some(0)` for an absent level). With both the previous and the new count known,
    /// rule 3b adds the hidden turnover of [`cancelled_size`] to the net shrinkage of rule 3: the
    /// point estimate takes it at `params.churn_share`, the optimistic bound in full, and the
    /// pessimistic bound not at all.
    pub fn on_sample_n(&mut self, displayed: Option<Sz>, n: Option<u32>, params: QueueParams) {
        let zero = Decimal::ZERO;
        self.blk_time = None;
        self.in_gap = false;
        let traded = std::mem::replace(&mut self.traded_since_sample, zero);
        let prev_n = std::mem::replace(&mut self.level_n, displayed.and(n));
        if self.exact.is_some() {
            self.level_sz = displayed;
            return; // the order-level diffs move `ahead`
        }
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
                let net = d.max(zero);
                // Rule 3b: turnover the size alone does not show.
                let hidden = match (prev_n, n) {
                    (Some(n0), Some(n1)) if base > zero => {
                        (cancelled_size(prev, n0, base, new, n1) - net).max(zero)
                    }
                    _ => zero,
                };
                let mut est = a;
                if base > zero && net + hidden > zero {
                    // Rule 3: cancels, spread over the queue in proportion to the size ahead.
                    let unit = Decimal::ONE;
                    let shrink = |x: Sz, c: Sz| (x - c.min(base) * (x / base)).max(zero);
                    let c_net = net * params.cancel_share.clamp(zero, unit);
                    let c_hidden = hidden * params.churn_share.clamp(zero, unit);
                    let after_net = shrink(a, c_net);
                    est = shrink(a, c_net + c_hidden);
                    self.ahead_lo = shrink(self.ahead_lo, net + hidden);
                    if est < after_net {
                        self.source = QueueSource::Churn;
                    } else if est < a {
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
    fn priority_jump_moves_point_and_optimistic_bound_only() {
        let mut q = QueueState::at_placement(Some(dec!(10)));
        q.jump_fresh(dec!(4), dec!(0.5));
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi),
            (Some(dec!(8)), dec!(6), Some(dec!(10)))
        );
        q.jump_fresh(dec!(20), dec!(1));
        assert_eq!((q.ahead, q.ahead_lo), (Some(dec!(0)), dec!(0)));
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

    #[test]
    fn rule3b_cancelled_size_reads_the_order_count() {
        // Level of 10 in 5 orders (mean 2), no trades.
        let c = |new, n1| cancelled_size(dec!(10), 5, dec!(10), new, n1);
        // Nothing moved: nothing can be concluded.
        assert_eq!(c(dec!(10), 5), dec!(0));
        // Two orders left and the size held: 4 cancelled and 4 re-added.
        assert_eq!(c(dec!(10), 3), dec!(4));
        // Two orders joined and the size held: at least 4 cancelled to make room.
        assert_eq!(c(dec!(10), 7), dec!(4));
        // Consistent moves show no hidden turnover: 2 orders and 4 lots left, or joined.
        assert_eq!(c(dec!(6), 3), dec!(4));
        assert_eq!(c(dec!(14), 7), dec!(0));
        // No count: the net shrinkage alone.
        assert_eq!(cancelled_size(dec!(10), 0, dec!(10), dec!(7), 4), dec!(3));
    }

    #[test]
    fn rule3b_hidden_churn_moves_the_optimistic_bound_and_the_estimate_by_its_share() {
        let run = |churn_share: Decimal| {
            let mut q = QueueState::at_placement_n(Some(dec!(10)), Some(5));
            // The level grows to 20 in 10 orders (joined behind us), then 4 orders turn over
            // with the size flat: 8 hidden cancels out of 20.
            let p = QueueParams {
                cancel_share: HALF,
                churn_share,
            };
            q.on_sample_n(Some(dec!(20)), Some(10), p);
            assert_eq!(q.ahead, Some(dec!(10)));
            q.on_sample_n(Some(dec!(20)), Some(6), p);
            check(&q);
            q
        };
        // Share 0: the point estimate and the pessimistic bound hold, the optimistic bound
        // takes all of it: 10 - 8 * (10 / 20) = 6.
        let q = run(dec!(0));
        assert_eq!(
            (q.ahead, q.ahead_lo, q.ahead_hi, q.source),
            (
                Some(dec!(10)),
                dec!(6),
                Some(dec!(10)),
                QueueSource::Placement
            )
        );
        // Share 0.5: 10 - 4 * (10 / 20) = 8, tagged as churn.
        let q = run(dec!(0.5));
        assert_eq!((q.ahead, q.source), (Some(dec!(8)), QueueSource::Churn));
        // A sample without a count forgets it, so the next one infers nothing.
        let mut q = run(dec!(1));
        q.on_sample(Some(dec!(20)), HALF);
        assert_eq!(q.level_n, None);
        let before = q.clone();
        q.on_sample_n(Some(dec!(20)), Some(2), QueueParams::default());
        assert_eq!((q.ahead, q.ahead_lo), (before.ahead, before.ahead_lo));
    }

    #[test]
    fn bounds_stay_ordered_with_order_counts() {
        let mut q = QueueState::at_placement_n(Some(dec!(12)), Some(4));
        let p = QueueParams {
            cancel_share: dec!(0.3),
            churn_share: dec!(0.7),
        };
        let samples = [
            (dec!(15), 6),
            (dec!(15), 2),
            (dec!(9), 9),
            (dec!(14), 1),
            (dec!(3), 3),
            (dec!(8), 0),
            (dec!(0), 0),
            (dec!(5), 7),
        ];
        for (i, (sz, n)) in samples.into_iter().enumerate() {
            q.on_trade(i as u64, dec!(1.5), i % 3 == 0, dec!(1), dec!(0));
            check(&q);
            q.on_sample_n(Some(sz), Some(n), p);
            check(&q);
            assert!(q.ahead.unwrap_or_default() <= sz);
        }
    }

    #[test]
    fn old_snapshots_without_an_order_count_still_load() {
        let mut v = serde_json::to_value(QueueState::at_placement(Some(dec!(3)))).expect("json");
        v.as_object_mut().expect("object").remove("level_n");
        let q: QueueState = serde_json::from_value(v).expect("old shape loads");
        assert_eq!((q.ahead, q.level_n), (Some(dec!(3)), None));
        let p: QueueParams = serde_json::from_str(r#"{"cancel_share":"0.8"}"#).expect("params");
        assert_eq!(p, QueueParams::with_cancel_share(dec!(0.8)));
    }
}
