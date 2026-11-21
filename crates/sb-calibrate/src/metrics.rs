//! Scoring of predicted against real order outcomes. Pure functions, unit-tested.

/// What happened to one order, really or in the estimator, over the comparison window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outcome {
    /// Size filled inside the real order's lifetime.
    pub filled_sz: f64,
    /// First fill time (ms) inside the real lifetime.
    pub first_fill: Option<u64>,
}

/// Predicted side of one order: the window outcome plus the first fill over the extended
/// horizon (real fill time + slack) used for time-to-fill error.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prediction {
    pub window: Outcome,
    pub first_fill_extended: Option<u64>,
    /// First time the optimistic bound (`ahead_lo`) would have filled, inside the real lifetime.
    pub lo_fill: Option<u64>,
    /// Same for the pessimistic bound (`ahead_hi`).
    pub hi_fill: Option<u64>,
    /// The real order filled while even the optimistic bound still had size ahead of it and
    /// nothing had traded at or through its price since placement: a queue jump that price-time
    /// priority rules out (Hyperliquid's ALO priority fee, docs/accuracy.md).
    pub jumped: bool,
}

/// One scored order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Case {
    pub orig_sz: f64,
    pub t0: u64,
    pub real: Outcome,
    pub pred: Prediction,
}

/// Nearest-rank percentile of a sample (`q` in 0..=1). `None` on an empty sample.
pub fn percentile(xs: &[f64], q: f64) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    let rank = (q.clamp(0.0, 1.0) * v.len() as f64).ceil() as usize;
    Some(v[rank.clamp(1, v.len()) - 1])
}

/// Brier score of probabilistic predictions `p` against binary truths `y`. With 0/1
/// predictions it is the misclassification rate.
pub fn brier(p: &[f64], y: &[bool]) -> Option<f64> {
    if p.is_empty() || p.len() != y.len() {
        return None;
    }
    let s: f64 = p
        .iter()
        .zip(y)
        .map(|(p, &y)| (p - if y { 1.0 } else { 0.0 }).powi(2))
        .sum();
    Some(s / p.len() as f64)
}

/// The real first fill lies between the optimistic and the pessimistic bound's first fill
/// (`None` = never inside the window, i.e. +infinity). An unfilled real order is covered when
/// the pessimistic bound did not fill either.
pub fn within_bounds(real: Option<u64>, lo: Option<u64>, hi: Option<u64>) -> bool {
    let inf = |t: Option<u64>| t.unwrap_or(u64::MAX);
    inf(lo) <= inf(real) && inf(real) <= inf(hi)
}

/// Aggregate error of one cancel_share setting.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Score {
    pub n: usize,
    pub real_fill_rate: f64,
    pub pred_fill_rate: f64,
    /// Misclassification rate of "filled during its life" (= Brier with 0/1 predictions).
    pub brier: f64,
    /// Paper filled, real did not.
    pub false_fills: usize,
    /// Real filled, paper did not (inside the real lifetime).
    pub missed_fills: usize,
    /// Mean |predicted - real filled size| / original size.
    pub size_err: f64,
    /// Mean (predicted - real filled size) / original size: positive = too generous.
    pub size_bias: f64,
    /// Orders that really filled and where paper filled within the extended horizon.
    pub ttf_pairs: usize,
    /// Real fills the paper order never matched, even late.
    pub ttf_never: usize,
    pub ttf_abs_median_s: Option<f64>,
    pub ttf_abs_p90_s: Option<f64>,
    /// Median of predicted - real time to first fill: negative = paper fills too early.
    pub ttf_signed_median_s: Option<f64>,
    /// Share of orders whose real outcome lies inside the [ahead_lo, ahead_hi] band.
    pub bounds_coverage: f64,
    /// Real first fill earlier than even the optimistic bound allows (queue moved faster than
    /// any visible evidence).
    pub before_lo: usize,
    /// Real first fill later than the pessimistic bound (or real unfilled while it filled).
    pub after_hi: usize,
}

pub fn score(cases: &[Case]) -> Score {
    let n = cases.len();
    if n == 0 {
        return Score::default();
    }
    let y: Vec<bool> = cases.iter().map(|c| c.real.filled_sz > 0.0).collect();
    let p: Vec<f64> = cases
        .iter()
        .map(|c| f64::from(u8::from(c.pred.window.filled_sz > 0.0)))
        .collect();
    let mut s = Score {
        n,
        brier: brier(&p, &y).unwrap_or(0.0),
        ..Score::default()
    };
    let (mut abs, mut signed) = (Vec::new(), Vec::new());
    let (mut size_abs, mut size_signed, mut covered) = (0.0, 0.0, 0usize);
    for (c, (&yi, &pi)) in cases.iter().zip(y.iter().zip(&p)) {
        let pf = pi > 0.5;
        s.real_fill_rate += f64::from(u8::from(yi));
        s.pred_fill_rate += pi;
        if pf && !yi {
            s.false_fills += 1;
        }
        if yi && !pf {
            s.missed_fills += 1;
        }
        let d = if c.orig_sz > 0.0 {
            (c.pred.window.filled_sz - c.real.filled_sz) / c.orig_sz
        } else {
            0.0
        };
        size_abs += d.abs();
        size_signed += d;
        if let Some(rf) = c.real.first_fill {
            match c.pred.first_fill_extended {
                Some(pf) => {
                    let e = (pf as f64 - rf as f64) / 1000.0;
                    abs.push(e.abs());
                    signed.push(e);
                }
                None => s.ttf_never += 1,
            }
        }
        let inf = |t: Option<u64>| t.unwrap_or(u64::MAX);
        if within_bounds(c.real.first_fill, c.pred.lo_fill, c.pred.hi_fill) {
            covered += 1;
        } else if inf(c.real.first_fill) < inf(c.pred.lo_fill) {
            s.before_lo += 1;
        } else {
            s.after_hi += 1;
        }
    }
    let nf = n as f64;
    s.real_fill_rate /= nf;
    s.pred_fill_rate /= nf;
    s.size_err = size_abs / nf;
    s.size_bias = size_signed / nf;
    s.ttf_pairs = abs.len();
    s.ttf_abs_median_s = percentile(&abs, 0.5);
    s.ttf_abs_p90_s = percentile(&abs, 0.9);
    s.ttf_signed_median_s = percentile(&signed, 0.5);
    s.bounds_coverage = covered as f64 / nf;
    s
}

/// Index of the best setting: lowest Brier, then lowest median |time-to-fill error|, then lowest
/// size error. Ties keep the earlier (smaller cancel_share) setting.
pub fn best(scores: &[Score]) -> Option<usize> {
    let key = |s: &Score| {
        (
            s.brier,
            s.ttf_abs_median_s.unwrap_or(f64::INFINITY),
            s.size_err,
        )
    };
    (0..scores.len()).min_by(|&a, &b| {
        let (ka, kb) = (key(&scores[a]), key(&scores[b]));
        ka.0.total_cmp(&kb.0)
            .then(ka.1.total_cmp(&kb.1))
            .then(ka.2.total_cmp(&kb.2))
            .then(a.cmp(&b))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(
        real: (f64, Option<u64>),
        pred: (f64, Option<u64>),
        lo: Option<u64>,
        hi: Option<u64>,
    ) -> Case {
        Case {
            orig_sz: 1.0,
            t0: 0,
            real: Outcome {
                filled_sz: real.0,
                first_fill: real.1,
            },
            pred: Prediction {
                window: Outcome {
                    filled_sz: pred.0,
                    first_fill: pred.1,
                },
                first_fill_extended: pred.1,
                lo_fill: lo,
                hi_fill: hi,
                jumped: false,
            },
        }
    }

    #[test]
    fn percentile_is_nearest_rank() {
        let xs = [5.0, 1.0, 3.0, 2.0, 4.0];
        assert_eq!(percentile(&xs, 0.5), Some(3.0));
        assert_eq!(percentile(&xs, 0.9), Some(5.0));
        assert_eq!(percentile(&xs, 0.0), Some(1.0));
        assert_eq!(percentile(&[7.0], 0.9), Some(7.0));
        assert_eq!(percentile(&[], 0.5), None);
        let ten: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(percentile(&ten, 0.9), Some(9.0));
    }

    #[test]
    fn brier_of_hard_and_soft_predictions() {
        assert_eq!(
            brier(&[1.0, 0.0, 1.0, 0.0], &[true, false, false, true]),
            Some(0.5)
        );
        assert_eq!(brier(&[0.5, 0.5], &[true, false]), Some(0.25));
        assert_eq!(brier(&[], &[]), None);
        assert_eq!(brier(&[1.0], &[true, false]), None);
    }

    #[test]
    fn bounds_coverage_treats_never_as_infinity() {
        assert!(within_bounds(Some(5), Some(3), Some(9)));
        assert!(!within_bounds(Some(2), Some(3), Some(9)));
        assert!(!within_bounds(Some(10), Some(3), Some(9)));
        assert!(within_bounds(Some(10), Some(3), None));
        // Unfilled real order: covered only when the pessimistic bound never fills.
        assert!(within_bounds(None, Some(3), None));
        assert!(!within_bounds(None, Some(3), Some(9)));
        assert!(within_bounds(None, None, None));
    }

    #[test]
    fn score_counts_errors_both_ways() {
        let cases = [
            // Both filled; paper 2 s early, full size each.
            case((1.0, Some(5000)), (1.0, Some(3000)), Some(1000), Some(6000)),
            // Real filled half, paper never.
            case((0.5, Some(4000)), (0.0, None), Some(1000), None),
            // Paper filled, real cancelled unfilled.
            case((0.0, None), (1.0, Some(2000)), Some(2000), Some(2000)),
            // Both unfilled.
            case((0.0, None), (0.0, None), None, None),
        ];
        let s = score(&cases);
        assert_eq!(s.n, 4);
        assert_eq!(s.brier, 0.5);
        assert_eq!((s.false_fills, s.missed_fills), (1, 1));
        assert_eq!((s.real_fill_rate, s.pred_fill_rate), (0.5, 0.5));
        assert!((s.size_err - (0.0 + 0.5 + 1.0 + 0.0) / 4.0).abs() < 1e-12);
        assert!((s.size_bias - (0.0 - 0.5 + 1.0 + 0.0) / 4.0).abs() < 1e-12);
        assert_eq!((s.ttf_pairs, s.ttf_never), (1, 1));
        assert_eq!(s.ttf_signed_median_s, Some(-2.0));
        assert_eq!(s.ttf_abs_median_s, Some(2.0));
        // Covered: case 1 (1000 <= 5000 <= 6000), case 2 (1000 <= 4000 <= inf), case 4.
        assert_eq!(s.bounds_coverage, 0.75);
        // Case 3: real never filled but the pessimistic bound did.
        assert_eq!((s.before_lo, s.after_hi), (0, 1));
        let early = case((1.0, Some(500)), (0.0, None), Some(1000), None);
        assert_eq!(score(&[early]).before_lo, 1);
    }

    #[test]
    fn best_prefers_brier_then_timing() {
        let mk = |b: f64, t: Option<f64>| Score {
            brier: b,
            ttf_abs_median_s: t,
            ..Score::default()
        };
        assert_eq!(
            best(&[mk(0.3, Some(1.0)), mk(0.2, Some(9.0)), mk(0.25, Some(0.1))]),
            Some(1)
        );
        assert_eq!(
            best(&[mk(0.2, Some(5.0)), mk(0.2, Some(1.0)), mk(0.2, None)]),
            Some(1)
        );
        assert_eq!(best(&[]), None);
    }
}
