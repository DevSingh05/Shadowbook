//! The `portfolio` and leaderboard formulas on their own, against hand-computed numbers and
//! against mainnet: a `portfolio` answer and the leaderboard row of the same address, captured
//! together (`fixtures/portfolio`).
//!
//! - window PnL is the PnL now less the PnL of the window's first sample (0 when the history
//!   begins inside the window);
//! - ROI is that PnL over the most capital the window had at work, `max(value - pnl)`;
//! - the leaderboard row takes the series (total or perp) with more PnL, and the total volume.

use rust_decimal::Decimal;
use sb_server::portfolio::{
    Point, STEP_MS, Sample, Series, WINDOWS, figures, performances, rank, thin, window, windows,
};
use serde_json::{Value, json};

const H: u64 = 3_600_000;
const DAY: u64 = 24 * H;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn p(value: &str, pnl: &str) -> Point {
    Point {
        value: d(value),
        pnl: d(pnl),
        vlm: Decimal::ZERO,
    }
}

/// A sample whose total and perp series are the same.
fn s(t: u64, value: &str, pnl: &str) -> Sample {
    Sample {
        t,
        total: p(value, pnl),
        perp: p(value, pnl),
    }
}

fn with_vlm(mut x: Sample, vlm: &str) -> Sample {
    x.total.vlm = d(vlm);
    x.perp.vlm = d(vlm);
    x
}

/// `(pnl, roi, vlm)` of one series of one account: `samples` then `now`.
fn one(samples: &[Sample], now: Sample, span: Option<u64>) -> (Decimal, Decimal, Decimal) {
    let mut all = samples.to_vec();
    all.push(now);
    figures(&[all], span, Series::Total)
}

fn day() -> Option<u64> {
    WINDOWS[0].1
}

#[test]
fn window_pnl_is_the_pnl_now_less_the_pnl_where_the_window_starts() {
    let samples = [
        s(0, "1000", "0"),
        s(DAY + H, "1100", "100"),
        s(2 * DAY + H, "1050", "50"),
    ];
    let now = s(3 * DAY, "1200", "200");
    // The day starts at 2 days: the last sample at or before it is the one at DAY + H, PnL 100.
    let (pnl, _, _) = one(&samples, now, day());
    assert_eq!(pnl, d("100"));
    // The week reaches back past the first sample, which it starts at: PnL 200 - 0.
    assert_eq!(one(&samples, now, WINDOWS[1].1).0, d("200"));
    let v = windows(&samples, now);
    assert_eq!(v[0][0], "day");
    assert_eq!(
        v[0][1]["pnlHistory"],
        json!([[DAY + H, "0.0"], [2 * DAY + H, "-50.0"], [3 * DAY, "100.0"]])
    );
    assert_eq!(v[3][1]["accountValueHistory"][0], json!([0, "1000.0"]));
    assert_eq!(v[4][0], "perpDay");
}

#[test]
fn a_sample_exactly_at_the_window_start_is_its_base() {
    let samples = [s(0, "1000", "0"), s(DAY, "1010", "10")];
    // Now is 2 days: the day starts at exactly DAY.
    assert_eq!(one(&samples, s(2 * DAY, "1025", "25"), day()).0, d("15"));
    // One millisecond later the DAY sample is still the last at or before the start.
    assert_eq!(
        one(&samples, s(2 * DAY + 1, "1025", "25"), day()).0,
        d("15")
    );
    // One millisecond earlier it is inside the window, and the base is the sample at 0.
    assert_eq!(
        one(&samples, s(2 * DAY - 1, "1025", "25"), day()).0,
        d("25")
    );
}

#[test]
fn an_account_created_inside_the_window_counts_from_its_start() {
    // First sampled at 10 days with PnL 30 already made (a trade between opening and the
    // first sample); now 5 hours later at PnL 50. Nothing is at or before the day's start, so
    // the base is 0 and the day's PnL is 50, not 20.
    let samples = [s(10 * DAY, "1030", "30")];
    let now = s(10 * DAY + 5 * H, "1050", "50");
    let (pnl, roi, _) = one(&samples, now, day());
    assert_eq!(pnl, d("50"));
    // Capital: 1030 - 30 = 1000 = 1050 - 50.
    assert_eq!(roi, d("0.05"));
    let v = windows(&samples, now);
    assert_eq!(v[0][1]["pnlHistory"][0], json!([10 * DAY, "30.0"]));
    let (_, anchored) = window(&[samples[0], now], day());
    assert!(!anchored);
}

#[test]
fn roi_is_pnl_over_the_most_capital_at_work() {
    // 1000 at the start; +1000 deposited, 100 made; 1500 withdrawn, 50 more made. Capital
    // (value - pnl) 1000, 2000, 500: ROI 150 / 2000 = 0.075. Over the capital left now
    // (650 - 150 = 500) it would be 0.3.
    let samples = [s(0, "1000", "0"), s(H, "2100", "100")];
    let (pnl, roi, _) = one(&samples, s(2 * H, "650", "150"), day());
    assert_eq!((pnl, roi), (d("150"), d("0.075")));
}

#[test]
fn roi_is_zero_without_capital_and_below_minus_one_after_a_liquidation_into_debt() {
    // Never funded, never traded.
    assert_eq!(
        one(&[s(0, "0", "0")], s(H, "0", "0"), day()),
        (d("0"), d("0"), d("0"))
    );
    // Capital never positive: value - pnl is 0 throughout (an account that opened empty).
    assert_eq!(one(&[s(0, "0", "0")], s(H, "-10", "-10"), day()).1, d("0"));
    // 1000 at the start, liquidated to -50: PnL -1050 over 1000.
    let (pnl, roi, _) = one(&[s(0, "1000", "0")], s(H, "-50", "-1050"), day());
    assert_eq!((pnl, roi), (d("-1050"), d("-1.05")));
}

#[test]
fn roi_rounds_to_ten_decimals() {
    // 1 / 3 = 0.3333333333 (mainnet's ROI strings have 10 decimals).
    let (_, roi, _) = one(&[s(0, "3", "0")], s(H, "4", "1"), day());
    assert_eq!(roi, d("0.3333333333"));
}

#[test]
fn volume_is_the_volume_since_the_window_starts() {
    let samples = [
        with_vlm(s(0, "1000", "0"), "100"),
        with_vlm(s(DAY + H, "1000", "0"), "250.5"),
    ];
    let now = with_vlm(s(2 * DAY + 2 * H, "1000", "0"), "400.25");
    // The day starts at DAY + 2h: base is the sample at DAY + H.
    assert_eq!(one(&samples, now, day()).2, d("149.75"));
    // All time: everything since the session started.
    assert_eq!(one(&samples, now, None).2, d("400.25"));
    let v = windows(&samples, now);
    assert_eq!(v[0][1]["vlm"], "149.75");
    assert_eq!(v[3][1]["vlm"], "400.25");
}

#[test]
fn the_row_takes_the_series_with_more_pnl_and_the_total_volume() {
    // Total: 1000 -> 1050 (+50). Perp: 600 -> 640 (+40). Total wins: ROI 50 / 1000.
    let mk = |t: u64, tv: &str, tp: &str, pv: &str, pp: &str, vlm: &str| Sample {
        t,
        total: Point {
            value: d(tv),
            pnl: d(tp),
            vlm: d(vlm),
        },
        perp: Point {
            value: d(pv),
            pnl: d(pp),
            vlm: d("1"),
        },
    };
    let rows = performances(&[(
        &[mk(0, "1000", "0", "600", "0", "0")][..],
        mk(H, "1050", "50", "640", "40", "77"),
    )]);
    assert_eq!(rows[0], ("day", d("50"), d("0.05"), d("77")));
    // Perp wins when the spot side lost: total +10, perp +40 (ROI 40 / 600).
    let rows = performances(&[(
        &[mk(0, "1000", "0", "600", "0", "0")][..],
        mk(H, "1010", "10", "640", "40", "77"),
    )]);
    assert_eq!(
        rows[0],
        ("day", d("40"), d("0.0666666667"), d("77")),
        "{rows:?}"
    );
    // A tie goes to perp.
    let rows = performances(&[(
        &[mk(0, "1000", "0", "500", "0", "0")][..],
        mk(H, "1010", "10", "510", "10", "0"),
    )]);
    assert_eq!(rows[0].2, d("0.02"));
}

#[test]
fn a_master_and_its_sub_account_are_one_row() {
    // The master starts at 1000 and moves 200 to a sub-account at H; the master makes 10 and
    // the sub-account 5 by 2H. Group PnL 15; capital 1000 at every point (1000; 800 + 200;
    // 800 + 200): ROI 0.015.
    let master = [s(0, "1000", "0"), s(H, "800", "0")];
    let sub = [s(H, "200", "0")];
    let rows = performances(&[
        (&master[..], s(2 * H, "810", "10")),
        (&sub[..], s(2 * H, "205", "5")),
    ]);
    assert_eq!(rows[0], ("day", d("15"), d("0.015"), d("0")));
}

#[test]
fn an_account_that_never_traded_has_zeros() {
    let rows = performances(&[(&[s(0, "10000", "0")][..], s(5 * DAY, "10000", "0"))]);
    for (name, pnl, roi, vlm) in rows {
        assert_eq!((pnl, roi, vlm), (d("0"), d("0"), d("0")), "{name}");
    }
}

// ---------------------------------------------------------------------------------------------
// Mainnet
// ---------------------------------------------------------------------------------------------

fn mainnet(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/portfolio")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn period<'a>(f: &'a Value, name: &str) -> &'a Value {
    &f["portfolio"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w[0] == name)
        .unwrap()[1]
}

fn series(w: &Value, key: &str) -> Vec<(u64, Decimal)> {
    w[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p[0].as_u64().unwrap(), d(p[1].as_str().unwrap())))
        .collect()
}

fn points(w: &Value) -> Vec<(u64, Point)> {
    series(w, "accountValueHistory")
        .into_iter()
        .zip(series(w, "pnlHistory"))
        .map(|((t, value), (t2, pnl))| {
            assert_eq!(t, t2);
            (
                t,
                Point {
                    value,
                    pnl,
                    vlm: Decimal::ZERO,
                },
            )
        })
        .collect()
}

/// One mainnet window as samples whose total and perp series are mainnet's (aligned on time),
/// with the window's volume carried by the last sample.
fn samples_of(f: &Value, window_name: &str, perp_name: &str) -> Vec<Sample> {
    let total = period(f, window_name);
    let perp = period(f, perp_name);
    let (tp, pp) = (points(total), points(perp));
    assert_eq!(tp.len(), pp.len(), "{window_name} and {perp_name} align");
    let mut out: Vec<Sample> = tp
        .into_iter()
        .zip(pp)
        .map(|((t, total), (t2, perp))| {
            assert_eq!(t, t2);
            Sample { t, total, perp }
        })
        .collect();
    let last = out.last_mut().unwrap();
    last.total.vlm = d(total["vlm"].as_str().unwrap());
    last.perp.vlm = d(perp["vlm"].as_str().unwrap());
    out
}

/// One mainnet series alone, as both series of the samples.
fn perp_only(f: &Value, perp_name: &str) -> Vec<Sample> {
    points(period(f, perp_name))
        .into_iter()
        .map(|(t, x)| Sample {
            t,
            total: x,
            perp: x,
        })
        .collect()
}

fn lb(f: &Value, window_name: &str) -> (Decimal, Decimal, Decimal) {
    let w = &f["leaderboardRow"]["windowPerformances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w[0] == window_name)
        .unwrap()[1];
    let g = |k: &str| d(w[k].as_str().unwrap());
    (g("pnl"), g("roi"), g("vlm"))
}

fn span(name: &str) -> Option<u64> {
    WINDOWS.iter().find(|(w, _)| *w == name).unwrap().1
}

#[test]
fn mainnet_roi_is_pnl_over_the_peak_of_value_less_pnl() {
    // Quiet accounts (no position, no trade since): their perp series reproduce the
    // leaderboard's PnL and ROI to the last digit. 0x57cf's all-time capital peaked at
    // 148010.89 (value - pnl); its value now is 0, so `value - pnl` now (137527.91) would give
    // -1.0 instead of -0.9291742655.
    for (file, perp_name, name) in [
        ("mainnet-0x57cf.json", "perpWeek", "week"),
        ("mainnet-0x57cf.json", "perpMonth", "month"),
        ("mainnet-0x57cf.json", "perpAllTime", "allTime"),
        ("mainnet-0x350f.json", "perpMonth", "month"),
        ("mainnet-0x350f.json", "perpAllTime", "allTime"),
    ] {
        let f = mainnet(file);
        let all = perp_only(&f, perp_name);
        let (pnl, roi, _) = figures(&[all], span(name), Series::Perp);
        let (lb_pnl, lb_roi, _) = lb(&f, name);
        assert_eq!((pnl, roi), (lb_pnl, lb_roi), "{file} {name}");
    }
}

#[test]
fn mainnet_rows_take_the_series_with_more_pnl() {
    let f = mainnet("mainnet-0x57cf.json");
    // The week: perp -17005.352902 beats total -17011.65601; the row has perp's PnL and ROI
    // and the total volume. The day: total -254.146391 (a spot token fell), perp 0: 0 and 0.
    for (name, perp_name) in [("week", "perpWeek"), ("day", "perpDay")] {
        let all = samples_of(&f, name, perp_name);
        let (now, rest) = all.split_last().unwrap();
        let rows = performances(&[(rest, *now)]);
        let row = rows.iter().find(|r| r.0 == name).unwrap();
        assert_eq!((row.1, row.2, row.3), lb(&f, name), "{name}");
    }
    // 0x350f's week went the other way: total -3455.770254 beat perp -3455.794193. Mainnet's
    // row was written moments before (PnL -3455.774571) but over the same capital, the total
    // series' first value 91339.367772.
    let f = mainnet("mainnet-0x350f.json");
    let all = samples_of(&f, "week", "perpWeek");
    let (now, rest) = all.split_last().unwrap();
    let week = performances(&[(rest, *now)])[1];
    assert_eq!(week.1, d("-3455.770254"));
    assert_eq!(week.2, (d("-3455.770254") / d("91339.367772")).round_dp(10));
    let (lb_pnl, lb_roi, lb_vlm) = lb(&f, "week");
    assert!(((lb_pnl / lb_roi) - d("91339.367772")).abs() < d("0.001"));
    assert_eq!(week.3, lb_vlm);
}

// ---------------------------------------------------------------------------------------------
// Properties, over seeded random histories
// ---------------------------------------------------------------------------------------------

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn cents(&mut self, max: u64) -> Decimal {
        Decimal::new(self.below(2 * max * 100) as i64 - (max * 100) as i64, 2)
    }
}

/// A random history: samples a random 1 to 60 minutes apart for up to 45 days, thinned after
/// each push as the server does, with random PnL steps, deposits and withdrawals.
fn history(rng: &mut Rng) -> (Vec<Sample>, Vec<u64>) {
    let mut t = 1_700_000_000_000 + rng.below(DAY);
    let end = t + rng.below(45 * DAY) + H;
    let (mut value, mut pnl, mut vlm) = (d("1000"), Decimal::ZERO, Decimal::ZERO);
    let mut out = Vec::new();
    let mut pushed = Vec::new();
    while t < end {
        let gain = rng.cents(20);
        let flow = if rng.below(10) == 0 {
            rng.cents(500)
        } else {
            Decimal::ZERO
        };
        pnl += gain;
        value += gain + flow;
        vlm += Decimal::from(rng.below(1000));
        out.push(Sample {
            t,
            total: Point { value, pnl, vlm },
            perp: Point { value, pnl, vlm },
        });
        pushed.push(t);
        thin(&mut out, t);
        t += (1 + rng.below(60)) * 60_000;
    }
    (out, pushed)
}

#[test]
fn thinning_keeps_the_newest_sample_the_last_day_and_every_window_start() {
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    for _ in 0..200 {
        let (kept, pushed) = history(&mut rng);
        let now = *pushed.last().unwrap();
        assert_eq!(kept.last().unwrap().t, now, "the newest sample stays");
        assert!(kept.windows(2).all(|w| w[0].t < w[1].t));
        // Everything of the last day stays.
        let recent: Vec<u64> = pushed.iter().copied().filter(|t| now - t < DAY).collect();
        let kept_recent: Vec<u64> = kept.iter().map(|s| s.t).filter(|t| now - t < DAY).collect();
        assert_eq!(recent, kept_recent);
        // A window whose start lies a bucket past the first sample still has a sample at or
        // before its start (one bucket: 2 hours past a day, 12 hours past a week, a day past
        // a month).
        let first = pushed[0];
        for (span, bucket) in [(DAY, 2 * H), (7 * DAY, 12 * H), (30 * DAY, DAY)] {
            if now >= first + span + bucket {
                assert!(
                    kept.iter().any(|s| s.t <= now - span),
                    "span {span}: no start sample"
                );
            }
        }
    }
}

#[test]
fn thinning_keeps_the_last_sample_of_each_bucket() {
    // Samples every 15 minutes for 3 days; at the end, those 1 to 3 days old are one per
    // 2-hour bucket, the last of each: the ones at 1:45, 3:45, ... past each even hour. The
    // sample exactly a day old opens a bucket of its own at the edge (the next one is younger
    // than a day and kept whole).
    let now = 3 * DAY;
    let mut v: Vec<Sample> = (0..=(now / STEP_MS))
        .map(|i| s(i * STEP_MS, "0", "0"))
        .collect();
    thin(&mut v, now);
    let old: Vec<u64> = v.iter().map(|s| s.t).filter(|t| now - t >= DAY).collect();
    let mut expected: Vec<u64> = (0..24).map(|k| k * 2 * H + 2 * H - STEP_MS).collect();
    expected.push(2 * DAY);
    assert_eq!(old, expected);
    assert_eq!(
        v.iter().filter(|x| now - x.t < DAY).count() as u64,
        DAY / STEP_MS
    );
}

#[test]
fn window_pnls_add_up_and_flows_never_count() {
    let mut rng = Rng(0x0dd5_eed5_0000_0002);
    for _ in 0..200 {
        let (kept, _) = history(&mut rng);
        let (now, rest) = kept.split_last().unwrap();
        let all = kept.clone();
        let v = windows(rest, *now);
        for (i, (name, span)) in WINDOWS.iter().enumerate() {
            let (w, anchored) = window(&all, *span);
            let base = if anchored {
                w[0].total.pnl
            } else {
                Decimal::ZERO
            };
            let (pnl, _, vlm) = figures(std::slice::from_ref(&all), *span, Series::Total);
            // The window's PnL is the sum of the steps of its pnlHistory, from its base.
            let steps: Decimal = w.windows(2).map(|x| x[1].total.pnl - x[0].total.pnl).sum();
            assert_eq!(pnl, steps + (w[0].total.pnl - base), "{name}");
            assert_eq!(pnl, now.total.pnl - base, "{name}");
            let base_vlm = if anchored {
                w[0].total.vlm
            } else {
                Decimal::ZERO
            };
            assert_eq!(vlm, now.total.vlm - base_vlm, "{name}");
            // And what portfolio shows: the last PnL point is the window's PnL.
            let shown = &v[i][1]["pnlHistory"];
            let last = shown.as_array().unwrap().last().unwrap()[1]
                .as_str()
                .unwrap();
            assert_eq!(d(last), pnl.round_dp(6), "{name}");
        }
        // Nested windows: the week's PnL is the day's plus what came between their starts.
        let (week, _) = window(&all, WINDOWS[1].1);
        let (dayw, anchored_day) = window(&all, WINDOWS[0].1);
        let (_, anchored_week) = window(&all, WINDOWS[1].1);
        if anchored_day && anchored_week {
            let p = |span| figures(std::slice::from_ref(&all), span, Series::Total).0;
            assert_eq!(
                p(WINDOWS[1].1),
                p(WINDOWS[0].1) + (dayw[0].total.pnl - week[0].total.pnl)
            );
        }
    }
}

#[test]
fn deposits_and_withdrawals_never_change_window_pnl() {
    // The same trading with and without random deposits and withdrawals between samples:
    // every window's PnL is the same; only the values (and so ROI) differ.
    let mut rng = Rng(0xfeed_0000_0000_0003);
    for _ in 0..200 {
        let n = 2 + rng.below(80) as usize;
        let mut plain = Vec::new();
        let mut flowed = Vec::new();
        let (mut pnl, mut flows, mut t) = (Decimal::ZERO, Decimal::ZERO, 0);
        for _ in 0..n {
            pnl += rng.cents(20);
            flows += rng.cents(300);
            t += 1 + rng.below(4 * DAY);
            plain.push(s(t, &(d("1000") + pnl).to_string(), &pnl.to_string()));
            flowed.push(s(
                t,
                &(d("1000") + pnl + flows).to_string(),
                &pnl.to_string(),
            ));
        }
        for (_, span) in WINDOWS {
            let a = figures(std::slice::from_ref(&plain), span, Series::Total).0;
            let b = figures(std::slice::from_ref(&flowed), span, Series::Total).0;
            assert_eq!(a, b);
        }
    }
}

#[test]
fn ranking_is_a_stable_descending_order() {
    let mut rng = Rng(0xabcd_ef00_0000_0004);
    for _ in 0..200 {
        let n = rng.below(40) as usize;
        let mut rows: Vec<(String, Decimal)> = (0..n)
            .map(|_| {
                (
                    format!("0x{:040x}", rng.below(1000)),
                    // Few distinct values, so ties are common.
                    Decimal::from(rng.below(5) as i64 - 2),
                )
            })
            .collect();
        let mut before = rows.clone();
        rank(&mut rows, |r| r.1, |r| r.0.as_str());
        assert!(
            rows.windows(2)
                .all(|w| w[0].1 > w[1].1 || (w[0].1 == w[1].1 && w[0].0 <= w[1].0)),
            "{rows:?}"
        );
        // A permutation, and the same order from any starting order.
        before.reverse();
        rank(&mut before, |r| r.1, |r| r.0.as_str());
        assert_eq!(before, rows);
    }
}
